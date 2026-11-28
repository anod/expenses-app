//! Synthetic Graph and Yahoo fixtures shared by the route and server tests.
//!
//! Nothing here comes from a real workbook: the sheets, the numbers and the quotes are invented.

#![allow(dead_code)]

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{TimeZone, Utc};
use serde_json::{json, Value};

use crate::clock::{fixed_clock, Clock};
use crate::db::{open_memory, StateRepo};
use crate::demo::controller::{DemoController, SharedRepo};
use crate::esop::reader::EsopReader;
use crate::graph::client::GraphClientOptions;
use crate::graph::resolver::SharingUrl;
use crate::graph::{ExcelWriter, GraphClient, WorkbookResolver};
use crate::jsparse;
use crate::jsval::JsVal;
use crate::testkit::{MockResponse, MockServer, Recorded};

pub const STAMP: &str = "2026-01-02T03:04:05.000Z";
pub const WORKBOOK_URL: &str = "https://onedrive.example/synthetic";
pub const WORKSHEETS: &str = "/drives/fixture-drive/items/fixture-item/workbook/worksheets";
pub const ESOP_SHEET: &str = "/drives/fixture-drive/items/fixture-item/workbook/worksheets('ESOP')";

/// A fixed clock at `hour`:00 UTC on the given day.
pub fn at(year: i32, month: u32, day: u32, hour: u32) -> Clock {
    fixed_clock(Utc.with_ymd_and_hms(year, month, day, hour, 0, 0).unwrap())
}

/// A request body as `express.json` hands it to a route.
pub fn json_body(text: &str) -> JsVal {
    let units: Vec<u16> = text.encode_utf16().collect();
    jsparse::parse_body_text(&units).expect("valid JSON body")
}

/// A demo controller over an in-memory database; its flag file lives in `dir`.
pub fn demo_controller(dir: &Path, clock: &Clock) -> DemoController {
    let connection = open_memory(clock).expect("in-memory database");
    let real: SharedRepo = Arc::new(Mutex::new(StateRepo::new(connection, Arc::clone(clock))));
    DemoController::new(
        real,
        dir.join("demo-mode.json"),
        "UTC".to_string(),
        Arc::clone(clock),
    )
    .expect("demo controller")
}

/// What the resolver reads from `/shares/<token>/driveItem`.
pub fn drive_item() -> Value {
    json!({
        "id": "fixture-item",
        "name": "synthetic.xlsx",
        "parentReference": { "driveId": "fixture-drive" },
        "lastModifiedDateTime": STAMP,
        "webUrl": "https://example.invalid/synthetic"
    })
}

/// A used range with one grant. The rate and price labels are on rows 4 and 5 (1-based), so the
/// market values are written to `D4:D5` and their stamps to `E4:E5`; the lock-down and tax cells
/// are `D6` and `D7`.
pub fn esop_range() -> Value {
    json!({
        "address": "ESOP!A1:E8",
        "rowCount": 8,
        "columnCount": 5,
        "values": [
            ["Grant Price", "Grant Date", "", "Amount", "2026-12-01"],
            [10, 43831, "", 12, 3],
            ["", "", "", "", ""],
            ["$/NIS Rate", "", "", 3.5, STAMP],
            ["Current price", "", "", 25, STAMP],
            ["Lock down period", "", "", 730, ""],
            ["Income tax", "", "", 0.4, ""],
            ["", "", "", "", ""]
        ]
    })
}

pub fn not_found(message: &str) -> MockResponse {
    MockResponse::json(
        404,
        json!({ "error": { "code": "ItemNotFound", "message": message } }),
    )
}

pub fn is_used_range(request: &Recorded) -> bool {
    request.method == "GET" && request.path().ends_with("/usedRange(valuesOnly=true)")
}

pub fn is_range_patch(request: &Recorded) -> bool {
    request.method == "PATCH" && request.path().contains("/range(address=")
}

/// The workbook a Graph-mode ESOP reader talks to: the share resolves, the used range is
/// `range`, and range writes succeed.
pub fn esop_workbook_response(request: &Recorded, range: &Value) -> MockResponse {
    if request.path().starts_with("/shares/") {
        MockResponse::json(200, drive_item())
    } else if is_used_range(request) {
        MockResponse::json(200, range.clone())
    } else if is_range_patch(request) {
        MockResponse::json(200, json!({}))
    } else {
        not_found("no route")
    }
}

