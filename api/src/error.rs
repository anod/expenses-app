//! The error vocabulary of the API and its mapping onto the Node `errorHandler` contract
//! (status + `{ error, message }` body).

use serde_json::{json, Value};

/// A non-2xx answer from Microsoft Graph (`GraphError` in the Node API).
#[derive(Debug, Clone)]
pub struct GraphError {
    pub status: u16,
    pub code: Option<String>,
    pub message: String,
    pub retryable: bool,
}

/// Everything a route can fail with. Each variant corresponds to a branch of the Node
/// `errorHandler` (or to a route that answers with an explicit status and body).
#[derive(Debug, Clone)]
pub enum ApiError {
    /// An `Error` tagged with a 4xx `status` (and optionally a `code`): `{ error: code ||
    /// 'BAD_REQUEST', message }`.
    Client {
        status: u16,
        code: Option<String>,
        message: String,
    },
    /// A response the route chose itself.
    Body {
        status: u16,
        body: Value,
    },
    /// `NoDumpFoundError`.
    NoDumpFound {
        dumps_dir: String,
    },
    Graph(GraphError),
    GraphTimeout(String),
    MarketDataTimeout(String),
    /// Anything else: 500 `INTERNAL_ERROR`.
    Internal(String),
}

pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    pub fn client(status: u16, message: impl Into<String>) -> Self {
        Self::Client {
            status,
            code: None,
            message: message.into(),
        }
    }

    pub fn client_with_code(
        status: u16,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self::Client {
            status,
            code: Some(code.into()),
            message: message.into(),
        }
    }

    /// `400 { error: 'BAD_REQUEST', message }`
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::client(400, message)
    }

    pub fn body(status: u16, body: Value) -> Self {
        Self::Body { status, body }
    }

    /// `{ error, message }` with an explicit status.
    pub fn coded(status: u16, error: &str, message: &str) -> Self {
        Self::Body {
            status,
            body: json!({ "error": error, "message": message }),
        }
    }

    /// `400 { error: 'VALIDATION', issues }` (forecast and ESOP routes).
    pub fn validation(issues: Vec<Value>) -> Self {
        Self::Body {
            status: 400,
            body: json!({ "error": "VALIDATION", "issues": issues }),
        }
    }

    /// `400 { error: 'BAD_REQUEST', issues }` (demo and backup routes).
    pub fn bad_request_issues(issues: Vec<Value>) -> Self {
        Self::Body {
            status: 400,
            body: json!({ "error": "BAD_REQUEST", "issues": issues }),
        }
    }

    /// `404 { error: 'NOT_FOUND' }`
    pub fn not_found() -> Self {
        Self::Body {
            status: 404,
            body: json!({ "error": "NOT_FOUND" }),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }

    /// The HTTP status and JSON body the Node `errorHandler` would produce.
    pub fn status_and_body(&self) -> (u16, Value) {
        match self {
            Self::Client {
                status,
                code,
                message,
            } => {
                let code = match code {
                    Some(code) if !code.is_empty() => code.as_str(),
                    _ => "BAD_REQUEST",
                };
                (*status, json!({ "error": code, "message": message }))
            }
            Self::Body { status, body } => (*status, body.clone()),
            Self::NoDumpFound { dumps_dir } => (
                503,
                json!({
                    "error": "NO_DUMP_FOUND",
                    "message": format!(
                        "No dump file found in {dumps_dir}. Run `npm run dump` first."
                    ),
                }),
            ),
            Self::Graph(err) => {
                let code = err.code.as_deref().unwrap_or("GRAPH_ERROR");
                let mut status = err.status;
                let message = match err.status {
                    401 => "Microsoft Graph rejected the access token. Sign in again.".to_string(),
                    403 => format!(
                        "Microsoft Graph denied access ({code}). Check that the signed-in \
                         account has access to the workbook and that scopes GRAPH_SCOPES are \
                         granted."
                    ),
                    404 => format!(
                        "Workbook or worksheet not found ({code}). Verify ONEDRIVE_WORKBOOK_URL \
                         and WORKSHEET_NAME."
                    ),
                    other => {
                        if (500..600).contains(&other) {
                            status = 502;
                        }
                        err.message.clone()
                    }
                };
                (status, json!({ "error": code, "message": message }))
            }
            Self::GraphTimeout(message) => {
                (504, json!({ "error": "GRAPH_TIMEOUT", "message": message }))
            }
            Self::MarketDataTimeout(message) => (
                504,
                json!({ "error": "MARKET_DATA_TIMEOUT", "message": message }),
            ),
            Self::Internal(message) => (
                500,
                json!({ "error": "INTERNAL_ERROR", "message": message }),
            ),
        }
    }

    /// True for the answers Node logs at `warn` rather than `error`.
    pub fn is_client_visible(&self) -> bool {
        !matches!(self, Self::Internal(_))
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (status, body) = self.status_and_body();
        write!(f, "{status} {body}")
    }
}

