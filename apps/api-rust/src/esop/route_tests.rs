//! Route tests for `/api/esop/*`: the ports of `esop/routes.test.ts` plus the ordering and
//! failure cases the Node suite does not cover. Graph and Yahoo are loopback mocks.

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{json, Value};

use super::market::MarketClient;
use super::reader::EsopReader;
use super::routes::{handle, EsopDeps, ROUTES};
use crate::clock::Clock;
use crate::demo::controller::DemoController;
use crate::fixtures::{self, at, json_body, ESOP_SHEET};
use crate::http::express::{route_in_router, RouterOutcome};
use crate::http::Req;
use crate::jsfmt;
use crate::testkit::{MockResponse, MockServer};

const TOKEN: &str = "graph-token-1";
/// The server clock: what `fetchedAt` and the demo calculation use.
const SERVER_NOW: &str = "2026-11-27T12:00:00.000Z";
/// The market client's clock: the stamp on every quote.
const QUOTE_STAMP: &str = "2026-05-22T00:00:00.000Z";
/// The reader's clock: `asOf` and the stamps the reader writes itself.
const READER_NOW: &str = "2026-05-01T12:00:00.000Z";

const MARKET_BODY: &str = r#"{"stockSymbol":"MSFT","fxSymbol":"USDILS=X"}"#;
const VALUES_BODY: &str = r#"{"usdNisRate":3.7,"currentPriceUsd":455}"#;
const SETTINGS_BODY: &str = r#"{"lockDownDays":365,"incomeTaxRate":0.42}"#;
const WRITES: [(&str, &str); 3] = [
    ("/esop/market/update", MARKET_BODY),
    ("/esop/market-values/update", VALUES_BODY),
    ("/esop/settings/update", SETTINGS_BODY),
];

const VALUES_EMPTY_ISSUES: &str = r#"{"error":"VALIDATION","issues":[{"code":"invalid_type","expected":"number","received":"nan","path":["usdNisRate"],"message":"Expected number, received nan"},{"code":"invalid_type","expected":"number","received":"nan","path":["currentPriceUsd"],"message":"Expected number, received nan"}]}"#;
const SETTINGS_EMPTY_ISSUES: &str = r#"{"error":"VALIDATION","issues":[{"code":"invalid_type","expected":"number","received":"nan","path":["lockDownDays"],"message":"Expected number, received nan"},{"code":"invalid_type","expected":"number","received":"nan","path":["incomeTaxRate"],"message":"Expected number, received nan"}]}"#;

fn wire(value: &Value) -> String {
    jsfmt::to_string(value)
}

fn num(value: &Value, pointer: &str) -> f64 {
    value
        .pointer(pointer)
        .and_then(Value::as_f64)
        .unwrap_or_else(|| panic!("no number at {pointer} in {value}"))
}

fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect()
}

fn paths(server: &MockServer) -> Vec<String> {
    let mut paths: Vec<String> = server
        .requests()
        .iter()
        .map(|request| request.path().to_string())
        .collect();
    paths.sort();
    paths
}

/// The ESOP routes with a demo controller over an in-memory database and loopback services.
struct Rig {
    _dir: tempfile::TempDir,
    demo: DemoController,
    market: MarketClient,
    clock: Clock,
    yahoo: MockServer,
    graph: MockServer,
    reader: Option<EsopReader>,
}

impl Rig {
    /// A graph-mode server over the synthetic ESOP workbook.
    async fn with_reader() -> Rig {
        Rig::over(Rig::workbook().await, Rig::quotes().await, Some(true)).await
    }

    /// A graph-mode server started with `EXPENSES_GRAPH_WRITES=false`.
    async fn read_only() -> Rig {
        Rig::over(Rig::workbook().await, Rig::quotes().await, Some(false)).await
    }

    /// Dump mode, or graph mode without `ESOP_WORKBOOK_URL`: there is no reader.
    async fn without_reader() -> Rig {
        Rig::over(Rig::workbook().await, Rig::quotes().await, None).await
    }

