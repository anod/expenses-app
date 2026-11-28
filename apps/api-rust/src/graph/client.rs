//! `graph/graphClient.ts`: the Microsoft Graph HTTP client. The caller's token is passed through
//! verbatim; every request has a timeout that covers the body read, 429/5xx/timeouts are retried
//! with exponential backoff and jitter, and `EXPENSES_GRAPH_WRITES=false` refuses every
//! non-GET call before anything reaches the network.

use std::time::Duration;

use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Number, Value};

use crate::error::{ApiError, GraphError};
use crate::jsfmt;

pub const GRAPH_TIMEOUT_MESSAGE: &str = "Graph request timed out";
pub const GRAPH_WRITES_DISABLED_MESSAGE: &str =
    "Microsoft Graph writes are disabled on this server (EXPENSES_GRAPH_WRITES=false).";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Patch,
    Delete,
}

impl Method {
    fn as_reqwest(self) -> reqwest::Method {
        match self {
            Self::Get => reqwest::Method::GET,
            Self::Post => reqwest::Method::POST,
            Self::Patch => reqwest::Method::PATCH,
            Self::Delete => reqwest::Method::DELETE,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GraphRequest<'a> {
    pub method: Method,
    pub path: &'a str,
    pub access_token: &'a str,
    pub body: Option<&'a Value>,
}

#[derive(Debug, Clone)]
pub struct GraphClientOptions {
    pub base_url: String,
    pub timeout: Duration,
    pub max_retries: u32,
    pub backoff_base_ms: u64,
    pub backoff_cap_ms: u64,
    pub writes_enabled: bool,
}

impl GraphClientOptions {
    pub fn new(base_url: impl Into<String>, timeout: Duration) -> Self {
        Self {
            base_url: base_url.into(),
            timeout,
            max_retries: 3,
            backoff_base_ms: 250,
            backoff_cap_ms: 8000,
            writes_enabled: true,
        }
    }
}

pub struct GraphClient {
    http: reqwest::Client,
    options: GraphClientOptions,
}

/// The refusal returned (without any network traffic) for every non-GET call while
/// `EXPENSES_GRAPH_WRITES=false`.
pub fn writes_disabled() -> ApiError {
    ApiError::coded(403, "GRAPH_WRITES_DISABLED", GRAPH_WRITES_DISABLED_MESSAGE)
}

impl GraphClient {
    pub fn new(options: GraphClientOptions) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .user_agent("node")
            .build()
            .map_err(|err| format!("failed to build the Graph HTTP client: {err}"))?;
        Ok(Self { http, options })
    }

    pub fn writes_enabled(&self) -> bool {
        self.options.writes_enabled
    }

    pub async fn get(&self, access_token: &str, path: &str) -> Result<Value, ApiError> {
        self.request(&GraphRequest {
            method: Method::Get,
            path,
            access_token,
            body: None,
        })
        .await
    }

    pub async fn post(
        &self,
        access_token: &str,
        path: &str,
        body: &Value,
    ) -> Result<Value, ApiError> {
        self.request(&GraphRequest {
            method: Method::Post,
            path,
            access_token,
            body: Some(body),
        })
        .await
    }

    pub async fn patch(
        &self,
        access_token: &str,
        path: &str,
        body: &Value,
    ) -> Result<Value, ApiError> {
        self.request(&GraphRequest {
            method: Method::Patch,
            path,
            access_token,
            body: Some(body),
        })
        .await
    }

    pub async fn request(&self, req: &GraphRequest<'_>) -> Result<Value, ApiError> {
        if req.method != Method::Get && !self.options.writes_enabled {
            return Err(writes_disabled());
        }
        let mut attempt: u32 = 0;
        loop {
            let err = match self.send(req).await {
                Ok(value) => return Ok(value),
                Err(err) => err,
            };
            attempt += 1;
            let retryable = match &err {
                ApiError::Graph(graph) => graph.retryable,
                ApiError::GraphTimeout(_) => true,
                _ => false,
            };
            if !retryable || attempt > self.options.max_retries {
                return Err(err);
            }
            let delay = self.compute_delay(attempt);
            let status = match &err {
                ApiError::Graph(graph) => graph.status.to_string(),
                _ => "timeout".to_string(),
            };
            tracing::warn!(attempt, delayMs = delay, %status, "graph request retrying");
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
    }

    /// `floor(exp + random * exp * 0.5)` with `exp = min(cap, base * 2^(attempt - 1))`.
    fn compute_delay(&self, attempt: u32) -> u64 {
        let doubling = 1u64 << (attempt - 1).min(32);
        let exp = self
            .options
            .backoff_cap_ms
            .min(self.options.backoff_base_ms.saturating_mul(doubling));
        let jitter = random_unit() * exp as f64 * 0.5;
        (exp as f64 + jitter).floor() as u64
    }

    async fn send(&self, req: &GraphRequest<'_>) -> Result<Value, ApiError> {
        let url = if req.path.starts_with("http") {
            req.path.to_string()
        } else {
            format!("{}{}", self.options.base_url, req.path)
        };
        let exchange = async {
            let mut builder = self
                .http
                .request(req.method.as_reqwest(), &url)
                .header(AUTHORIZATION, bearer_header(req.access_token)?)
                .header(ACCEPT, "application/json");
            if let Some(body) = req.body {
                let bytes = jsfmt::to_vec(body).map_err(|err| {
                    ApiError::Internal(format!("failed to encode the Graph request: {err}"))
                })?;
                builder = builder.header(CONTENT_TYPE, "application/json").body(bytes);
            }
            let response = builder.send().await.map_err(transport_error)?;
            let status = response.status().as_u16();
            if status == 204 {
                return Ok::<Value, ApiError>(Value::Null);
            }
            let bytes = response.bytes().await.map_err(transport_error)?;
            let text = decode_text(&bytes);
            let mut json = if text.is_empty() {
                Value::Null
            } else {
                safe_json(&text)
            };
            if !(200..300).contains(&status) {
                let (code, message) = extract_graph_error(&json);
                return Err(ApiError::Graph(GraphError {
                    status,
                    code,
                    message: message.unwrap_or_else(|| format!("Graph {status}")),
                    retryable: status == 429 || (500..600).contains(&status),
                }));
            }
            normalize_integral_numbers(&mut json);
            Ok::<Value, ApiError>(json)
        };
        match tokio::time::timeout(self.options.timeout, exchange).await {
            Ok(result) => result,
            Err(_) => Err(ApiError::GraphTimeout(GRAPH_TIMEOUT_MESSAGE.to_string())),
        }
    }
}

/// `Authorization: Bearer <token>`; the token is a Latin-1 header string as Node sees it.
fn bearer_header(token: &str) -> Result<HeaderValue, ApiError> {
    let mut bytes = b"Bearer ".to_vec();
    for ch in token.chars() {
        let code = ch as u32;
        if code > 0xFF {
            return Err(ApiError::Internal("fetch failed".to_string()));
        }
        bytes.push(code as u8);
    }
    let mut value = HeaderValue::from_bytes(&bytes)
        .map_err(|_| ApiError::Internal("fetch failed".to_string()))?;
    value.set_sensitive(true);
    Ok(value)
}

/// Transport failures surface as undici's `TypeError: fetch failed`. The request URL carries the
/// workbook sharing token, so neither the error nor its URL is ever logged or propagated.
fn transport_error(err: reqwest::Error) -> ApiError {
    tracing::debug!(
        connect = err.is_connect(),
        request = err.is_request(),
        body = err.is_body(),
        decode = err.is_decode(),
        redirect = err.is_redirect(),
        "graph transport failure"
    );
    ApiError::Internal("fetch failed".to_string())
}

/// `res.text()`: UTF-8 decoding with the BOM removed.
pub(crate) fn decode_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// `safeJson`: the parsed value, or the raw text when it is not JSON.
fn safe_json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()))
}