impl std::error::Error for ApiError {}

/// The message better-sqlite3 would carry: SQLite's own error text.
pub fn sqlite_message(err: &rusqlite::Error) -> String {
    match err {
        rusqlite::Error::SqliteFailure(_, Some(message)) => message.clone(),
        other => other.to_string(),
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Internal(sqlite_message(&err))
    }
}

impl From<GraphError> for ApiError {
    fn from(err: GraphError) -> Self {
        Self::Graph(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_errors_are_rewritten_like_the_node_handler() {
        let err = |status: u16, code: Option<&str>| {
            ApiError::Graph(GraphError {
                status,
                code: code.map(str::to_string),
                message: "raw".into(),
                retryable: false,
            })
            .status_and_body()
        };
        assert_eq!(
            err(401, None),
            (
                401,
                json!({"error": "GRAPH_ERROR", "message": "Microsoft Graph rejected the access token. Sign in again."})
            )
        );
        let (status, body) = err(403, Some("accessDenied"));
        assert_eq!(status, 403);
        assert_eq!(
            body["message"],
            "Microsoft Graph denied access (accessDenied). Check that the signed-in account has access to the workbook and that scopes GRAPH_SCOPES are granted."
        );
        let (status, body) = err(404, Some("itemNotFound"));
        assert_eq!(status, 404);
        assert_eq!(
            body["message"],
            "Workbook or worksheet not found (itemNotFound). Verify ONEDRIVE_WORKBOOK_URL and WORKSHEET_NAME."
        );
        assert_eq!(
            err(500, Some("x")),
            (502, json!({"error": "x", "message": "raw"}))
        );
        assert_eq!(
            err(429, None),
            (429, json!({"error": "GRAPH_ERROR", "message": "raw"}))
        );
        assert_eq!(
            err(400, Some("bad")),
            (400, json!({"error": "bad", "message": "raw"}))
        );
    }

    #[test]
    fn client_errors_fall_back_to_bad_request() {
        assert_eq!(
            ApiError::client(400, "x").status_and_body(),
            (400, json!({"error": "BAD_REQUEST", "message": "x"}))
        );
        assert_eq!(
            ApiError::client_with_code(415, "", "x").status_and_body().1["error"],
            "BAD_REQUEST"
        );
        assert_eq!(
            ApiError::client_with_code(400, "Z_DATA_ERROR", "x")
                .status_and_body()
                .1["error"],
            "Z_DATA_ERROR"
        );
    }

    #[test]
    fn missing_dump_names_the_directory() {
        let (status, body) = ApiError::NoDumpFound {
            dumps_dir: "/data/dumps".into(),
        }
        .status_and_body();
        assert_eq!(status, 503);
        assert_eq!(
            body["message"],
            "No dump file found in /data/dumps. Run `npm run dump` first."
        );
    }
}