pub fn esop_workbook_script(
    range: Value,
) -> impl Fn(&Recorded) -> MockResponse + Send + Sync + 'static {
    move |request| esop_workbook_response(request, &range)
}

/// The workbook the Excel backup writes to: it has `sheets`, and adding, clearing and writing
/// ranges all succeed.
pub fn backup_workbook_response(request: &Recorded, sheets: &[&str]) -> MockResponse {
    let path = request.path().to_string();
    if path.starts_with("/shares/") {
        MockResponse::json(200, drive_item())
    } else if request.method == "GET" && path == WORKSHEETS {
        let value: Vec<Value> = sheets
            .iter()
            .enumerate()
            .map(|(index, name)| json!({ "id": format!("sheet-{index}"), "name": name }))
            .collect();
        MockResponse::json(200, json!({ "value": value }))
    } else if request.method == "POST" && path == format!("{WORKSHEETS}/add") {
        MockResponse::json(201, json!({ "id": "new", "name": "added" }))
    } else if request.method == "POST" && path.ends_with("/usedRange/clear") {
        MockResponse::json(200, json!({}))
    } else if request.method == "PATCH" && path.contains("/range(address='") {
        MockResponse::json(200, json!({}))
    } else {
        not_found("no route")
    }
}

pub fn backup_workbook_script(
    sheets: &'static [&'static str],
) -> impl Fn(&Recorded) -> MockResponse + Send + Sync + 'static {
    move |request| backup_workbook_response(request, sheets)
}

/// A Yahoo chart answer carrying `meta`.
pub fn chart(meta: Value) -> MockResponse {
    MockResponse::json(200, json!({ "chart": { "result": [{ "meta": meta }] } }))
}

/// `USDILS=X` quotes 3.6 ILS and every other symbol 440 USD, like the mock in `routes.test.ts`.
pub fn yahoo_script(request: &Recorded) -> MockResponse {
    if request.path().starts_with("/USDILS%3DX") {
        chart(json!({ "regularMarketPrice": 3.6, "currency": "ILS" }))
    } else {
        chart(json!({ "regularMarketPrice": 440, "currency": "USD" }))
    }
}

/// A Graph client against `server` that never retries.
pub fn graph_client(server: &MockServer, writes_enabled: bool) -> Arc<GraphClient> {
    let mut options = GraphClientOptions::new(server.origin.clone(), Duration::from_secs(2));
    options.max_retries = 0;
    options.writes_enabled = writes_enabled;
    Arc::new(GraphClient::new(options).expect("graph client"))
}

fn resolver(client: &Arc<GraphClient>) -> Arc<WorkbookResolver> {
    Arc::new(WorkbookResolver::new(
        Arc::clone(client),
        SharingUrl::Fixed(Some(WORKBOOK_URL.to_string())),
    ))
}

pub fn esop_reader(
    server: &MockServer,
    worksheet: &str,
    writes_enabled: bool,
    clock: Clock,
) -> EsopReader {
    let client = graph_client(server, writes_enabled);
    let resolver = resolver(&client);
    EsopReader::new(client, resolver, worksheet.to_string(), clock)
}

pub fn excel_writer(server: &MockServer, writes_enabled: bool, clock: Clock) -> ExcelWriter {
    let client = graph_client(server, writes_enabled);
    let resolver = resolver(&client);
    ExcelWriter::new(client, resolver, clock)
}

/// The range writes the server received, ordered by path so parallel writes compare stably.
pub fn range_patches(server: &MockServer) -> Vec<Recorded> {
    let mut patches: Vec<Recorded> = server
        .requests()
        .into_iter()
        .filter(is_range_patch)
        .collect();
    patches.sort_by(|a, b| a.path_and_query.cmp(&b.path_and_query));
    patches
}

/// Every request that is not a GET.
pub fn writes(server: &MockServer) -> Vec<Recorded> {
    server
        .requests()
        .into_iter()
        .filter(|request| request.method != "GET")
        .collect()
}
