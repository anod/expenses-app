//! Reads and updates the ESOP worksheet through Microsoft Graph (port of `graphEsopReader.ts`).

use std::sync::Arc;

use serde_json::{json, Map, Value};
use tokio::task::JoinHandle;

use crate::clock::{iso_millis, Clock};
use crate::core_bridge;
use crate::error::ApiError;
use crate::esop::{with_overrides, EsopOverrides};
use crate::graph::client::{js_string, GraphClient};
use crate::graph::reader::{get_invalidating_on_not_found, worksheet_path};
use crate::graph::resolver::{DriveItemRef, WorkbookResolver};
use crate::promise::promise_all2;
use crate::zod::{is_js_whitespace, js_trim};

const USED_RANGE_SELECT: &str = "address,rowCount,columnCount,values,text,numberFormat";
const MARKET_RATE_FALLBACK_ROW: usize = 12;
const LOCK_DOWN_FALLBACK_ROW: usize = 14;
const INCOME_TAX_FALLBACK_ROW: usize = 15;
const MARKET_RATE_LABEL: &str = "$/nis rate";
const LOCK_DOWN_LABEL: &str = "lock down period";
const INCOME_TAX_LABEL: &str = "income tax";

#[derive(Debug, Clone, PartialEq)]
pub struct MarketValues {
    pub usd_nis_rate: f64,
    pub current_price_usd: f64,
    pub usd_nis_rate_updated_at: Option<String>,
    pub current_price_usd_updated_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkbookSettings {
    pub lock_down_days: f64,
    pub income_tax_rate: f64,
}

#[derive(Clone)]
pub struct EsopReader {
    client: Arc<GraphClient>,
    resolver: Arc<WorkbookResolver>,
    worksheet_name: String,
    clock: Clock,
}

impl EsopReader {
    pub fn new(
        client: Arc<GraphClient>,
        resolver: Arc<WorkbookResolver>,
        worksheet_name: String,
        clock: Clock,
    ) -> Self {
        Self {
            client,
            resolver,
            worksheet_name,
            clock,
        }
    }

    /// Whether the shared Graph client may send non-GET requests.
    pub fn writes_enabled(&self) -> bool {
        self.client.writes_enabled()
    }

    pub async fn read(&self, token: &str, overrides: &EsopOverrides) -> Result<Value, ApiError> {
        let reference = self.resolver.resolve(token).await?;
        let used_range = self.fetch_used_range(token, &reference).await?;
        let parsed = core_bridge::parse_esop_workbook(used_range).map_err(ApiError::Internal)?;
        self.calculate(parsed, overrides)
    }

    pub async fn read_meta(&self, token: &str) -> Result<DriveItemRef, ApiError> {
        self.resolver.resolve(token).await
    }

    pub async fn update_market_values(
        &self,
        token: &str,
        values: &MarketValues,
    ) -> Result<Value, ApiError> {
        let reference = self.resolver.resolve(token).await?;
        let used_range = self.fetch_used_range(token, &reference).await?;
        let rate_row = market_rate_row(values_of(&used_range)?);
        let price_row = rate_row + 1;
        let now = iso_millis((self.clock)());

        let amounts = json!({
            "values": [[values.usd_nis_rate], [values.current_price_usd]]
        });
        let amounts_path = self.range_path(&reference, &format!("D{rate_row}:D{price_row}"));
        self.client.patch(token, &amounts_path, &amounts).await?;

        let stamps = json!({
            "values": [
                [values.usd_nis_rate_updated_at.as_deref().unwrap_or(&now)],
                [values.current_price_usd_updated_at.as_deref().unwrap_or(&now)]
            ],
            "numberFormat": [["@"], ["@"]]
        });
        let stamps_path = self.range_path(&reference, &format!("E{rate_row}:E{price_row}"));
        self.client.patch(token, &stamps_path, &stamps).await?;

        self.read(token, &EsopOverrides::default()).await
    }

