//! Route tests for `POST /api/backup/excel`: the order of the checks in `backup/routes.ts` and
//! the requests the backup sends to a loopback Graph workbook.

use serde_json::{json, Value};

use super::routes::{handle, BackupDeps, BackupRoute};
use crate::demo::controller::{lock, DemoController};
use crate::fixtures::{self, at, json_body, WORKSHEETS};
use crate::graph::ExcelWriter;
use crate::jsfmt;
use crate::model::LedgerEntry;
use crate::testkit::MockServer;

const TOKEN: &str = "token-1";

fn demo_refusal() -> Value {
    json!({
        "error": "DEMO_MODE_ACTIVE",
        "message": "Excel backup is disabled while demo mode is on. Turn off demo mode in Settings to back up."
    })
}

fn not_configured() -> Value {
    json!({
        "error": "GRAPH_NOT_CONFIGURED",
        "message": "Excel backup is unavailable: no Graph workbook is configured for this server."
    })
}

fn token_missing() -> Value {
    json!({
        "error": "GRAPH_TOKEN_MISSING",
        "message": "X-MS-Graph-Token header is required for Excel backup"
    })
}

/// `METHOD path` for every request the workbook received. The sharing token and the written
/// range depend on the sharing URL and on the state, so they are left out.
fn sequence(server: &MockServer) -> Vec<String> {
    server
        .requests()
        .iter()
        .map(|request| {
            let path = request.path();
            let path = if path.starts_with("/shares/") {
                "shares"
            } else if let Some(index) = path.find("/range(address=") {
                &path[..index + "/range".len()]
            } else {
                path
            };
            format!("{} {path}", request.method)
        })
        .collect()
}

/// The backup route over an in-memory database and a loopback Graph workbook.
struct Rig {
    _dir: tempfile::TempDir,
    demo: DemoController,
    graph: MockServer,
    writer: Option<ExcelWriter>,
}

impl Rig {
    /// Graph mode over a workbook holding `sheets`; `writes` is `EXPENSES_GRAPH_WRITES`.
    async fn with_sheets(sheets: &'static [&'static str], writes: bool) -> Rig {
        Rig::over(sheets, Some(writes)).await
    }

    /// Dump mode: no Graph workbook is configured.
    async fn without_writer() -> Rig {
        Rig::over(&["Sheet1"], None).await
    }

    async fn over(sheets: &'static [&'static str], writes: Option<bool>) -> Rig {
        let clock = at(2026, 11, 27, 12);
        let dir = tempfile::tempdir().expect("temp dir");
        let demo = fixtures::demo_controller(dir.path(), &clock);
        let graph = MockServer::start(fixtures::backup_workbook_script(sheets)).await;
        let writer =
            writes.map(|writes| fixtures::excel_writer(&graph, writes, at(2026, 5, 15, 20)));
        Rig {
            _dir: dir,
            demo,
            graph,
            writer,
        }
    }

    async fn backup(&self, body: &str, token: Option<&str>) -> (u16, Value) {
        let deps = BackupDeps {
            demo: &self.demo,
            writer: self.writer.as_ref(),
            graph_token: token,
        };
        match handle(BackupRoute::Excel, &json_body(body), &deps).await {
            Ok(value) => (200, value),
            Err(error) => error.status_and_body(),
        }
    }
}

#[tokio::test]
async fn demo_mode_refuses_the_backup_before_anything_else() {
    let rig = Rig::with_sheets(&["Sheet1"], true).await;
    rig.demo.set_active(true).expect("demo mode on");
    for body in ["{}", r#"{"mode":"invalid"}"#] {
        assert_eq!(rig.backup(body, Some(TOKEN)).await, (409, demo_refusal()));
    }
    assert!(rig.graph.requests().is_empty());

    let rig = Rig::without_writer().await;
    rig.demo.set_active(true).expect("demo mode on");
    assert_eq!(rig.backup("{}", None).await, (409, demo_refusal()));
}