    async fn workbook() -> MockServer {
        MockServer::start(fixtures::esop_workbook_script(fixtures::esop_range())).await
    }

    async fn quotes() -> MockServer {
        MockServer::start(fixtures::yahoo_script).await
    }

    async fn over(graph: MockServer, yahoo: MockServer, reader_writes: Option<bool>) -> Rig {
        let clock = at(2026, 11, 27, 12);
        let dir = tempfile::tempdir().expect("temp dir");
        let demo = fixtures::demo_controller(dir.path(), &clock);
        let market =
            MarketClient::new(Some(yahoo.origin.as_str()), at(2026, 5, 22, 0)).expect("market");
        let reader = reader_writes
            .map(|writes| fixtures::esop_reader(&graph, "ESOP", writes, at(2026, 5, 1, 12)));
        Rig {
            _dir: dir,
            demo,
            market,
            clock,
            yahoo,
            graph,
            reader,
        }
    }

    fn demo_on(&self) {
        self.demo.set_active(true).expect("demo mode on");
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        query: &str,
        body: &str,
        token: Option<&str>,
    ) -> (u16, Value) {
        let handler = match route_in_router(ROUTES, method, path) {
            RouterOutcome::Matched { handler, .. } => handler,
            _ => panic!("{method} {path} is not an ESOP route"),
        };
        let mut headers = HeaderMap::new();
        if let Some(token) = token {
            headers.insert(
                HeaderName::from_static("x-ms-graph-token"),
                HeaderValue::from_str(token).expect("header value"),
            );
        }
        let req = Req {
            method: method.to_string(),
            path: format!("/api{path}"),
            query: query.to_string(),
            headers,
        };
        let deps = EsopDeps {
            demo: &self.demo,
            reader: self.reader.as_ref(),
            market: &self.market,
            clock: &self.clock,
        };
        match handle(handler, &req, &json_body(body), &deps).await {
            Ok(value) => (200, value),
            Err(error) => error.status_and_body(),
        }
    }

    async fn get(&self, path: &str, query: &str, token: Option<&str>) -> (u16, Value) {
        self.call("GET", path, query, "{}", token).await
    }

    async fn post(&self, path: &str, body: &str, token: Option<&str>) -> (u16, Value) {
        self.call("POST", path, "", body, token).await
    }
}

fn not_configured() -> Value {
    json!({
        "error": "ESOP_NOT_CONFIGURED",
        "message": "Set ESOP_WORKBOOK_URL and run in graph mode to enable ESOP."
    })
}

fn token_required() -> Value {
    json!({
        "error": "GRAPH_TOKEN_REQUIRED",
        "message": "Missing X-MS-Graph-Token header."
    })
}

// ---- demo mode -------------------------------------------------------------------------------

#[tokio::test]
async fn demo_esop_is_calculated_without_touching_graph_or_yahoo() {
    let rig = Rig::with_reader().await;
    rig.demo_on();
    let (status, body) = rig.get("/esop", "", None).await;
    assert_eq!(status, 200);
    assert_eq!(body["grants"].as_array().map(Vec::len), Some(3));
    assert_eq!(num(&body, "/assumptions/currentPriceUsd"), 430.0);
    assert_eq!(body["assumptions"]["asOf"], "2026-11-27");
    assert_eq!(num(&body, "/totals/netNis"), 59962.20000000001);
    assert!(rig.graph.requests().is_empty());
    assert!(rig.yahoo.requests().is_empty());
}