    pub async fn update_workbook_settings(
        &self,
        token: &str,
        values: &WorkbookSettings,
    ) -> Result<Value, ApiError> {
        let reference = self.resolver.resolve(token).await?;
        let used_range = self.fetch_used_range(token, &reference).await?;
        let rows = values_of(&used_range)?;
        let lock_down_cell = setting_cell_address(rows, LOCK_DOWN_LABEL, LOCK_DOWN_FALLBACK_ROW);
        let income_tax_cell = setting_cell_address(rows, INCOME_TAX_LABEL, INCOME_TAX_FALLBACK_ROW);

        let lock_down = self.spawn_patch(
            token,
            &reference,
            &lock_down_cell,
            json!({ "values": [[values.lock_down_days]] }),
        );
        let income_tax = self.spawn_patch(
            token,
            &reference,
            &income_tax_cell,
            json!({ "values": [[values.income_tax_rate]] }),
        );
        promise_all2(lock_down, income_tax).await?;

        self.read(token, &EsopOverrides::default()).await
    }

    fn calculate(&self, parsed: Value, overrides: &EsopOverrides) -> Result<Value, ApiError> {
        let Value::Object(mut parsed) = parsed else {
            return Err(ApiError::internal(
                "ESOP parser returned an unexpected result",
            ));
        };
        let base = match parsed.remove("assumptions") {
            Some(Value::Object(map)) => map,
            _ => Map::new(),
        };
        let grants = parsed.remove("grants").unwrap_or_else(|| json!([]));
        let mut warnings = match parsed.remove("warnings") {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        };

        let assumptions =
            with_overrides(base, overrides, (self.clock)()).map_err(ApiError::Internal)?;
        let mut result =
            core_bridge::calculate_esop(grants, assumptions).map_err(ApiError::Internal)?;

        if let Some(Value::Array(items)) = result.get("warnings") {
            warnings.extend(items.iter().cloned());
        }
        if !warnings.is_empty() {
            tracing::warn!(warnings = ?warnings, "esop calculation has warnings");
        }
        if let Value::Object(map) = &mut result {
            map.insert("warnings".to_string(), Value::Array(warnings));
        }
        Ok(result)
    }

    async fn fetch_used_range(
        &self,
        token: &str,
        reference: &DriveItemRef,
    ) -> Result<Value, ApiError> {
        let path = format!(
            "{}/usedRange(valuesOnly=true)?$select={USED_RANGE_SELECT}",
            worksheet_path(reference, &self.worksheet_name)
        );
        get_invalidating_on_not_found(&self.client, &self.resolver, token, &path).await
    }

    fn range_path(&self, reference: &DriveItemRef, address: &str) -> String {
        format!(
            "{}/range(address='{address}')",
            worksheet_path(reference, &self.worksheet_name)
        )
    }