#[tokio::test]
async fn without_a_workbook_the_backup_is_a_503_whatever_the_body() {
    let rig = Rig::without_writer().await;
    for body in ["{}", r#"{"mode":"x","extra":1}"#] {
        assert_eq!(rig.backup(body, Some(TOKEN)).await, (503, not_configured()));
    }
}

#[tokio::test]
async fn the_body_is_validated_before_the_token_and_the_write_switch() {
    // Writes are disabled and there is no token: the body error still comes first.
    let rig = Rig::with_sheets(&["Sheet1"], false).await;
    let too_long = json!({ "rawSheetName": "x".repeat(32) }).to_string();
    let cases = [
        (
            r#"{"mode":"invalid"}"#.to_string(),
            json!({
                "received": "invalid",
                "code": "invalid_enum_value",
                "options": ["overwrite", "new"],
                "path": ["mode"],
                "message": "Invalid enum value. Expected 'overwrite' | 'new', received 'invalid'"
            }),
        ),
        (
            r#"{"extra":1}"#.to_string(),
            json!({
                "code": "unrecognized_keys",
                "keys": ["extra"],
                "path": [],
                "message": "Unrecognized key(s) in object: 'extra'"
            }),
        ),
        (
            r#"{"targetSheet":"   "}"#.to_string(),
            json!({
                "code": "too_small",
                "minimum": 1,
                "type": "string",
                "inclusive": true,
                "exact": false,
                "message": "String must contain at least 1 character(s)",
                "path": ["targetSheet"]
            }),
        ),
        (
            too_long,
            json!({
                "code": "too_big",
                "maximum": 31,
                "type": "string",
                "inclusive": true,
                "exact": false,
                "message": "String must contain at most 31 character(s)",
                "path": ["rawSheetName"]
            }),
        ),
        (
            "[]".to_string(),
            json!({
                "code": "invalid_type",
                "expected": "object",
                "received": "array",
                "path": [],
                "message": "Expected object, received array"
            }),
        ),
    ];
    // Compared as wire text: zod's limits are floats, and the key order is part of the contract.
    for (request, issue) in cases {
        let (status, body) = rig.backup(&request, None).await;
        assert_eq!(status, 400, "body {request}");
        assert_eq!(
            jsfmt::to_string(&body),
            jsfmt::to_string(&json!({ "error": "BAD_REQUEST", "issues": [issue] })),
            "body {request}"
        );
    }
    assert!(rig.graph.requests().is_empty());
}

#[tokio::test]
async fn the_graph_token_is_required_once_the_body_is_valid() {
    let rig = Rig::with_sheets(&["Sheet1"], true).await;
    assert_eq!(rig.backup("{}", None).await, (400, token_missing()));
    assert!(rig.graph.requests().is_empty());
}

#[tokio::test]
async fn disabled_writes_are_refused_before_any_graph_traffic() {
    let rig = Rig::with_sheets(&["Sheet1"], false).await;
    assert_eq!(
        rig.backup("{}", Some(TOKEN)).await,
        (
            403,
            json!({
                "error": "GRAPH_WRITES_DISABLED",
                "message": "Microsoft Graph writes are disabled on this server (EXPENSES_GRAPH_WRITES=false)."
            })
        )
    );
    // The token check is still ahead of the write switch.
    assert_eq!(rig.backup("{}", None).await, (400, token_missing()));
    assert!(rig.graph.requests().is_empty());
}