#[tokio::test]
async fn demo_esop_takes_query_overrides() {
    let rig = Rig::without_reader().await;
    rig.demo_on();
    let (status, body) = rig
        .get(
            "/esop",
            "usdNisRate=4&incomeTaxRate=0.3&asOf=2026-06-01",
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(num(&body, "/assumptions/usdNisRate"), 4.0);
    assert_eq!(num(&body, "/assumptions/incomeTaxRate"), 0.3);
    assert_eq!(body["assumptions"]["asOf"], "2026-06-01");
}

#[tokio::test]
async fn demo_status_names_the_demo_workbook() {
    let rig = Rig::with_reader().await;
    rig.demo_on();
    let (status, body) = rig.get("/esop/status", "", None).await;
    assert_eq!(status, 200);
    assert_eq!(
        wire(&body),
        format!(
            r#"{{"source":"demo","workbook":{{"name":"Demo ESOP workbook","worksheet":"ESOP","lastModifiedDateTime":null}},"fetchedAt":"{SERVER_NOW}"}}"#
        )
    );
    assert!(rig.graph.requests().is_empty());
}

#[tokio::test]
async fn demo_market_update_applies_the_live_quotes_to_the_demo_numbers() {
    let rig = Rig::with_reader().await;
    rig.demo_on();
    let (status, body) = rig
        .post(
            "/esop/market/update",
            r#"{"stockSymbol":"MSFT","fxSymbol":"USDILS=X","asOf":"2026-05-22"}"#,
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        wire(&body["applied"]),
        r#"{"usdNisRate":3.6,"currentPriceUsd":440}"#
    );
    assert_eq!(body["stock"]["symbol"], "MSFT");
    assert_eq!(body["fx"]["symbol"], "USDILS=X");
    assert_eq!(body["stock"]["fetchedAt"], QUOTE_STAMP);
    assert_eq!(body["fetchedAt"], SERVER_NOW);
    let assumptions = &body["esop"]["assumptions"];
    assert_eq!(assumptions["usdNisRateUpdatedAt"], QUOTE_STAMP);
    assert_eq!(assumptions["currentPriceUsdUpdatedAt"], QUOTE_STAMP);
    // Demo mode still asks Yahoo, but never the workbook.
    assert_eq!(paths(&rig.yahoo), ["/MSFT", "/USDILS%3DX"]);
    assert!(rig.graph.requests().is_empty());
}

#[tokio::test]
async fn demo_value_and_settings_updates_apply_what_was_typed() {
    let rig = Rig::with_reader().await;
    rig.demo_on();

    let (status, body) = rig
        .post("/esop/market-values/update", VALUES_BODY, None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        wire(&body["applied"]),
        r#"{"usdNisRate":3.7,"currentPriceUsd":455}"#
    );
    assert_eq!(num(&body, "/esop/assumptions/usdNisRate"), 3.7);
    assert_eq!(num(&body, "/esop/assumptions/currentPriceUsd"), 455.0);

    let (status, body) = rig.post("/esop/settings/update", SETTINGS_BODY, None).await;
    assert_eq!(status, 200);
    assert_eq!(
        wire(&body["applied"]),
        r#"{"lockDownDays":365,"incomeTaxRate":0.42}"#
    );
    assert_eq!(num(&body, "/esop/assumptions/lockDownDays"), 365.0);
    assert_eq!(num(&body, "/esop/assumptions/incomeTaxRate"), 0.42);

    assert!(rig.graph.requests().is_empty());
    assert!(rig.yahoo.requests().is_empty());
}

// ---- validation ------------------------------------------------------------------------------

#[tokio::test]
async fn validation_runs_before_the_demo_and_reader_checks() {
    let rig = Rig::without_reader().await;
    rig.demo_on();
    let (status, body) = rig.post("/esop/market-values/update", "{}", None).await;
    assert_eq!(status, 400);
    assert_eq!(wire(&body), VALUES_EMPTY_ISSUES);
    let (status, body) = rig.post("/esop/settings/update", "{}", None).await;
    assert_eq!(status, 400);
    assert_eq!(wire(&body), SETTINGS_EMPTY_ISSUES);
    let (status, body) = rig.get("/esop", "usdNisRate=-1", None).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "VALIDATION");
    assert_eq!(body["issues"][0]["path"], json!(["usdNisRate"]));
}

