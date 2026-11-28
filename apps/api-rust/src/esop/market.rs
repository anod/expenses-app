//! Port of `apps/api/src/esop/marketData.ts`: Yahoo Finance chart quotes for the ESOP market
//! refresh. `fetchYahooQuote` is a plain `fetch` with an abort timer, so every failure is an
//! ordinary 500 (`INTERNAL_ERROR`) except the timeout, which is a 504 (`MARKET_DATA_TIMEOUT`).

use std::sync::Arc;
use std::time::Duration;

use reqwest::header::ACCEPT;
use serde_json::{json, Number, Value};
use tokio::task::JoinError;

use crate::clock::{iso_millis, Clock};
use crate::error::ApiError;
use crate::graph::client::decode_text;
use crate::jsparse;
use crate::jsuri::encode_uri_component;
use crate::jsval::JsVal;
use crate::zod::js_trim;

pub const YAHOO_CHART_BASE: &str = "https://query1.finance.yahoo.com/v8/finance/chart";
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(10_000);
pub const TIMEOUT_MESSAGE: &str = "Market data request timed out";

const NULL_JSON_MESSAGE: &str = "Cannot read properties of null (reading 'chart')";

#[derive(Debug, Clone, PartialEq)]
pub struct MarketQuote {
    pub symbol: String,
    pub price: f64,
    pub currency: Option<String>,
    pub fetched_at: String,
}

impl MarketQuote {
    /// `{ symbol, price, currency, fetchedAt }` in the key order of the Node object literal.
    pub fn to_value(&self) -> Value {
        json!({
            "symbol": self.symbol,
            "price": Number::from_f64(self.price).map_or(Value::Null, Value::Number),
            "currency": self.currency,
            "fetchedAt": self.fetched_at,
        })
    }
}

/// Fetches quotes from the Yahoo chart endpoint (or from `base_url` when the test harness
/// redirects it to a loopback mock).
#[derive(Clone)]
pub struct MarketClient {
    http: reqwest::Client,
    base_url: Arc<str>,
    timeout: Duration,
    clock: Clock,
}

impl MarketClient {
    pub fn new(base_url: Option<&str>, clock: Clock) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .user_agent("node")
            .build()
            .map_err(|err| format!("failed to build the market data HTTP client: {err}"))?;
        let base = base_url.unwrap_or(YAHOO_CHART_BASE).trim_end_matches('/');
        Ok(Self {
            http,
            base_url: Arc::from(base),
            timeout: DEFAULT_TIMEOUT,
            clock,
        })
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// `fetchYahooQuote(symbol)`.
    pub async fn fetch_quote(&self, symbol: &str) -> Result<MarketQuote, ApiError> {
        let normalized = js_trim(symbol);
        if normalized.is_empty() {
            return Err(ApiError::internal("Market symbol is required"));
        }
        let url = format!(
            "{}/{}?range=1d&interval=1d",
            self.base_url,
            encode_uri_component(normalized)
        );
        // The abort timer of the original covers the request and the body read alike.
        let exchange = async {
            let response = self
                .http
                .get(&url)
                .header(ACCEPT, "application/json")
                .send()
                .await
                .map_err(transport_error)?;
            let status = response.status();
            if !status.is_success() {
                return Err(ApiError::internal(format!(
                    "Yahoo Finance quote failed for {normalized}: {} {}",
                    status.as_u16(),
                    status.canonical_reason().unwrap_or("")
                )));
            }
            response.bytes().await.map_err(transport_error)
        };
        let bytes = match tokio::time::timeout(self.timeout, exchange).await {
            Ok(result) => result?,
            Err(_) => return Err(ApiError::MarketDataTimeout(TIMEOUT_MESSAGE.to_string())),
        };
        let text = decode_text(&bytes);
        let units: Vec<u16> = text.encode_utf16().collect();
        let json = jsparse::parse(&units).map_err(ApiError::Internal)?;
        let (price, currency) = price_and_currency(&json, normalized)?;
        Ok(MarketQuote {
            symbol: normalized.to_string(),
            price,
            currency,
            fetched_at: iso_millis((self.clock)()),
        })
    }

    /// `Promise.all([fetchYahooQuote(first), fetchYahooQuote(second)])`: both requests start at
    /// once, the first failure (in time) is the result, and the other request is left to finish
    /// unobserved rather than being cancelled.
    pub async fn fetch_pair(
        &self,
        first: &str,
        second: &str,
    ) -> Result<(MarketQuote, MarketQuote), ApiError> {
        let spawn_one = |symbol: &str| {
            let client = self.clone();
            let symbol = symbol.to_string();
            tokio::spawn(async move { client.fetch_quote(&symbol).await })
        };
        let mut a = spawn_one(first);
        let mut b = spawn_one(second);
        tokio::select! {
            biased;
            done = &mut a => {
                let quote_a = settled(done)?;
                let quote_b = settled((&mut b).await)?;
                Ok((quote_a, quote_b))
            }
            done = &mut b => {
                // When both requests have failed by now, the first one sent settled first in Node.
                if a.is_finished() {
                    let quote_a = settled((&mut a).await)?;
                    let quote_b = settled(done)?;
                    return Ok((quote_a, quote_b));
                }
                let quote_b = settled(done)?;
                let quote_a = settled((&mut a).await)?;
                Ok((quote_a, quote_b))
            }
        }
    }
}