#[tokio::test]
async fn the_backup_creates_the_default_sheets_and_writes_both_grids() {
    let rig = Rig::with_sheets(&["Sheet1", "ESOP"], true).await;
    let (status, body) = rig.backup("{}", Some(TOKEN)).await;
    assert_eq!(status, 200);
    let object = body.as_object().expect("an object");
    assert_eq!(
        object.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "workbook",
            "targetSheet",
            "rawSheet",
            "mode",
            "anchorRows",
            "anchorCols",
            "rawRows",
            "syncedAt"
        ]
    );
    assert_eq!(body["workbook"], "synthetic.xlsx");
    assert_eq!(body["targetSheet"], "Snapshot");
    assert_eq!(body["rawSheet"], "StateRaw");
    assert_eq!(body["mode"], "overwrite");
    assert_eq!(body["syncedAt"], "2026-05-15T20:00:00.000Z");
    for count in ["anchorRows", "anchorCols", "rawRows"] {
        assert!(body[count].as_u64().is_some_and(|n| n > 0), "{count}");
    }

    assert_eq!(
        sequence(&rig.graph),
        [
            "GET shares".to_string(),
            format!("GET {WORKSHEETS}"),
            format!("POST {WORKSHEETS}/add"),
            format!("POST {WORKSHEETS}/add"),
            format!("PATCH {WORKSHEETS}('Snapshot')/range"),
            format!("PATCH {WORKSHEETS}('StateRaw')/range"),
        ]
    );
    for request in rig.graph.requests() {
        assert_eq!(
            request.header("authorization").as_deref(),
            Some("Bearer token-1"),
            "{} {}",
            request.method,
            request.path()
        );
    }
}

#[tokio::test]
async fn custom_sheet_names_are_trimmed_and_existing_sheets_are_cleared() {
    let rig = Rig::with_sheets(&["Sheet1", "Mine", "Raw"], true).await;
    let (status, body) = rig
        .backup(
            r#"{"targetSheet":"  Mine ","rawSheetName":" Raw  ","mode":"overwrite"}"#,
            Some(TOKEN),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["targetSheet"], "Mine");
    assert_eq!(body["rawSheet"], "Raw");
    assert_eq!(
        sequence(&rig.graph),
        [
            "GET shares".to_string(),
            format!("GET {WORKSHEETS}"),
            format!("POST {WORKSHEETS}('Mine')/usedRange/clear"),
            format!("POST {WORKSHEETS}('Raw')/usedRange/clear"),
            format!("PATCH {WORKSHEETS}('Mine')/range"),
            format!("PATCH {WORKSHEETS}('Raw')/range"),
        ]
    );
}

#[tokio::test]
async fn new_mode_stamps_the_target_sheet_when_the_name_is_taken() {
    let rig = Rig::with_sheets(&["Sheet1", "Snapshot"], true).await;
    let (status, body) = rig.backup(r#"{"mode":"new"}"#, Some(TOKEN)).await;
    assert_eq!(status, 200);
    assert_eq!(body["mode"], "new");
    assert_eq!(body["targetSheet"], "Snapshot-2026-05-15T20-00-00");
    assert_eq!(body["rawSheet"], "StateRaw");
    let added: Vec<Value> = rig
        .graph
        .requests()
        .iter()
        .filter(|request| request.method == "POST" && request.path().ends_with("/add"))
        .map(|request| request.json())
        .collect();
    assert_eq!(
        added,
        [
            json!({ "name": "Snapshot-2026-05-15T20-00-00" }),
            json!({ "name": "StateRaw" })
        ]
    );
}

#[tokio::test]
async fn the_backup_writes_the_state_of_the_live_database() {
    let rig = Rig::with_sheets(&["Sheet1"], true).await;
    let (_, before) = rig.backup("{}", Some(TOKEN)).await;
    let repo = rig.demo.repo();
    lock(&repo)
        .upsert_ledger(&LedgerEntry {
            id: "synthetic-1".to_string(),
            description: "Synthetic".to_string(),
            amount: -10.0,
            channel: "bank".to_string(),
            date: "2026-06-01".to_string(),
            status: "pending".to_string(),
            recurring_id: None,
            occurrence_key: None,
        })
        .expect("ledger entry");
    let (status, after) = rig.backup("{}", Some(TOKEN)).await;
    assert_eq!(status, 200);
    assert_eq!(
        after["rawRows"].as_u64(),
        before["rawRows"].as_u64().map(|rows| rows + 1)
    );
}