#[tokio::test]
async fn validation_runs_before_the_token_and_writes_checks() {
    let rig = Rig::read_only().await;
    let (status, body) = rig.post("/esop/market-values/update", "{}", None).await;
    assert_eq!(status, 400);
    assert_eq!(wire(&body), VALUES_EMPTY_ISSUES);
    let (status, body) = rig.post("/esop/settings/update", "{}", Some(TOKEN)).await;
    assert_eq!(status, 400);
    assert_eq!(wire(&body), SETTINGS_EMPTY_ISSUES);
    assert!(rig.graph.requests().is_empty());
    assert!(rig.yahoo.requests().is_empty());
}

#[tokio::test]
async fn query_overrides_go_through_the_qs_parser() {
    let rig = Rig::with_reader().await;

    // One element array: `Number(["5"])` is 5.
    let (status, body) = rig.get("/esop", "usdNisRate[]=5", Some(TOKEN)).await;
    assert_eq!(status, 200);
    assert_eq!(num(&body, "/assumptions/usdNisRate"), 5.0);

    // Two elements join to "5,6", which is NaN.
    let (status, body) = rig
        .get("/esop", "usdNisRate[]=5&usdNisRate[]=6", Some(TOKEN))
        .await;
    assert_eq!(status, 400);
    assert_eq!(body["issues"][0]["received"], "nan");

    // `asOf` has to be a plain YYYY-MM-DD string.
    let (status, body) = rig.get("/esop", "asOf=yesterday", Some(TOKEN)).await;
    assert_eq!(status, 400);
    assert_eq!(body["issues"][0]["path"], json!(["asOf"]));
}

// ---- configuration and token checks ----------------------------------------------------------

#[tokio::test]
async fn without_a_reader_the_esop_routes_are_not_configured() {
    let rig = Rig::without_reader().await;
    for path in ["/esop", "/esop/status"] {
        let (status, body) = rig.get(path, "", Some(TOKEN)).await;
        assert_eq!((status, body), (501, not_configured()), "{path}");
    }
    for (path, body) in WRITES {
        let (status, response) = rig.post(path, body, Some(TOKEN)).await;
        assert_eq!((status, response), (501, not_configured()), "{path}");
    }
    // The golden for an empty market update body is the same 501.
    let (status, response) = rig.post("/esop/market/update", "{}", None).await;
    assert_eq!((status, response), (501, not_configured()));
    assert!(rig.graph.requests().is_empty());
    assert!(rig.yahoo.requests().is_empty());
}

#[tokio::test]
async fn graph_routes_need_the_token_before_any_traffic() {
    let rig = Rig::with_reader().await;
    for path in ["/esop", "/esop/status"] {
        let (status, body) = rig.get(path, "", None).await;
        assert_eq!((status, body), (401, token_required()), "{path}");
    }
    for (path, body) in WRITES {
        let (status, response) = rig.post(path, body, None).await;
        assert_eq!((status, response), (401, token_required()), "{path}");
    }
    // Blank is as good as missing: the header is trimmed like `String.prototype.trim`.
    let (status, body) = rig.get("/esop", "", Some(" \t ")).await;
    assert_eq!((status, body), (401, token_required()));
    assert!(rig.graph.requests().is_empty());
    assert!(rig.yahoo.requests().is_empty());
}

#[tokio::test]
async fn the_graph_token_is_trimmed_and_forwarded() {
    let rig = Rig::with_reader().await;
    let padded = format!("  {TOKEN} ");
    let (status, _) = rig.get("/esop", "", Some(padded.as_str())).await;
    assert_eq!(status, 200);
    let requests = rig.graph.requests();
    assert!(!requests.is_empty());
    for request in requests {
        assert_eq!(
            request.header("authorization"),
            Some(format!("Bearer {TOKEN}"))
        );
    }
}