    fn spawn_patch(
        &self,
        token: &str,
        reference: &DriveItemRef,
        address: &str,
        body: Value,
    ) -> JoinHandle<Result<Value, ApiError>> {
        let client = Arc::clone(&self.client);
        let token = token.to_string();
        let path = self.range_path(reference, address);
        tokio::spawn(async move { client.patch(&token, &path, &body).await })
    }
}

/// `usedRange.values` with the TypeErrors Node raises when the Graph answer has another shape.
/// They are raised before anything is written.
fn values_of(used_range: &Value) -> Result<&[Value], ApiError> {
    match used_range {
        Value::Null => Err(ApiError::internal(
            "Cannot read properties of null (reading 'values')",
        )),
        Value::Array(_) => Err(values_not_a_function()),
        Value::Object(map) => match map.get("values") {
            Some(Value::Array(rows)) => Ok(rows),
            Some(Value::Null) => Err(ApiError::internal(
                "Cannot read properties of null (reading 'findIndex')",
            )),
            Some(_) => Err(values_not_a_function()),
            None => Err(values_undefined()),
        },
        _ => Err(values_undefined()),
    }
}

fn values_undefined() -> ApiError {
    ApiError::internal("Cannot read properties of undefined (reading 'findIndex')")
}

fn values_not_a_function() -> ApiError {
    ApiError::internal("values.findIndex is not a function")
}

/// 1-based row of the `$/NIS Rate` label; the price sits on the next row.
fn market_rate_row(rows: &[Value]) -> usize {
    label_row(rows, MARKET_RATE_LABEL).unwrap_or(MARKET_RATE_FALLBACK_ROW)
}

fn setting_cell_address(rows: &[Value], label: &str, fallback_row: usize) -> String {
    format!("D{}", label_row(rows, label).unwrap_or(fallback_row))
}

fn label_row(rows: &[Value], label: &str) -> Option<usize> {
    rows.iter()
        .position(|row| normalize_header(first_cell(row)) == label)
        .map(|index| index + 1)
}

/// `row?.[0]`. A string row yields one character, which can never equal a label.
fn first_cell(row: &Value) -> Option<&Value> {
    match row {
        Value::Array(cells) => cells.first(),
        Value::Object(map) => map.get("0"),
        _ => None,
    }
}

/// `String(value ?? '').trim().toLowerCase().replace(/\s+/g, ' ')`
fn normalize_header(cell: Option<&Value>) -> String {
    let text = match cell {
        None | Some(Value::Null) => String::new(),
        Some(value) => js_string(value),
    };
    let lowered = js_trim(&text).to_lowercase();
    let mut out = String::with_capacity(lowered.len());
    let mut in_whitespace = false;
    for c in lowered.chars() {
        if is_js_whitespace(c) {
            if !in_whitespace {
                out.push(' ');
            }
            in_whitespace = true;
        } else {
            out.push(c);
            in_whitespace = false;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::fixed_clock;
    use crate::graph::client::GraphClientOptions;
    use crate::graph::resolver::SharingUrl;
    use crate::testkit::{MockResponse, MockServer, Recorded};
    use chrono::{TimeZone, Utc};
    use std::time::Duration;

    const STAMP: &str = "2026-01-02T03:04:05.000Z";
    const SHEET_PATH: &str = "/drives/fixture-drive/items/fixture-item/workbook/worksheets('ESOP')";

    fn item() -> Value {
        json!({
            "id": "fixture-item",
            "name": "synthetic.xlsx",
            "parentReference": {"driveId": "fixture-drive"},
            "lastModifiedDateTime": "2026-01-02T03:04:05.000Z",
            "webUrl": "https://example.invalid/synthetic"
        })
    }

    fn esop_range() -> Value {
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

    fn range_with_rate_at(rate_index: usize) -> Value {
        let mut values = vec![
            json!(["Grant Price", "Grant Date", "", "Amount", "Net"]),
            json!([211.02, 44074, "", 11, 8284]),
        ];
        while values.len() < rate_index {
            values.push(json!(["", "", "", "", ""]));
        }
        values.push(json!(["$/NIS Rate", "", "", 2.99, ""]));
        values.push(json!(["#VALUE!", "", "", 420.26, ""]));
        json!({
            "address": format!("ESOP!A1:E{}", values.len()),
            "rowCount": values.len(),
            "columnCount": 5,
            "values": values
        })
    }

    fn range_without_labels() -> Value {
        json!({
            "address": "ESOP!A1:E3",
            "rowCount": 3,
            "columnCount": 5,
            "values": [
                ["Grant Price", "Grant Date", "", "Amount", "Net"],
                [211.02, 44074, "", 11, 8284],
                ["", "", "", "", ""]
            ]
        })
    }

    fn not_found(message: &str) -> MockResponse {
        MockResponse::json(
            404,
            json!({"error": {"code": "ItemNotFound", "message": message}}),
        )
    }

    fn is_used_range(request: &Recorded) -> bool {
        request.method == "GET" && request.path().ends_with("/usedRange(valuesOnly=true)")
    }

    fn is_patch(request: &Recorded) -> bool {
        request.method == "PATCH" && request.path().contains("/range(address=")
    }

    fn workbook_script(range: Value) -> impl Fn(&Recorded) -> MockResponse + Send + Sync + 'static {
        move |request| {
            if request.path().starts_with("/shares/") {
                MockResponse::json(200, item())
            } else if is_used_range(request) {
                MockResponse::json(200, range.clone())
            } else if is_patch(request) {
                MockResponse::json(200, json!({}))
            } else {
                not_found("no route")
            }
        }
    }

    fn reader_with(
        server: &MockServer,
        worksheet: &str,
        writes_enabled: bool,
    ) -> (EsopReader, Arc<WorkbookResolver>) {
        let mut options = GraphClientOptions::new(server.origin.clone(), Duration::from_secs(2));
        options.max_retries = 0;
        options.writes_enabled = writes_enabled;
        let client = Arc::new(GraphClient::new(options).unwrap());
        let resolver = Arc::new(WorkbookResolver::new(
            Arc::clone(&client),
            SharingUrl::Fixed(Some("https://onedrive/esop".to_string())),
        ));
        let clock = fixed_clock(Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap());
        (
            EsopReader::new(client, Arc::clone(&resolver), worksheet.to_string(), clock),
            resolver,
        )
    }

    fn reader_for(server: &MockServer) -> EsopReader {
        reader_with(server, "ESOP", true).0
    }

    fn patches(server: &MockServer) -> Vec<Recorded> {
        server.requests().into_iter().filter(is_patch).collect()
    }

    fn shares(server: &MockServer) -> usize {
        server
            .requests()
            .iter()
            .filter(|request| request.path().starts_with("/shares/"))
            .count()
    }

    fn market_values() -> MarketValues {
        MarketValues {
            usd_nis_rate: 3.9,
            current_price_usd: 512.0,
            usd_nis_rate_updated_at: Some("2026-08-03T06:30:00.000Z".to_string()),
            current_price_usd_updated_at: Some("2026-08-03T06:31:00.000Z".to_string()),
        }
    }

    fn settings() -> WorkbookSettings {
        WorkbookSettings {
            lock_down_days: 365.0,
            income_tax_rate: 0.25,
        }
    }

    fn internal_message(err: ApiError) -> String {
        match err {
            ApiError::Internal(message) => message,
            other => panic!("expected an internal error, got {other:?}"),
        }
    }

    fn keys(value: &Value) -> Vec<&str> {
        value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect()
    }

    #[test]
    fn header_normalization_matches_the_node_expression() {
        let text = |value: Value| normalize_header(Some(&value));
        assert_eq!(text(json!("  $/NIS   Rate ")), "$/nis rate");
        assert_eq!(text(json!("$/NIS\u{00a0}Rate")), "$/nis rate");
        assert_eq!(text(json!("\t$/NIS \n\u{2003}Rate\r\n")), "$/nis rate");
        assert_eq!(text(json!("\u{feff}Income\u{3000}Tax")), "income tax");
        assert_eq!(text(json!("LOCK DOWN PERIOD")), "lock down period");
        assert_eq!(text(json!(42)), "42");
        assert_eq!(text(json!(true)), "true");
        assert_eq!(text(json!(["$/NIS Rate"])), "$/nis rate");
        assert_eq!(text(json!({"a": 1})), "[object object]");
        assert_eq!(text(Value::Null), "");
        assert_eq!(normalize_header(None), "");
    }

    #[test]
    fn the_first_cell_follows_optional_indexing() {
        assert_eq!(first_cell(&json!(["a", "b"])), Some(&json!("a")));
        assert_eq!(first_cell(&json!([])), None);
        assert_eq!(first_cell(&Value::Null), None);
        assert_eq!(first_cell(&json!("$/NIS Rate")), None);
        assert_eq!(first_cell(&json!(7)), None);
        assert_eq!(first_cell(&json!({"0": "x"})), Some(&json!("x")));
        assert_eq!(first_cell(&json!({"1": "x"})), None);
    }

    #[test]
    fn labels_are_found_by_normalized_text_with_fallbacks() {
        let rows = vec![
            Value::Null,
            json!("$/NIS Rate"),
            json!([]),
            json!([["  $/nis RATE "]]),
            json!({"0": "$/NIS Rate"}),
            json!(["$/NIS Rate"]),
        ];
        assert_eq!(market_rate_row(&rows), 4);
        assert_eq!(market_rate_row(&[]), 12);
        assert_eq!(market_rate_row(&[json!(["Rate"])]), 12);
        assert_eq!(setting_cell_address(&[], LOCK_DOWN_LABEL, 14), "D14");
        assert_eq!(setting_cell_address(&[], INCOME_TAX_LABEL, 15), "D15");
        let rows = vec![
            json!([""]),
            json!(["Income Tax"]),
            json!(["Lock  down period"]),
        ];
        assert_eq!(setting_cell_address(&rows, INCOME_TAX_LABEL, 15), "D2");
        assert_eq!(setting_cell_address(&rows, LOCK_DOWN_LABEL, 14), "D3");
    }

    #[test]
    fn malformed_used_ranges_raise_the_node_type_errors() {
        let cases = [
            (
                Value::Null,
                "Cannot read properties of null (reading 'values')",
            ),
            (
                json!(42),
                "Cannot read properties of undefined (reading 'findIndex')",
            ),
            (
                json!("text"),
                "Cannot read properties of undefined (reading 'findIndex')",
            ),
            (
                json!(true),
                "Cannot read properties of undefined (reading 'findIndex')",
            ),
            (
                json!({}),
                "Cannot read properties of undefined (reading 'findIndex')",
            ),
            (
                json!({"values": null}),
                "Cannot read properties of null (reading 'findIndex')",
            ),
            (
                json!({"values": "abc"}),
                "values.findIndex is not a function",
            ),
            (json!({"values": 5}), "values.findIndex is not a function"),
            (json!({"values": {}}), "values.findIndex is not a function"),
            (json!([]), "values.findIndex is not a function"),
        ];
        for (used_range, expected) in cases {
            let err = values_of(&used_range).unwrap_err();
            assert_eq!(internal_message(err), expected, "{used_range}");
        }
        assert_eq!(values_of(&json!({"values": []})).unwrap().len(), 0);
    }

    #[tokio::test]
    async fn reads_parses_and_calculates_the_worksheet() {
        let server = MockServer::start(workbook_script(esop_range())).await;
        let reader = reader_for(&server);
        let result = reader
            .read("graph-token", &EsopOverrides::default())
            .await
            .unwrap();

        assert_eq!(
            keys(&result),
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
        let assumptions = &result["assumptions"];
        assert_eq!(assumptions["usdNisRate"].as_f64(), Some(3.5));
        assert_eq!(assumptions["currentPriceUsd"].as_f64(), Some(25.0));
        assert_eq!(assumptions["lockDownDays"].as_f64(), Some(730.0));
        assert_eq!(assumptions["incomeTaxRate"].as_f64(), Some(0.4));
        assert_eq!(assumptions["usdNisRateUpdatedAt"], STAMP);
        assert_eq!(assumptions["currentPriceUsdUpdatedAt"], STAMP);
        assert_eq!(assumptions["asOf"], "2026-05-01");
        assert_eq!(result["grants"].as_array().map(Vec::len), Some(1));
        assert_eq!(result["computed"].as_array().map(Vec::len), Some(1));
        assert_eq!(result["warnings"], json!([]));

        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].path().starts_with("/shares/u!"));
        assert_eq!(
            requests[1].path_and_query,
            format!(
                "{SHEET_PATH}/usedRange(valuesOnly=true)\
                 ?$select=address,rowCount,columnCount,values,text,numberFormat"
            )
        );
        for request in &requests {
            assert_eq!(
                request.header("authorization").as_deref(),
                Some("Bearer graph-token")
            );
        }
    }

    #[tokio::test]
    async fn overrides_replace_assumptions_in_place_and_set_as_of() {
        let server = MockServer::start(workbook_script(esop_range())).await;
        let reader = reader_for(&server);
        let overrides = EsopOverrides {
            usd_nis_rate: Some(4.0),
            current_price_usd: Some(30.5),
            lock_down_days: Some(100.0),
            income_tax_rate: Some(0.1),
            as_of: Some("2026-02-01".to_string()),
        };
        let result = reader.read("t", &overrides).await.unwrap();
        let assumptions = &result["assumptions"];
        assert_eq!(assumptions["usdNisRate"].as_f64(), Some(4.0));
        assert_eq!(assumptions["currentPriceUsd"].as_f64(), Some(30.5));
        assert_eq!(assumptions["lockDownDays"].as_f64(), Some(100.0));
        assert_eq!(assumptions["incomeTaxRate"].as_f64(), Some(0.1));
        assert_eq!(assumptions["asOf"], "2026-02-01");
        assert_eq!(assumptions["usdNisRateUpdatedAt"], STAMP);
        let order = keys(assumptions);
        assert_eq!(order.first(), Some(&"usdNisRate"));
        assert_eq!(order.last(), Some(&"asOf"));

        let defaults = reader.read("t", &EsopOverrides::default()).await.unwrap();
        assert_eq!(defaults["assumptions"]["usdNisRate"].as_f64(), Some(3.5));
        assert_eq!(keys(&defaults["assumptions"]), order);
    }

    #[tokio::test]
    async fn parser_warnings_come_first_in_the_merged_list() {
        let range = range_with_rate_at(16);
        let parsed = core_bridge::parse_esop_workbook(range.clone()).unwrap();
        let parser_warnings = parsed["warnings"].as_array().unwrap().clone();
        assert!(!parser_warnings.is_empty());

        let server = MockServer::start(workbook_script(range)).await;
        let result = reader_for(&server)
            .read("t", &EsopOverrides::default())
            .await
            .unwrap();
        let warnings = result["warnings"].as_array().unwrap();
        assert_eq!(
            &warnings[..parser_warnings.len()],
            parser_warnings.as_slice()
        );
        assert_eq!(keys(&result).last(), Some(&"warnings"));
    }

    #[tokio::test]
    async fn an_invalid_as_of_fails_the_calculation() {
        let server = MockServer::start(workbook_script(esop_range())).await;
        let overrides = EsopOverrides {
            as_of: Some("2026-13-45".to_string()),
            ..EsopOverrides::default()
        };
        let err = reader_for(&server).read("t", &overrides).await.unwrap_err();
        assert!(
            internal_message(err).contains("Invalid ESOP asOf date"),
            "the calculation error must reach the caller as a 500"
        );
    }

    #[tokio::test]
    async fn read_meta_returns_the_resolved_workbook() {
        let server = MockServer::start(workbook_script(esop_range())).await;
        let reference = reader_for(&server).read_meta("t").await.unwrap();
        assert_eq!(reference.drive_id, "fixture-drive");
        assert_eq!(reference.item_id, "fixture-item");
        assert_eq!(reference.name.as_deref(), Some("synthetic.xlsx"));
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn market_values_follow_the_labelled_rate_row() {
        let server = MockServer::start(workbook_script(range_with_rate_at(16))).await;
        reader_for(&server)
            .update_market_values("t", &market_values())
            .await
            .unwrap();

        let sent = patches(&server);
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent[0].path_and_query,
            format!("{SHEET_PATH}/range(address='D17:D18')")
        );
        assert_eq!(sent[0].json(), json!({"values": [[3.9], [512]]}));
        assert_eq!(
            sent[1].path_and_query,
            format!("{SHEET_PATH}/range(address='E17:E18')")
        );
        assert_eq!(
            sent[1].json(),
            json!({
                "values": [["2026-08-03T06:30:00.000Z"], ["2026-08-03T06:31:00.000Z"]],
                "numberFormat": [["@"], ["@"]]
            })
        );
        assert!(!server
            .requests()
            .iter()
            .any(|request| request.path().contains("D12:D13")));
    }

    #[tokio::test]
    async fn market_values_fall_back_to_d12_when_the_label_is_missing() {
        let server = MockServer::start(workbook_script(range_without_labels())).await;
        reader_for(&server)
            .update_market_values("t", &market_values())
            .await
            .unwrap();
        let sent = patches(&server);
        assert_eq!(
            sent[0].path_and_query,
            format!("{SHEET_PATH}/range(address='D12:D13')")
        );
        assert_eq!(
            sent[1].path_and_query,
            format!("{SHEET_PATH}/range(address='E12:E13')")
        );
    }

    #[tokio::test]
    async fn stamps_default_to_the_current_time_and_the_result_is_read_back() {
        let server = MockServer::start(workbook_script(esop_range())).await;
        let values = MarketValues {
            usd_nis_rate: 3.75,
            current_price_usd: 30.25,
            usd_nis_rate_updated_at: None,
            current_price_usd_updated_at: Some("2026-08-03T06:31:00.000Z".to_string()),
        };
        let result = reader_for(&server)
            .update_market_values("t", &values)
            .await
            .unwrap();

        let sent = patches(&server);
        assert_eq!(
            sent[1].json(),
            json!({
                "values": [["2026-05-01T12:00:00.000Z"], ["2026-08-03T06:31:00.000Z"]],
                "numberFormat": [["@"], ["@"]]
            })
        );
        assert_eq!(result["assumptions"]["asOf"], "2026-05-01");

        let sequence: Vec<(String, bool)> = server
            .requests()
            .iter()
            .map(|request| (request.method.clone(), request.path().contains("/range(")))
            .collect();
        assert_eq!(
            sequence,
            [
                ("GET".to_string(), false),
                ("GET".to_string(), false),
                ("PATCH".to_string(), true),
                ("PATCH".to_string(), true),
                ("GET".to_string(), false)
            ]
        );
        assert_eq!(shares(&server), 1);
    }

    #[tokio::test]
    async fn a_failing_first_write_stops_the_second_one() {
        let range = esop_range();
        let server = MockServer::start(move |request| {
            if is_patch(request) {
                MockResponse::json(
                    403,
                    json!({"error": {"code": "AccessDenied", "message": "read only"}}),
                )
            } else if request.path().starts_with("/shares/") {
                MockResponse::json(200, item())
            } else {
                MockResponse::json(200, range.clone())
            }
        })
        .await;
        let err = reader_for(&server)
            .update_market_values("t", &market_values())
            .await
            .unwrap_err();
        match err {
            ApiError::Graph(graph) => assert_eq!(graph.status, 403),
            other => panic!("expected a Graph error, got {other:?}"),
        }
        assert_eq!(patches(&server).len(), 1);
    }

    #[tokio::test]
    async fn settings_are_written_to_the_labelled_cells() {
        let server = MockServer::start(workbook_script(esop_range())).await;
        let result = reader_for(&server)
            .update_workbook_settings("t", &settings())
            .await
            .unwrap();
        assert_eq!(result["assumptions"]["asOf"], "2026-05-01");

        let mut sent = patches(&server);
        sent.sort_by(|a, b| a.path_and_query.cmp(&b.path_and_query));
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent[0].path_and_query,
            format!("{SHEET_PATH}/range(address='D6')")
        );
        assert_eq!(sent[0].json(), json!({"values": [[365]]}));
        assert_eq!(
            sent[1].path_and_query,
            format!("{SHEET_PATH}/range(address='D7')")
        );
        assert_eq!(sent[1].json(), json!({"values": [[0.25]]}));
        assert_eq!(
            server
                .requests()
                .iter()
                .filter(|request| is_used_range(request))
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn settings_fall_back_to_d14_and_d15() {
        let server = MockServer::start(workbook_script(range_without_labels())).await;
        reader_for(&server)
            .update_workbook_settings("t", &settings())
            .await
            .unwrap();
        let mut addresses: Vec<String> = patches(&server)
            .iter()
            .map(|request| request.path_and_query.clone())
            .collect();
        addresses.sort();
        assert_eq!(
            addresses,
            [
                format!("{SHEET_PATH}/range(address='D14')"),
                format!("{SHEET_PATH}/range(address='D15')")
            ]
        );
    }

    #[tokio::test]
    async fn both_settings_writes_are_issued_even_when_one_fails() {
        let range = esop_range();
        let server = MockServer::start(move |request| {
            if is_patch(request) && request.path().ends_with("(address='D6')") {
                MockResponse::json(
                    403,
                    json!({"error": {"code": "AccessDenied", "message": "denied"}}),
                )
            } else if is_patch(request) {
                MockResponse::json(200, json!({})).with_delay_ms(150)
            } else if request.path().starts_with("/shares/") {
                MockResponse::json(200, item())
            } else {
                MockResponse::json(200, range.clone())
            }
        })
        .await;
        let err = reader_for(&server)
            .update_workbook_settings("t", &settings())
            .await
            .unwrap_err();
        match err {
            ApiError::Graph(graph) => assert_eq!(graph.status, 403),
            other => panic!("expected a Graph error, got {other:?}"),
        }
        for _ in 0..100 {
            if patches(&server).len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(patches(&server).len(), 2);
        assert_eq!(
            server
                .requests()
                .iter()
                .filter(|request| is_used_range(request))
                .count(),
            1,
            "a failed write must not trigger the read-back"
        );
    }

    #[tokio::test]
    async fn a_missing_worksheet_invalidates_the_resolver() {
        let server = MockServer::start(|request| {
            if request.path().starts_with("/shares/") {
                MockResponse::json(200, item())
            } else {
                not_found("no sheet")
            }
        })
        .await;
        let reader = reader_for(&server);
        let overrides = EsopOverrides::default();
        match reader.read("t", &overrides).await.unwrap_err() {
            ApiError::Graph(graph) => assert_eq!(graph.status, 404),
            other => panic!("expected a Graph error, got {other:?}"),
        }
        let _ = reader.read("t", &overrides).await;
        assert_eq!(shares(&server), 2);

        let err = reader
            .update_market_values("t", &market_values())
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::Graph(_)));
        assert_eq!(shares(&server), 3);
        assert!(patches(&server).is_empty());
    }

    #[tokio::test]
    async fn the_caller_token_reaches_every_graph_request() {
        let server = MockServer::start(workbook_script(esop_range())).await;
        let reader = reader_for(&server);
        reader
            .update_market_values("pass-through-token", &market_values())
            .await
            .unwrap();
        reader
            .update_workbook_settings("pass-through-token", &settings())
            .await
            .unwrap();
        let requests = server.requests();
        assert!(requests.len() > 8);
        for request in &requests {
            assert_eq!(
                request.header("authorization").as_deref(),
                Some("Bearer pass-through-token")
            );
        }
    }

    #[tokio::test]
    async fn disabled_writes_are_refused_before_anything_is_sent_to_the_workbook() {
        let server = MockServer::start(workbook_script(esop_range())).await;
        let (reader, _) = reader_with(&server, "ESOP", false);
        for err in [
            reader
                .update_market_values("t", &market_values())
                .await
                .unwrap_err(),
            reader
                .update_workbook_settings("t", &settings())
                .await
                .unwrap_err(),
        ] {
            let (status, body) = err.status_and_body();
            assert_eq!(status, 403);
            assert_eq!(body["error"], "GRAPH_WRITES_DISABLED");
        }
        let requests = server.requests();
        assert!(!requests.is_empty());
        assert!(requests.iter().all(|request| request.method == "GET"));
    }

    #[tokio::test]
    async fn malformed_used_ranges_fail_before_any_write() {
        let cases = [
            ("null", "Cannot read properties of null (reading 'values')"),
            (
                "{}",
                "Cannot read properties of undefined (reading 'findIndex')",
            ),
            (
                "\"text\"",
                "Cannot read properties of undefined (reading 'findIndex')",
            ),
            (
                "{\"values\":null}",
                "Cannot read properties of null (reading 'findIndex')",
            ),
            ("{\"values\":\"abc\"}", "values.findIndex is not a function"),
            ("[]", "values.findIndex is not a function"),
        ];
        for (body, expected) in cases {
            let server = MockServer::start(move |request| {
                if request.path().starts_with("/shares/") {
                    MockResponse::json(200, item())
                } else {
                    MockResponse::text(200, body)
                }
            })
            .await;
            let reader = reader_for(&server);
            let market = reader
                .update_market_values("t", &market_values())
                .await
                .unwrap_err();
            assert_eq!(internal_message(market), expected, "market {body}");
            let workbook = reader
                .update_workbook_settings("t", &settings())
                .await
                .unwrap_err();
            assert_eq!(internal_message(workbook), expected, "settings {body}");
            assert!(patches(&server).is_empty(), "{body}");
        }
    }

    #[tokio::test]
    async fn worksheet_names_are_encoded_in_every_path() {
        let server = MockServer::start(workbook_script(esop_range())).await;
        let (reader, _) = reader_with(&server, "Bob's ESOP", true);
        reader
            .update_market_values("t", &market_values())
            .await
            .unwrap();
        let prefix =
            "/drives/fixture-drive/items/fixture-item/workbook/worksheets('Bob''s%20ESOP')";
        for request in server.requests().iter().skip(1) {
            assert!(
                request.path_and_query.starts_with(prefix),
                "{}",
                request.path_and_query
            );
        }
    }
}