fn settled(
    done: Result<Result<MarketQuote, ApiError>, JoinError>,
) -> Result<MarketQuote, ApiError> {
    match done {
        Ok(result) => result,
        Err(_) => Err(ApiError::internal("market data request failed")),
    }
}

/// Transport failures surface as undici's `TypeError: fetch failed`.
fn transport_error(err: reqwest::Error) -> ApiError {
    tracing::debug!(
        connect = err.is_connect(),
        request = err.is_request(),
        body = err.is_body(),
        decode = err.is_decode(),
        redirect = err.is_redirect(),
        "market data transport failure"
    );
    ApiError::internal("fetch failed")
}

/// `json.chart?.result?.[0]?.meta`, then `meta?.regularMarketPrice ?? meta?.previousClose` and
/// the `typeof` checks of the original. Property reads on anything but an object are
/// `undefined` in JavaScript, which `JsVal::get` mirrors; only a literal `null` document throws.
fn price_and_currency(json: &JsVal, symbol: &str) -> Result<(f64, Option<String>), ApiError> {
    if matches!(json, JsVal::Null) {
        return Err(ApiError::internal(NULL_JSON_MESSAGE));
    }
    let meta = chart_meta(json);
    let current = meta.and_then(|meta| meta.get("regularMarketPrice"));
    let price = match current {
        Some(value) if !matches!(value, JsVal::Null) => Some(value),
        _ => meta.and_then(|meta| meta.get("previousClose")),
    };
    let price = match price {
        Some(JsVal::Num(number)) if number.is_finite() => *number,
        _ => {
            return Err(ApiError::internal(format!(
                "Yahoo Finance quote did not include a price for {symbol}"
            )))
        }
    };
    let currency = meta
        .and_then(|meta| meta.get("currency"))
        .and_then(JsVal::as_str)
        .map(str::to_string);
    Ok((price, currency))
}