#[tokio::test]
async fn writes_disabled_is_refused_before_any_graph_or_yahoo_traffic() {
    let rig = Rig::read_only().await;
    for (path, body) in WRITES {
        let (status, response) = rig.post(path, body, Some(TOKEN)).await;
        assert_eq!(status, 403, "{path}");
        assert_eq!(
            response,
            json!({
                "error": "GRAPH_WRITES_DISABLED",
                "message": "Microsoft Graph writes are disabled on this server (EXPENSES_GRAPH_WRITES=false)."
            }),
            "{path}"
        );
    }
    assert!(rig.graph.requests().is_empty());
    assert!(rig.yahoo.requests().is_empty());

    // Reads keep working, and only read.
    let (status, _) = rig.get("/esop", "", Some(TOKEN)).await;
    assert_eq!(status, 200);
    assert!(fixtures::writes(&rig.graph).is_empty());
}

#[tokio::test]
async fn demo_mode_ignores_the_write_switch() {
    // Demo writes touch nothing outside the process, so the switch has nothing to refuse.
    let rig = Rig::read_only().await;
    rig.demo_on();
    for (path, body) in WRITES {
        let (status, _) = rig.post(path, body, None).await;
        assert_eq!(status, 200, "{path}");
    }
    assert!(rig.graph.requests().is_empty());
}

// ---- graph mode ------------------------------------------------------------------------------

#[tokio::test]
async fn graph_status_names_the_resolved_workbook() {
    let rig = Rig::with_reader().await;
    let (status, body) = rig.get("/esop/status", "", Some(TOKEN)).await;
    assert_eq!(status, 200);
    assert_eq!(
        body,
        json!({
            "source": "graph",
            "workbook": {
                "driveId": "fixture-drive",
                "itemId": "fixture-item",
                "name": "synthetic.xlsx",
                "lastModifiedDateTime": fixtures::STAMP,
                "webUrl": "https://example.invalid/synthetic"
            },
            "fetchedAt": SERVER_NOW
        })
    );
    let requests = rig.graph.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].path().starts_with("/shares/"));
    assert_eq!(
        requests[0].header("authorization"),
        Some(format!("Bearer {TOKEN}"))
    );
}

#[tokio::test]
async fn graph_esop_is_calculated_from_the_workbook() {
    let rig = Rig::with_reader().await;
    let (status, body) = rig.get("/esop", "", Some(TOKEN)).await;
    assert_eq!(status, 200);
    assert_eq!(
        keys(&body),
        [
            "assumptions",
            "grants",
            "computed",
            "totals",
            "pastLockdownTotals",
            "unblockForecasts",
            "pastUnlocks",
            "warnings"
        ]
    );
    assert_eq!(num(&body, "/assumptions/usdNisRate"), 3.5);
    assert_eq!(num(&body, "/assumptions/currentPriceUsd"), 25.0);
    assert_eq!(num(&body, "/assumptions/lockDownDays"), 730.0);
    assert_eq!(num(&body, "/assumptions/incomeTaxRate"), 0.4);
    assert_eq!(body["assumptions"]["usdNisRateUpdatedAt"], fixtures::STAMP);
    assert_eq!(body["assumptions"]["asOf"], &READER_NOW[..10]);
    assert_eq!(body["warnings"], json!([]));
    assert_eq!(body["grants"].as_array().map(Vec::len), Some(1));

    let requests = rig.graph.requests();
    assert_eq!(requests.len(), 2, "the share lookup and the used range");
    assert!(requests.iter().all(|request| request.method == "GET"));
}