/// JSON numbers that are whole behave as integers in JavaScript; keep them integral for the
/// typed parsers of the core crate (`5.0` must still be a valid row count). In the other
/// direction an integer beyond 2^53 is only the nearest double in JavaScript (`parse` rounds
/// `9007199254740993` to `9007199254740992`), so it becomes one here too.
pub(crate) fn normalize_integral_numbers(value: &mut Value) {
    match value {
        Value::Number(number) => {
            let Some(float) = number.as_f64() else {
                return;
            };
            if number.is_f64() {
                if float.is_finite() && float.fract() == 0.0 && float.abs() < 9.0e15 {
                    *number = Number::from(float as i64);
                }
            } else {
                const EXACT: u64 = 1 << 53;
                let beyond = number.as_u64().is_some_and(|n| n > EXACT)
                    || number.as_i64().is_some_and(|n| n.unsigned_abs() > EXACT);
                if beyond {
                    if let Some(rounded) = Number::from_f64(float) {
                        *number = rounded;
                    }
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize_integral_numbers),
        Value::Object(map) => map.values_mut().for_each(normalize_integral_numbers),
        _ => {}
    }
}

/// `String(value)` for a parsed JSON value.
pub(crate) fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => jsfmt::number_to_string(number.as_f64().unwrap_or(f64::NAN)),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                if item.is_null() {
                    String::new()
                } else {
                    js_string(item)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// `extractGraphError`: `{ error: { code, message } }` stringified like JavaScript does.
pub fn extract_graph_error(json: &Value) -> (Option<String>, Option<String>) {
    if let Some(Value::Object(err)) = json.get("error") {
        return (
            err.get("code").map(js_string),
            err.get("message").map(js_string),
        );
    }
    (None, None)
}

/// A uniform float in `[0, 1)` (`Math.random()`).
fn random_unit() -> f64 {
    let mut bytes = [0u8; 8];
    if SystemRandom::new().fill(&mut bytes).is_err() {
        return 0.5;
    }
    (u64::from_le_bytes(bytes) >> 11) as f64 / (1u64 << 53) as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{MockResponse, MockServer};
    use serde_json::json;

    fn client_for(server: &MockServer, retries: u32, timeout_ms: u64, writes: bool) -> GraphClient {
        let mut options =
            GraphClientOptions::new(server.origin.clone(), Duration::from_millis(timeout_ms));
        options.max_retries = retries;
        options.backoff_base_ms = 1;
        options.backoff_cap_ms = 4;
        options.writes_enabled = writes;
        GraphClient::new(options).unwrap()
    }

    fn graph_error(err: ApiError) -> GraphError {
        match err {
            ApiError::Graph(graph) => graph,
            other => panic!("expected a Graph error, got {other:?}"),
        }
    }

    #[test]
    fn numbers_are_normalised_the_way_javascript_sees_them() {
        let mut value: Value = serde_json::from_str(
            "[5.0, 5e0, -0.0, 4.5, 1e21, 9007199254740992, 9007199254740993, -9007199254740993, \
             18446744073709551615, 9223372036854775807]",
        )
        .unwrap();
        normalize_integral_numbers(&mut value);
        let wire: Vec<String> = value
            .as_array()
            .unwrap()
            .iter()
            .map(crate::jsfmt::to_string)
            .collect();
        assert_eq!(
            wire,
            [
                "5",
                "5",
                "0",
                "4.5",
                "1e+21",
                "9007199254740992",
                "9007199254740992",
                "-9007199254740992",
                "18446744073709552000",
                "9223372036854776000"
            ]
        );
    }

    #[tokio::test]
    async fn returns_parsed_json_and_sends_the_bearer_token() {
        let server = MockServer::start(|_| MockResponse::json(200, json!({"ok": 1}))).await;
        let client = client_for(&server, 0, 2000, true);
        let value = client.get("tok", "/me?$select=id").await.unwrap();
        assert_eq!(value, json!({"ok": 1}));
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path_and_query, "/me?$select=id");
        assert_eq!(
            requests[0].header("authorization").as_deref(),
            Some("Bearer tok")
        );
        assert_eq!(
            requests[0].header("accept").as_deref(),
            Some("application/json")
        );
        assert_eq!(requests[0].header("content-type"), None);
    }

    #[tokio::test]
    async fn bodies_are_sent_as_json_with_a_content_type() {
        let server = MockServer::start(|_| MockResponse::json(200, json!({}))).await;
        let client = client_for(&server, 0, 2000, true);
        client
            .patch("tok", "/range", &json!({"values": [[1.0, "a", null]]}))
            .await
            .unwrap();
        let requests = server.requests();
        assert_eq!(requests[0].method, "PATCH");
        assert_eq!(requests[0].body, r#"{"values":[[1,"a",null]]}"#);
        assert_eq!(
            requests[0].header("content-type").as_deref(),
            Some("application/json")
        );
    }

    #[tokio::test]
    async fn graph_errors_carry_status_code_and_message_without_retrying_403() {
        let server = MockServer::start(|_| {
            MockResponse::json(
                403,
                json!({"error": {"code": "AccessDenied", "message": "no"}}),
            )
        })
        .await;
        let client = client_for(&server, 3, 2000, true);
        let err = graph_error(client.get("tok", "/x").await.unwrap_err());
        assert_eq!(err.status, 403);
        assert_eq!(err.code.as_deref(), Some("AccessDenied"));
        assert_eq!(err.message, "no");
        assert!(!err.retryable);
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn retries_a_503_and_then_succeeds() {
        let server = MockServer::start_sequence(vec![
            MockResponse::json(
                503,
                json!({"error": {"code": "unavailable", "message": "boom"}}),
            ),
            MockResponse::json(200, json!({"ok": 1})),
        ])
        .await;
        let client = client_for(&server, 2, 2000, true);
        assert_eq!(client.get("tok", "/x").await.unwrap(), json!({"ok": 1}));
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn gives_up_after_the_retry_budget_is_spent() {
        let server = MockServer::start(|_| {
            MockResponse::json(500, json!({"error": {"code": "boom", "message": "boom"}}))
        })
        .await;
        let client = client_for(&server, 2, 2000, true);
        let err = graph_error(client.get("tok", "/x").await.unwrap_err());
        assert_eq!(err.status, 500);
        assert!(err.retryable);
        assert_eq!(server.requests().len(), 3);
    }

    #[tokio::test]
    async fn retries_a_429() {
        let server = MockServer::start_sequence(vec![
            MockResponse::json(
                429,
                json!({"error": {"code": "TooManyRequests", "message": "throttled"}}),
            ),
            MockResponse::json(200, json!({"ok": 1})),
        ])
        .await;
        let client = client_for(&server, 1, 2000, true);
        assert_eq!(client.get("tok", "/x").await.unwrap(), json!({"ok": 1}));
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn a_slow_response_times_out_and_is_retried() {
        let server = MockServer::start(|_| MockResponse::hang()).await;
        let client = client_for(&server, 0, 50, true);
        match client.get("tok", "/x").await.unwrap_err() {
            ApiError::GraphTimeout(message) => assert_eq!(message, GRAPH_TIMEOUT_MESSAGE),
            other => panic!("expected a timeout, got {other:?}"),
        }
        let retrying = client_for(&server, 2, 50, true);
        assert!(matches!(
            retrying.get("tok", "/x").await.unwrap_err(),
            ApiError::GraphTimeout(_)
        ));
        assert_eq!(server.requests().len(), 1 + 3);
    }

    #[tokio::test]
    async fn a_204_is_null_and_an_empty_body_is_null() {
        let server = MockServer::start_sequence(vec![
            MockResponse::status(204),
            MockResponse::text(200, ""),
        ])
        .await;
        let client = client_for(&server, 0, 2000, true);
        assert_eq!(client.get("tok", "/a").await.unwrap(), Value::Null);
        assert_eq!(client.get("tok", "/b").await.unwrap(), Value::Null);
    }

    #[tokio::test]
    async fn non_json_bodies_are_returned_as_text_and_error_text_is_not_parsed() {
        let server = MockServer::start_sequence(vec![
            MockResponse::text(200, "not json"),
            MockResponse::text(400, "<html>bad</html>"),
        ])
        .await;
        let client = client_for(&server, 0, 2000, true);
        assert_eq!(client.get("tok", "/a").await.unwrap(), json!("not json"));
        let err = graph_error(client.get("tok", "/b").await.unwrap_err());
        assert_eq!(
            (err.status, err.code, err.message.as_str()),
            (400, None, "Graph 400")
        );
    }

    #[tokio::test]
    async fn whole_numbers_stay_integral_for_the_typed_parsers() {
        let server =
            MockServer::start(|_| MockResponse::text(200, r#"{"rowCount": 5.0, "x": 2.5}"#)).await;
        let client = client_for(&server, 0, 2000, true);
        let value = client.get("tok", "/a").await.unwrap();
        assert_eq!(value["rowCount"].as_u64(), Some(5));
        assert_eq!(value["x"].as_f64(), Some(2.5));
    }

    #[tokio::test]
    async fn writes_are_refused_without_touching_the_network_when_disabled() {
        let server = MockServer::start(|_| MockResponse::json(200, json!({}))).await;
        let client = client_for(&server, 3, 2000, false);
        for result in [
            client.post("tok", "/w", &json!({})).await,
            client.patch("tok", "/w", &json!({})).await,
            client
                .request(&GraphRequest {
                    method: Method::Delete,
                    path: "/w",
                    access_token: "tok",
                    body: None,
                })
                .await,
        ] {
            let (status, body) = result.unwrap_err().status_and_body();
            assert_eq!(status, 403);
            assert_eq!(body["error"], "GRAPH_WRITES_DISABLED");
        }
        assert!(server.requests().is_empty());
        assert!(client.get("tok", "/r").await.is_ok());
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn graph_error_fields_are_stringified_like_javascript() {
        let extract = |json: Value| extract_graph_error(&json);
        assert_eq!(
            extract(json!({"error": {"code": "c", "message": "m"}})),
            (Some("c".into()), Some("m".into()))
        );
        assert_eq!(
            extract(json!({"error": {"code": null, "message": 12.5}})),
            (Some("null".into()), Some("12.5".into()))
        );
        assert_eq!(
            extract(json!({"error": {"code": [1, null, [2, 3]], "message": {"a": 1}}})),
            (Some("1,,2,3".into()), Some("[object Object]".into()))
        );
        assert_eq!(
            extract(json!({"error": {"message": ""}})),
            (None, Some(String::new()))
        );
        assert_eq!(extract(json!({"error": "text"})), (None, None));
        assert_eq!(extract(json!({"error": null})), (None, None));
        assert_eq!(extract(json!([1])), (None, None));
        assert_eq!(extract(json!("x")), (None, None));
    }

    #[test]
    fn backoff_follows_the_node_formula() {
        let mut options = GraphClientOptions::new("http://localhost", Duration::from_millis(10));
        options.backoff_base_ms = 250;
        options.backoff_cap_ms = 8000;
        let client = GraphClient::new(options).unwrap();
        for (attempt, exp) in [(1u32, 250u64), (2, 500), (3, 1000), (6, 8000), (40, 8000)] {
            for _ in 0..50 {
                let delay = client.compute_delay(attempt);
                assert!(delay >= exp && delay <= exp + exp / 2, "{attempt}: {delay}");
            }
        }
    }

    #[test]
    fn tokens_are_latin1_header_values() {
        assert_eq!(bearer_header("abc").unwrap().as_bytes(), b"Bearer abc");
        assert_eq!(bearer_header("é").unwrap().as_bytes(), b"Bearer \xE9");
        assert!(bearer_header("€").is_err());
        assert!(bearer_header("a\nb").is_err());
    }
}