fn chart_meta(json: &JsVal) -> Option<&JsVal> {
    let result = json.get("chart")?.get("result")?;
    let first = match result {
        JsVal::Arr(items) => items.first()?,
        // `result[0]` also reads the key "0" of a plain object.
        JsVal::Obj(_) => result.get("0")?,
        _ => return None,
    };
    first.get("meta")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::fixed_clock;
    use crate::testkit::{MockResponse, MockServer};
    use chrono::{TimeZone, Utc};

    const FETCHED_AT: &str = "2026-05-22T00:00:00.000Z";

    fn clock() -> Clock {
        fixed_clock(Utc.with_ymd_and_hms(2026, 5, 22, 0, 0, 0).unwrap())
    }

    fn client_for(server: &MockServer, timeout_ms: u64) -> MarketClient {
        MarketClient::new(Some(&server.origin), clock())
            .unwrap()
            .with_timeout(Duration::from_millis(timeout_ms))
    }

    fn chart(meta: Value) -> MockResponse {
        MockResponse::json(200, json!({"chart": {"result": [{"meta": meta}]}}))
    }

    async fn quote_from(response: MockResponse) -> Result<MarketQuote, ApiError> {
        let server = MockServer::start(move |_| response.clone()).await;
        client_for(&server, 2000).fetch_quote("MNDY").await
    }

    fn message(err: ApiError) -> String {
        match err {
            ApiError::Internal(message) => message,
            other => panic!("expected an internal error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn returns_a_normalized_quote_from_chart_metadata() {
        let server =
            MockServer::start(|_| chart(json!({"regularMarketPrice": 123.45, "currency": "USD"})))
                .await;
        let quote = client_for(&server, 2000)
            .fetch_quote(" MNDY ")
            .await
            .unwrap();
        assert_eq!(
            quote,
            MarketQuote {
                symbol: "MNDY".to_string(),
                price: 123.45,
                currency: Some("USD".to_string()),
                fetched_at: FETCHED_AT.to_string(),
            }
        );
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path_and_query, "/MNDY?range=1d&interval=1d");
        assert_eq!(
            requests[0].header("accept").as_deref(),
            Some("application/json")
        );
    }

    #[tokio::test]
    async fn symbols_are_percent_encoded_like_encode_uri_component() {
        let server = MockServer::start(|_| chart(json!({"previousClose": 3.72}))).await;
        let quote = client_for(&server, 2000)
            .fetch_quote("USDILS=X")
            .await
            .unwrap();
        assert_eq!(quote.symbol, "USDILS=X");
        assert_eq!(quote.price, 3.72);
        assert_eq!(quote.currency, None);
        assert_eq!(
            server.requests()[0].path_and_query,
            "/USDILS%3DX?range=1d&interval=1d"
        );
    }

    #[tokio::test]
    async fn the_base_url_may_end_with_a_slash() {
        let server = MockServer::start(|_| chart(json!({"regularMarketPrice": 1}))).await;
        let base = format!("{}/market/", server.origin);
        let client = MarketClient::new(Some(&base), clock()).unwrap();
        client.fetch_quote("MSFT").await.unwrap();
        assert_eq!(
            server.requests()[0].path_and_query,
            "/market/MSFT?range=1d&interval=1d"
        );
    }

    #[tokio::test]
    async fn blank_symbols_are_rejected_before_any_request() {
        let server = MockServer::start(|_| chart(json!({"regularMarketPrice": 1}))).await;
        let err = client_for(&server, 2000)
            .fetch_quote("  \t ")
            .await
            .unwrap_err();
        assert_eq!(message(err), "Market symbol is required");
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn a_non_success_status_names_the_symbol_and_the_status_text() {
        let err = quote_from(MockResponse::text(502, "nope"))
            .await
            .unwrap_err();
        assert_eq!(
            message(err),
            "Yahoo Finance quote failed for MNDY: 502 Bad Gateway"
        );
        let err = quote_from(MockResponse::json(
            500,
            json!({"error": "synthetic market failure"}),
        ))
        .await
        .unwrap_err();
        assert_eq!(
            message(err),
            "Yahoo Finance quote failed for MNDY: 500 Internal Server Error"
        );
    }

    #[tokio::test]
    async fn a_response_without_a_usable_price_is_rejected() {
        let missing = "Yahoo Finance quote did not include a price for MNDY";
        for body in [
            chart(json!({"currency": "USD"})),
            // A string is a value, so `??` does not fall back to the previous close.
            chart(json!({"regularMarketPrice": "5", "previousClose": 4})),
            chart(json!({"regularMarketPrice": true})),
            chart(json!("meta is not an object")),
            MockResponse::json(200, json!({})),
            MockResponse::json(200, json!([])),
            MockResponse::json(200, json!("text")),
            MockResponse::json(200, json!(42)),
            MockResponse::json(200, json!({"chart": null})),
            MockResponse::json(200, json!({"chart": {"result": []}})),
            MockResponse::json(200, json!({"chart": {"result": [null]}})),
            MockResponse::json(200, json!({"chart": {"result": "abc"}})),
            MockResponse::text(
                200,
                r#"{"chart":{"result":[{"meta":{"regularMarketPrice":1e999}}]}}"#,
            ),
        ] {
            assert_eq!(
                message(quote_from(body.clone()).await.unwrap_err()),
                missing,
                "{body:?}"
            );
        }
    }

    #[tokio::test]
    async fn null_prices_fall_back_to_the_previous_close_but_zero_is_a_price() {
        let quote = quote_from(chart(
            json!({"regularMarketPrice": null, "previousClose": 7.5}),
        ))
        .await
        .unwrap();
        assert_eq!(quote.price, 7.5);
        let quote = quote_from(chart(
            json!({"regularMarketPrice": 0, "previousClose": 7.5}),
        ))
        .await
        .unwrap();
        assert_eq!(quote.price, 0.0);
        let quote = quote_from(chart(json!({"regularMarketPrice": -0.0})))
            .await
            .unwrap();
        assert_eq!(quote.price, 0.0);
    }

    #[tokio::test]
    async fn only_string_currencies_are_reported() {
        let quote = quote_from(chart(json!({"regularMarketPrice": 1, "currency": 5})))
            .await
            .unwrap();
        assert_eq!(quote.currency, None);
        let quote = quote_from(chart(json!({"regularMarketPrice": 1, "currency": "ILS"})))
            .await
            .unwrap();
        assert_eq!(quote.currency.as_deref(), Some("ILS"));
    }

    #[tokio::test]
    async fn result_may_be_an_object_with_the_key_zero() {
        let body = MockResponse::json(
            200,
            json!({"chart": {"result": {"0": {"meta": {"regularMarketPrice": 9}}}}}),
        );
        assert_eq!(quote_from(body).await.unwrap().price, 9.0);
    }

    #[tokio::test]
    async fn bodies_that_are_not_json_report_the_v8_syntax_error() {
        let err = quote_from(MockResponse::text(200, "nope"))
            .await
            .unwrap_err();
        assert_eq!(
            message(err),
            "Unexpected token 'o', \"nope\" is not valid JSON"
        );
        let err = quote_from(MockResponse::text(200, "")).await.unwrap_err();
        assert_eq!(message(err), "Unexpected end of JSON input");
        let err = quote_from(MockResponse::text(200, "null"))
            .await
            .unwrap_err();
        assert_eq!(message(err), NULL_JSON_MESSAGE);
    }

    #[tokio::test]
    async fn a_byte_order_mark_is_ignored() {
        let body = format!(
            "\u{feff}{}",
            json!({"chart": {"result": [{"meta": {"regularMarketPrice": 2}}]}})
        );
        assert_eq!(
            quote_from(MockResponse::text(200, &body))
                .await
                .unwrap()
                .price,
            2.0
        );
    }

    #[tokio::test]
    async fn network_errors_are_fetch_failed() {
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let client = MarketClient::new(Some(&format!("http://{closed}")), clock()).unwrap();
        assert_eq!(
            message(client.fetch_quote("MNDY").await.unwrap_err()),
            "fetch failed"
        );
    }

    #[tokio::test]
    async fn slow_requests_time_out_as_market_data_timeouts() {
        let server = MockServer::start(|_| MockResponse::hang()).await;
        match client_for(&server, 50)
            .fetch_quote("MNDY")
            .await
            .unwrap_err()
        {
            ApiError::MarketDataTimeout(message) => assert_eq!(message, TIMEOUT_MESSAGE),
            other => panic!("expected a timeout, got {other:?}"),
        }
        let (status, body) =
            ApiError::MarketDataTimeout(TIMEOUT_MESSAGE.to_string()).status_and_body();
        assert_eq!(status, 504);
        assert_eq!(
            body,
            json!({"error": "MARKET_DATA_TIMEOUT", "message": "Market data request timed out"})
        );
    }

    #[tokio::test]
    async fn the_timeout_also_covers_the_body() {
        let server =
            MockServer::start(|_| chart(json!({"regularMarketPrice": 1})).with_delay_ms(500)).await;
        let err = client_for(&server, 50)
            .fetch_quote("MNDY")
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::MarketDataTimeout(_)), "{err:?}");
    }

    #[tokio::test]
    async fn quotes_serialize_in_the_node_key_order() {
        let quote = MarketQuote {
            symbol: "MSFT".to_string(),
            price: 440.0,
            currency: None,
            fetched_at: FETCHED_AT.to_string(),
        };
        let keys: Vec<_> = quote
            .to_value()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(keys, ["symbol", "price", "currency", "fetchedAt"]);
        assert_eq!(quote.to_value()["currency"], Value::Null);
    }

    #[tokio::test]
    async fn a_pair_resolves_both_quotes_in_order() {
        let server = MockServer::start(|request| {
            if request.path().starts_with("/MSFT") {
                chart(json!({"regularMarketPrice": 440, "currency": "USD"}))
            } else {
                chart(json!({"regularMarketPrice": 3.6, "currency": "ILS"}))
            }
        })
        .await;
        let (stock, fx) = client_for(&server, 2000)
            .fetch_pair("MSFT", "USDILS=X")
            .await
            .unwrap();
        assert_eq!((stock.symbol.as_str(), stock.price), ("MSFT", 440.0));
        assert_eq!((fx.symbol.as_str(), fx.price), ("USDILS=X", 3.6));
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn the_first_failure_wins_without_waiting_for_the_other_request() {
        let server = MockServer::start(|request| {
            if request.path().starts_with("/MSFT") {
                MockResponse::text(500, "boom")
            } else {
                MockResponse::hang()
            }
        })
        .await;
        let client = client_for(&server, 5000);
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            client.fetch_pair("MSFT", "USDILS=X"),
        )
        .await
        .expect("must not wait for the hanging request")
        .unwrap_err();
        assert_eq!(
            message(err),
            "Yahoo Finance quote failed for MSFT: 500 Internal Server Error"
        );
        // Both requests were sent; the slow one is simply left alone.
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn the_earlier_failure_is_reported_whichever_symbol_it_is() {
        for (slow, expected) in [("USDILS", "MSFT"), ("MSFT", "USDILS=X")] {
            let server = MockServer::start(move |request| {
                let reply = MockResponse::text(429, "slow down");
                if request.path().starts_with(&format!("/{slow}")) {
                    reply.with_delay_ms(300)
                } else {
                    reply
                }
            })
            .await;
            let err = client_for(&server, 5000)
                .fetch_pair("MSFT", "USDILS=X")
                .await
                .unwrap_err();
            assert_eq!(
                message(err),
                format!("Yahoo Finance quote failed for {expected}: 429 Too Many Requests")
            );
        }
    }
}