#[tokio::test]
async fn query_overrides_replace_the_workbook_assumptions() {
    let rig = Rig::with_reader().await;
    let (status, body) = rig
        .get(
            "/esop",
            "usdNisRate=4&lockDownDays=100&asOf=2026-06-01",
            Some(TOKEN),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(num(&body, "/assumptions/usdNisRate"), 4.0);
    assert_eq!(num(&body, "/assumptions/lockDownDays"), 100.0);
    assert_eq!(body["assumptions"]["asOf"], "2026-06-01");
    // Everything not overridden still comes from the sheet.
    assert_eq!(num(&body, "/assumptions/currentPriceUsd"), 25.0);
    assert_eq!(num(&body, "/assumptions/incomeTaxRate"), 0.4);
}

#[tokio::test]
async fn market_values_update_writes_the_typed_numbers() {
    let rig = Rig::with_reader().await;
    let (status, body) = rig
        .post("/esop/market-values/update", VALUES_BODY, Some(TOKEN))
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        wire(&body["applied"]),
        r#"{"usdNisRate":3.7,"currentPriceUsd":455}"#
    );
    assert_eq!(keys(&body), ["esop", "applied"]);
    assert_eq!(rig.yahoo.requests().len(), 0);

    let patches = fixtures::range_patches(&rig.graph);
    assert_eq!(patches.len(), 2);
    assert_eq!(
        patches[0].path_and_query,
        format!("{ESOP_SHEET}/range(address='D4:D5')")
    );
    assert_eq!(patches[0].json(), json!({ "values": [[3.7], [455]] }));
    assert_eq!(
        patches[1].path_and_query,
        format!("{ESOP_SHEET}/range(address='E4:E5')")
    );
    assert_eq!(
        patches[1].json(),
        json!({
            "values": [[READER_NOW], [READER_NOW]],
            "numberFormat": [["@"], ["@"]]
        })
    );
    for request in rig.graph.requests() {
        assert_eq!(
            request.header("authorization"),
            Some(format!("Bearer {TOKEN}"))
        );
    }
}

#[tokio::test]
async fn settings_update_writes_the_lock_down_and_tax_cells() {
    let rig = Rig::with_reader().await;
    let (status, body) = rig
        .post("/esop/settings/update", SETTINGS_BODY, Some(TOKEN))
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        wire(&body["applied"]),
        r#"{"lockDownDays":365,"incomeTaxRate":0.42}"#
    );
    assert_eq!(keys(&body), ["esop", "applied"]);

    let patches = fixtures::range_patches(&rig.graph);
    assert_eq!(patches.len(), 2);
    assert_eq!(
        patches[0].path_and_query,
        format!("{ESOP_SHEET}/range(address='D6')")
    );
    assert_eq!(patches[0].json(), json!({ "values": [[365]] }));
    assert_eq!(
        patches[1].path_and_query,
        format!("{ESOP_SHEET}/range(address='D7')")
    );
    assert_eq!(patches[1].json(), json!({ "values": [[0.42]] }));
}

#[tokio::test]
async fn market_update_writes_the_live_quotes_with_their_own_stamps() {
    let rig = Rig::with_reader().await;
    // Both the explicit symbols and the defaults ask for MSFT and USDILS=X.
    for body in [MARKET_BODY, "{}"] {
        rig.graph.clear();
        let (status, response) = rig.post("/esop/market/update", body, Some(TOKEN)).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(response["stock"]["symbol"], "MSFT");
        assert_eq!(num(&response, "/stock/price"), 440.0);
        assert_eq!(response["fx"]["symbol"], "USDILS=X");
        assert_eq!(num(&response, "/fx/price"), 3.6);
        assert_eq!(response["fetchedAt"], SERVER_NOW);

        let patches = fixtures::range_patches(&rig.graph);
        assert_eq!(patches.len(), 2, "{body}");
        assert_eq!(patches[0].json(), json!({ "values": [[3.6], [440]] }));
        assert_eq!(
            patches[1].json(),
            json!({
                "values": [[QUOTE_STAMP], [QUOTE_STAMP]],
                "numberFormat": [["@"], ["@"]]
            })
        );
    }
    assert_eq!(
        paths(&rig.yahoo),
        ["/MSFT", "/MSFT", "/USDILS%3DX", "/USDILS%3DX"]
    );
}

