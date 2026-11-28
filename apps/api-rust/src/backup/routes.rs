//! `backup/routes.ts`: `POST /backup/excel`.
//!
//! Order of the checks: demo mode (`409`), no Graph workbook (`503`), the body (`400`), the
//! state read, the Graph token (`400`) and, last, the `EXPENSES_GRAPH_WRITES=false` refusal, so a
//! disabled server never makes a Graph request.

use serde_json::Value;

use crate::demo::controller::{lock, DemoController};
use crate::error::{ApiError, ApiResult};
use crate::graph::client::writes_disabled;
use crate::graph::{ExcelWriter, SyncMode, SyncOptions};
use crate::http::express::RouteDef;
use crate::jsval::JsVal;
use crate::model::StateSnapshot;
use crate::schemas;
use crate::zod::{self, ZFail};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupRoute {
    Excel,
}

pub const ROUTES: &[RouteDef<BackupRoute>] = &[RouteDef {
    method: "post",
    pattern: "/backup/excel",
    handler: BackupRoute::Excel,
}];

/// What the backup route needs from the server.
pub struct BackupDeps<'a> {
    pub demo: &'a DemoController,
    /// Only present in graph mode.
    pub writer: Option<&'a ExcelWriter>,
    /// The token the `conditionalGraphToken` gate recorded. The gate does not run in demo mode,
    /// in dump mode or for case/slash variants of the path, so it can be absent here.
    pub graph_token: Option<&'a str>,
}

pub async fn handle(route: BackupRoute, body: &JsVal, deps: &BackupDeps<'_>) -> ApiResult<Value> {
    match route {
        BackupRoute::Excel => excel(body, deps).await,
    }
}

async fn excel(body: &JsVal, deps: &BackupDeps<'_>) -> ApiResult<Value> {
    if deps.demo.is_active() {
        return Err(ApiError::coded(
            409,
            "DEMO_MODE_ACTIVE",
            "Excel backup is disabled while demo mode is on. Turn off demo mode in Settings to back up.",
        ));
    }
    let Some(writer) = deps.writer else {
        return Err(ApiError::coded(
            503,
            "GRAPH_NOT_CONFIGURED",
            "Excel backup is unavailable: no Graph workbook is configured for this server.",
        ));
    };
    let parsed = zod::parse(body, schemas::backup_body).map_err(|failure| match failure {
        ZFail::Issues(issues) => ApiError::bad_request_issues(issues),
        ZFail::Thrown(message) => ApiError::Internal(message),
    })?;
    let options = SyncOptions {
        mode: match parsed.mode.as_deref() {
            Some("new") => SyncMode::New,
            _ => SyncMode::Overwrite,
        },
        target_sheet: parsed.target_sheet,
        raw_sheet_name: parsed.raw_sheet_name,
    };
    let state = read_state(deps.demo).await?;
    let Some(token) = deps.graph_token else {
        return Err(ApiError::coded(
            400,
            "GRAPH_TOKEN_MISSING",
            "X-MS-Graph-Token header is required for Excel backup",
        ));
    };
    if !writer.writes_enabled() {
        return Err(writes_disabled());
    }
    writer.sync(&state, token, &options).await
}

/// The snapshot of the real database, read off the async executor.
async fn read_state(demo: &DemoController) -> ApiResult<StateSnapshot> {
    let repo = demo.repo();
    match tokio::task::spawn_blocking(move || lock(&repo).snapshot()).await {
        Ok(result) => result.map_err(ApiError::from),
        Err(err) => Err(ApiError::internal(format!("blocking task failed: {err}"))),
    }
}
