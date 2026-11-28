//! `graph/workbookResolver.ts`: resolves the configured OneDrive sharing URL to the `driveId` and
//! `itemId` that every other Graph call needs, and caches the answer until the URL changes or
//! Graph reports that the workbook is gone.

use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::Serialize;
use serde_json::Value;

use crate::demo::controller::lock;
use crate::error::ApiError;
use crate::graph::client::{js_string, GraphClient};
use crate::jsfmt::number_to_string;

pub const NO_WORKBOOK_URL_MESSAGE: &str =
    "No OneDrive workbook URL configured. Set it in Settings or via ONEDRIVE_WORKBOOK_URL.";
pub const MISSING_IDS_MESSAGE: &str = "driveItem response missing driveId or itemId";

/// `'u!' + base64url(utf8(url))` without padding: the token expected by `/shares/{token}`.
pub fn encode_sharing_url(url: &str) -> String {
    format!("u!{}", URL_SAFE_NO_PAD.encode(url.as_bytes()))
}

/// The resolved workbook. Serialized as-is for `GET /api/workbook/status` and
/// `GET /api/esop/status`, so the field order and the null/absent rules follow the Node object:
/// a missing `name` is omitted, the other two optional fields are `null`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveItemRef {
    pub drive_id: String,
    pub item_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub last_modified_date_time: Option<String>,
    pub web_url: Option<String>,
}

type UrlGetter = Arc<dyn Fn() -> Result<Option<String>, ApiError> + Send + Sync>;

/// Where the sharing URL comes from. The dynamic form reads the user's settings (SQLite) on
/// every resolve, so it runs on the blocking pool.
pub enum SharingUrl {
    Fixed(Option<String>),
    Dynamic(UrlGetter),
}

impl SharingUrl {
    pub fn dynamic(
        getter: impl Fn() -> Result<Option<String>, ApiError> + Send + Sync + 'static,
    ) -> Self {
        Self::Dynamic(Arc::new(getter))
    }
}

pub struct WorkbookResolver {
    client: Arc<GraphClient>,
    sharing_url: SharingUrl,
    cache: Mutex<Option<(String, DriveItemRef)>>,
}

impl WorkbookResolver {
    pub fn new(client: Arc<GraphClient>, sharing_url: SharingUrl) -> Self {
        Self {
            client,
            sharing_url,
            cache: Mutex::new(None),
        }
    }

    pub fn invalidate(&self) {
        *lock(&self.cache) = None;
    }

    /// Callers that hit a 404 on the workbook force a re-resolution on the next request.
    pub fn invalidate_on_not_found(&self, err: &ApiError) {
        if matches!(err, ApiError::Graph(graph) if graph.status == 404) {
            self.invalidate();
        }
    }

    async fn current_url(&self) -> Result<Option<String>, ApiError> {
        match &self.sharing_url {
            SharingUrl::Fixed(url) => Ok(url.clone()),
            SharingUrl::Dynamic(getter) => {
                let getter = Arc::clone(getter);
                tokio::task::spawn_blocking(move || getter())
                    .await
                    .map_err(|err| {
                        ApiError::Internal(format!("workbook url lookup failed: {err}"))
                    })?
            }
        }
    }

    pub async fn resolve(&self, access_token: &str) -> Result<DriveItemRef, ApiError> {
        let url = match self.current_url().await? {
            Some(url) if !url.is_empty() => url,
            _ => return Err(ApiError::Internal(NO_WORKBOOK_URL_MESSAGE.to_string())),
        };
        if let Some((cached_url, item)) = lock(&self.cache).as_ref() {
            if *cached_url == url {
                return Ok(item.clone());
            }
        }
        let path = format!(
            "/shares/{}/driveItem?$select=id,name,parentReference,lastModifiedDateTime,webUrl",
            encode_sharing_url(&url)
        );
        let item = match self.client.get(access_token, &path).await {
            Ok(item) => item,
            Err(err) => {
                self.invalidate_on_not_found(&err);
                return Err(err);
            }
        };
        let resolved = drive_item_ref(&item)?;
        *lock(&self.cache) = Some((url, resolved.clone()));
        tracing::debug!(
            driveId = %resolved.drive_id,
            itemId = %resolved.item_id,
            "resolved workbook"
        );
        Ok(resolved)
    }
}

/// An identifier as JavaScript would put it into a URL template: absent for the falsy values
/// (`undefined`, `null`, `''`, `0`, `false`, `NaN`), the `String()` form for everything else.
fn truthy_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null | Value::Bool(false) => None,
        Value::String(text) if text.is_empty() => None,
        Value::Number(number) => {
            let float = number.as_f64()?;
            if float == 0.0 || float.is_nan() {
                None
            } else {
                Some(number_to_string(float))
            }
        }
        other => Some(js_string(other)),
    }
}

fn optional_text(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => Some(text.clone()),
        _ => None,
    }
}