#[tokio::test]
async fn graph_errors_use_the_error_handler_mapping() {
    let graph = MockServer::start(|_| {
        MockResponse::json(
            500,
            json!({ "error": { "code": "SyntheticGraphError", "message": "synthetic graph failure" } }),
        )
    })
    .await;
    let rig = Rig::over(graph, Rig::quotes().await, Some(true)).await;
    let (status, _) = rig.get("/esop", "", Some(TOKEN)).await;
    assert_eq!(status, 502);
    let (status, _) = rig.get("/esop/status", "", Some(TOKEN)).await;
    assert_eq!(status, 502);
}

// ---- market quotes ---------------------------------------------------------------------------

#[tokio::test]
async fn market_quotes_need_no_workbook_and_no_token() {
    let rig = Rig::without_reader().await;
    let (status, body) = rig.get("/esop/market", "", None).await;
    assert_eq!(status, 200);
    assert_eq!(
        keys(&body),
        ["stock", "fx", "currentPriceUsd", "usdNisRate", "fetchedAt"]
    );
    assert_eq!(num(&body, "/currentPriceUsd"), 440.0);
    assert_eq!(num(&body, "/usdNisRate"), 3.6);
    assert_eq!(
        wire(&body["stock"]),
        format!(r#"{{"symbol":"MSFT","price":440,"currency":"USD","fetchedAt":"{QUOTE_STAMP}"}}"#)
    );
    assert_eq!(
        wire(&body["fx"]),
        format!(
            r#"{{"symbol":"USDILS=X","price":3.6,"currency":"ILS","fetchedAt":"{QUOTE_STAMP}"}}"#
        )
    );
    assert_eq!(body["fetchedAt"], SERVER_NOW);
    assert_eq!(paths(&rig.yahoo), ["/MSFT", "/USDILS%3DX"]);
}

#[tokio::test]
async fn market_symbols_come_from_the_query_and_are_trimmed() {
    let rig = Rig::without_reader().await;
    let (status, body) = rig
        .get(
            "/esop/market",
            "stockSymbol=%20AAPL%20&fxSymbol=EURUSD%3DX",
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["stock"]["symbol"], "AAPL");
    assert_eq!(body["fx"]["symbol"], "EURUSD=X");
    assert_eq!(paths(&rig.yahoo), ["/AAPL", "/EURUSD%3DX"]);

    // An empty symbol is a validation error, with no request to Yahoo.
    rig.yahoo.clear();
    let (status, body) = rig.get("/esop/market", "stockSymbol=", None).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "VALIDATION");
    assert_eq!(body["issues"][0]["path"], json!(["stockSymbol"]));
    assert!(rig.yahoo.requests().is_empty());
}

#[tokio::test]
async fn a_failing_quote_is_a_500() {
    let yahoo = MockServer::start(|_| MockResponse::status(500)).await;
    let rig = Rig::over(Rig::workbook().await, yahoo, None).await;
    let (status, body) = rig.get("/esop/market", "", None).await;
    assert_eq!(status, 500);
    assert_eq!(body["error"], "INTERNAL_ERROR");
    let message = body["message"].as_str().expect("a message");
    assert!(
        message.starts_with("Yahoo Finance quote failed for ")
            && message.ends_with(": 500 Internal Server Error"),
        "{message}"
    );
}

#[tokio::test]
async fn a_failing_quote_stops_a_write_before_it_reaches_the_workbook() {
    let yahoo = MockServer::start(|_| MockResponse::status(500)).await;
    let rig = Rig::over(Rig::workbook().await, yahoo, Some(true)).await;
    let (status, _) = rig.post("/esop/market/update", "{}", Some(TOKEN)).await;
    assert_eq!(status, 500);
    assert!(fixtures::writes(&rig.graph).is_empty());
}