fn drive_item_ref(item: &Value) -> Result<DriveItemRef, ApiError> {
    if item.is_null() {
        return Err(ApiError::Internal(
            "Cannot read properties of null (reading 'parentReference')".to_string(),
        ));
    }
    let drive_id = truthy_id(
        item.get("parentReference")
            .and_then(|parent| parent.get("driveId")),
    );
    let item_id = truthy_id(item.get("id"));
    match (drive_id, item_id) {
        (Some(drive_id), Some(item_id)) => Ok(DriveItemRef {
            drive_id,
            item_id,
            name: optional_text(item.get("name")),
            last_modified_date_time: optional_text(item.get("lastModifiedDateTime")),
            web_url: optional_text(item.get("webUrl")),
        }),
        _ => Err(ApiError::Internal(MISSING_IDS_MESSAGE.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::client::GraphClientOptions;
    use crate::testkit::{MockResponse, MockServer};
    use serde_json::json;
    use std::time::Duration;

    const SHARE_URL: &str = "https://onedrive/x";

    fn client_for(server: &MockServer) -> Arc<GraphClient> {
        let mut options = GraphClientOptions::new(server.origin.clone(), Duration::from_secs(2));
        options.max_retries = 0;
        Arc::new(GraphClient::new(options).unwrap())
    }

    fn fixed(server: &MockServer) -> WorkbookResolver {
        WorkbookResolver::new(
            client_for(server),
            SharingUrl::Fixed(Some(SHARE_URL.to_string())),
        )
    }

    fn item() -> Value {
        json!({
            "id": "item-1",
            "name": "Expenses.xlsx",
            "parentReference": {"driveId": "drive-1"},
            "lastModifiedDateTime": "2026-05-15T20:00:00Z",
            "webUrl": "https://example/x"
        })
    }

    fn message_of(err: ApiError) -> String {
        match err {
            ApiError::Internal(message) => message,
            other => panic!("expected an internal error, got {other:?}"),
        }
    }

    #[test]
    fn sharing_urls_are_base64url_without_padding() {
        assert_eq!(
            encode_sharing_url(
                "https://onedrive.live.com/redir?resid=1231244193912!12&authKey=1201919!12921!1"
            ),
            "u!aHR0cHM6Ly9vbmVkcml2ZS5saXZlLmNvbS9yZWRpcj9yZXNpZD0xMjMxMjQ0MTkzOTEyITEyJmF1dGhLZXk9MTIwMTkxOSExMjkyMSEx"
        );
        let encoded = encode_sharing_url("a?b/c+d==");
        assert!(encoded.starts_with("u!"));
        assert!(!encoded.contains(['+', '/', '=']));
        assert_eq!(encode_sharing_url("???>>>"), "u!Pz8_Pj4-");
    }

    #[tokio::test]
    async fn resolves_once_and_serves_the_cache() {
        let server = MockServer::start(|_| MockResponse::json(200, item())).await;
        let resolver = fixed(&server);
        let first = resolver.resolve("tok").await.unwrap();
        let second = resolver.resolve("tok").await.unwrap();
        assert_eq!(first, second);
        assert_eq!(first.drive_id, "drive-1");
        assert_eq!(first.item_id, "item-1");
        assert_eq!(first.name.as_deref(), Some("Expenses.xlsx"));
        assert_eq!(server.requests().len(), 1);
        let request = &server.requests()[0];
        assert_eq!(
            request.path_and_query,
            format!(
                "/shares/{}/driveItem?$select=id,name,parentReference,lastModifiedDateTime,webUrl",
                encode_sharing_url(SHARE_URL)
            )
        );
        assert_eq!(
            request.header("authorization").as_deref(),
            Some("Bearer tok")
        );
    }

    #[tokio::test]
    async fn a_404_invalidates_and_the_next_call_asks_again() {
        let server = MockServer::start_sequence(vec![
            MockResponse::json(200, item()),
            MockResponse::json(
                404,
                json!({"error": {"code": "itemNotFound", "message": "gone"}}),
            ),
            MockResponse::json(200, item()),
        ])
        .await;
        let resolver = fixed(&server);
        resolver.resolve("tok").await.unwrap();
        resolver.invalidate();
        let err = resolver.resolve("tok").await.unwrap_err();
        assert!(matches!(&err, ApiError::Graph(graph) if graph.status == 404));
        assert_eq!(server.requests().len(), 2);
        resolver.resolve("tok").await.unwrap();
        assert_eq!(server.requests().len(), 3);
    }

    #[tokio::test]
    async fn a_404_from_a_caller_drops_the_cached_reference() {
        let server = MockServer::start(|_| MockResponse::json(200, item())).await;
        let resolver = fixed(&server);
        resolver.resolve("tok").await.unwrap();
        resolver.invalidate_on_not_found(&ApiError::Graph(crate::error::GraphError {
            status: 500,
            code: None,
            message: "boom".to_string(),
            retryable: true,
        }));
        resolver.resolve("tok").await.unwrap();
        assert_eq!(server.requests().len(), 1);
        resolver.invalidate_on_not_found(&ApiError::Graph(crate::error::GraphError {
            status: 404,
            code: None,
            message: "gone".to_string(),
            retryable: false,
        }));
        resolver.resolve("tok").await.unwrap();
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn other_errors_keep_the_cache_and_a_missing_id_is_rejected() {
        let server = MockServer::start(|_| {
            MockResponse::json(200, json!({"id": "x", "name": "n", "parentReference": {}}))
        })
        .await;
        let resolver = fixed(&server);
        let message = message_of(resolver.resolve("tok").await.unwrap_err());
        assert!(message.contains("missing driveId or itemId"));
        assert_eq!(message, MISSING_IDS_MESSAGE);
    }

    #[tokio::test]
    async fn manual_invalidation_forces_a_second_request() {
        let server = MockServer::start(|_| MockResponse::json(200, item())).await;
        let resolver = fixed(&server);
        resolver.resolve("tok").await.unwrap();
        resolver.invalidate();
        resolver.resolve("tok").await.unwrap();
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn no_configured_url_is_an_internal_error_without_any_request() {
        let server = MockServer::start(|_| MockResponse::json(200, item())).await;
        for url in [None, Some(String::new())] {
            let resolver = WorkbookResolver::new(client_for(&server), SharingUrl::Fixed(url));
            let message = message_of(resolver.resolve("tok").await.unwrap_err());
            assert_eq!(
                message,
                "No OneDrive workbook URL configured. Set it in Settings or via ONEDRIVE_WORKBOOK_URL."
            );
        }
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn an_empty_response_is_the_javascript_type_error() {
        let server = MockServer::start(|_| MockResponse::status(200)).await;
        let message = message_of(fixed(&server).resolve("tok").await.unwrap_err());
        assert_eq!(
            message,
            "Cannot read properties of null (reading 'parentReference')"
        );
    }

    #[tokio::test]
    async fn non_object_responses_are_missing_ids() {
        for body in ["\"text\"", "42", "[1]", "true"] {
            let server = MockServer::start(move |_| MockResponse::text(200, body)).await;
            let message = message_of(fixed(&server).resolve("tok").await.unwrap_err());
            assert_eq!(message, MISSING_IDS_MESSAGE, "body {body}");
        }
    }

    #[tokio::test]
    async fn numeric_ids_are_stringified_and_falsy_ids_rejected() {
        let server = MockServer::start(|_| {
            MockResponse::json(200, json!({"id": 5, "parentReference": {"driveId": 7.5}}))
        })
        .await;
        let resolved = fixed(&server).resolve("tok").await.unwrap();
        assert_eq!(resolved.item_id, "5");
        assert_eq!(resolved.drive_id, "7.5");
        assert_eq!(resolved.name, None);
        for bad in [
            json!({"id": 0, "parentReference": {"driveId": "d"}}),
            json!({"id": "", "parentReference": {"driveId": "d"}}),
            json!({"id": "i", "parentReference": null}),
            json!({"id": "i"}),
        ] {
            assert_eq!(
                message_of(drive_item_ref(&bad).unwrap_err()),
                MISSING_IDS_MESSAGE
            );
        }
    }

    #[tokio::test]
    async fn a_changed_url_is_resolved_again() {
        let server = MockServer::start(|_| MockResponse::json(200, item())).await;
        let current = Arc::new(Mutex::new(Some("https://onedrive/a".to_string())));
        let source = Arc::clone(&current);
        let resolver = WorkbookResolver::new(
            client_for(&server),
            SharingUrl::dynamic(move || Ok(lock(&source).clone())),
        );
        resolver.resolve("tok").await.unwrap();
        resolver.resolve("tok").await.unwrap();
        assert_eq!(server.requests().len(), 1);
        *lock(&current) = Some("https://onedrive/b".to_string());
        resolver.resolve("tok").await.unwrap();
        assert_eq!(server.requests().len(), 2);
        assert!(server.requests()[1]
            .path()
            .contains(&encode_sharing_url("https://onedrive/b")));
        *lock(&current) = None;
        assert!(resolver.resolve("tok").await.is_err());
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn a_failing_url_getter_propagates() {
        let server = MockServer::start(|_| MockResponse::json(200, item())).await;
        let resolver = WorkbookResolver::new(
            client_for(&server),
            SharingUrl::dynamic(|| Err(ApiError::Internal("database is locked".to_string()))),
        );
        let message = message_of(resolver.resolve("tok").await.unwrap_err());
        assert_eq!(message, "database is locked");
        assert!(server.requests().is_empty());
    }

    #[test]
    fn the_reference_serializes_like_the_node_object() {
        let full = DriveItemRef {
            drive_id: "d".to_string(),
            item_id: "i".to_string(),
            name: Some("n.xlsx".to_string()),
            last_modified_date_time: Some("2026-01-02T03:04:05.000Z".to_string()),
            web_url: None,
        };
        assert_eq!(
            crate::jsfmt::to_string(&full),
            r#"{"driveId":"d","itemId":"i","name":"n.xlsx","lastModifiedDateTime":"2026-01-02T03:04:05.000Z","webUrl":null}"#
        );
        let nameless = DriveItemRef {
            name: None,
            last_modified_date_time: None,
            ..full
        };
        assert_eq!(
            crate::jsfmt::to_string(&nameless),
            r#"{"driveId":"d","itemId":"i","lastModifiedDateTime":null,"webUrl":null}"#
        );
    }
}
