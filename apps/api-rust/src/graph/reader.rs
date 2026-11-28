//! `graph/graphReader.ts`: reads the configured worksheet through Microsoft Graph and parses it
//! into the workbook snapshot served by `GET /api/expenses`.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::clock::{iso_millis, Clock};
use crate::core_bridge;
use crate::error::ApiError;
use crate::graph::client::GraphClient;
use crate::graph::resolver::{DriveItemRef, WorkbookResolver};
use crate::jsuri::encode_uri_component;

const USED_RANGE_SELECT: &str = "address,rowCount,columnCount,values,formulas,numberFormat";

/// Escapes a worksheet name for an OData literal (`worksheets('<name>')`): single quotes are
/// doubled first, then the whole name is percent-encoded.
pub fn encode_worksheet_name(name: &str) -> String {
    encode_uri_component(&name.replace('\'', "''"))
}

/// `/drives/{driveId}/items/{itemId}/workbook/worksheets('{name}')`. The ids are used verbatim;
/// only the worksheet name is encoded.
pub fn worksheet_path(reference: &DriveItemRef, worksheet_name: &str) -> String {
    format!(
        "/drives/{}/items/{}/workbook/worksheets('{}')",
        reference.drive_id,
        reference.item_id,
        encode_worksheet_name(worksheet_name)
    )
}

/// GET that drops the resolver's cached workbook when Graph answers 404, so a moved or renamed
/// workbook is looked up again on the next request.
pub async fn get_invalidating_on_not_found(
    client: &GraphClient,
    resolver: &WorkbookResolver,
    access_token: &str,
    path: &str,
) -> Result<Value, ApiError> {
    match client.get(access_token, path).await {
        Ok(value) => Ok(value),
        Err(err) => {
            resolver.invalidate_on_not_found(&err);
            Err(err)
        }
    }
}

pub struct GraphReader {
    client: Arc<GraphClient>,
    resolver: Arc<WorkbookResolver>,
    worksheet_name: String,
    clock: Clock,
}

impl GraphReader {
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

    pub async fn read_snapshot(&self, access_token: &str) -> Result<Value, ApiError> {
        let reference = self.resolver.resolve(access_token).await?;
        let used_range = self.fetch_used_range(access_token, &reference).await?;
        let dump = build_dump(
            &reference,
            &self.worksheet_name,
            used_range,
            iso_millis((self.clock)()),
        );
        let fetched_at = iso_millis((self.clock)());
        let snapshot =
            core_bridge::parse_used_range(dump, Some(&fetched_at)).map_err(ApiError::Internal)?;
        log_parser_warnings(&snapshot);
        Ok(snapshot)
    }

    pub async fn read_meta(&self, access_token: &str) -> Result<DriveItemRef, ApiError> {
        self.resolver.resolve(access_token).await
    }

    async fn fetch_used_range(
        &self,
        access_token: &str,
        reference: &DriveItemRef,
    ) -> Result<Value, ApiError> {
        let path = format!(
            "{}/usedRange?$select={USED_RANGE_SELECT}",
            worksheet_path(reference, &self.worksheet_name)
        );
        get_invalidating_on_not_found(&self.client, &self.resolver, access_token, &path).await
    }
}

/// The `RawWorkbookDump` the parser expects: `name` is left out when Graph did not report one,
/// exactly as the Node object literal drops an `undefined` value.
fn build_dump(
    reference: &DriveItemRef,
    worksheet_name: &str,
    used_range: Value,
    dumped_at: String,
) -> Value {
    let mut workbook = Map::new();
    if let Some(name) = &reference.name {
        workbook.insert("name".to_string(), json!(name));
    }
    workbook.insert("worksheet".to_string(), json!(worksheet_name));
    workbook.insert(
        "lastModifiedDateTime".to_string(),
        json!(reference.last_modified_date_time),
    );
    json!({
        "workbook": Value::Object(workbook),
        "usedRange": used_range,
        "dumpedAt": dumped_at,
    })
}

pub(crate) fn log_parser_warnings(snapshot: &Value) {
    if let Some(warnings) = snapshot.get("warnings").and_then(Value::as_array) {
        if !warnings.is_empty() {
            tracing::warn!(warnings = ?warnings, "snapshot has parser warnings");
        }
    }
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

    fn item() -> Value {
        json!({
            "id": "fixture-item",
            "name": "synthetic.xlsx",
            "parentReference": {"driveId": "fixture-drive"},
            "lastModifiedDateTime": "2026-01-02T03:04:05.000Z",
            "webUrl": "https://example.invalid/synthetic"
        })
    }

    fn used_range() -> Value {
        let values = json!([
            [
                "source",
                "day",
                "description",
                "10-Jan-26",
                "10-Feb-26",
                "10-Mar-26"
            ],
            ["", "", "счет", 10000, 9987.75, 9975.5],
            ["", 12, "Synthetic bill", -12.25, -12.25, ""],
            ["sample-card", 31, "Synthetic income", "", 25.5, 0]
        ]);
        let formats: Vec<Value> = (0..4)
            .map(|_| json!(["0.00", "0.00", "0.00", "0.00", "0.00", "0.00"]))
            .collect();
        json!({
            "address": "Sheet1!A1:F4",
            "rowCount": 4,
            "columnCount": 6,
            "values": values,
            "formulas": values,
            "numberFormat": formats
        })
    }

    fn script(request: &Recorded) -> MockResponse {
        let path = request.path();
        if path.starts_with("/shares/") {
            MockResponse::json(200, item())
        } else if path.ends_with("/usedRange") {
            MockResponse::json(200, used_range())
        } else {
            MockResponse::json(
                404,
                json!({"error": {"code": "ItemNotFound", "message": "no route"}}),
            )
        }
    }

    fn reader_for(server: &MockServer, worksheet: &str) -> (GraphReader, Arc<WorkbookResolver>) {
        let mut options = GraphClientOptions::new(server.origin.clone(), Duration::from_secs(2));
        options.max_retries = 0;
        let client = Arc::new(GraphClient::new(options).unwrap());
        let resolver = Arc::new(WorkbookResolver::new(
            Arc::clone(&client),
            SharingUrl::Fixed(Some("https://onedrive/x".to_string())),
        ));
        let clock = fixed_clock(Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap());
        (
            GraphReader::new(client, Arc::clone(&resolver), worksheet.to_string(), clock),
            resolver,
        )
    }

    #[test]
    fn worksheet_names_are_quoted_and_percent_encoded() {
        assert_eq!(encode_worksheet_name("Sheet1"), "Sheet1");
        assert_eq!(encode_worksheet_name("Bob's Sheet"), "Bob''s%20Sheet");
        assert_eq!(
            encode_worksheet_name("Лист 1"),
            "%D0%9B%D0%B8%D1%81%D1%82%201"
        );
        assert_eq!(encode_worksheet_name("A'"), "A''");
    }

    #[test]
    fn the_worksheet_path_uses_raw_ids_and_an_encoded_name() {
        let reference = DriveItemRef {
            drive_id: "b!drive".to_string(),
            item_id: "01ITEM".to_string(),
            name: None,
            last_modified_date_time: None,
            web_url: None,
        };
        assert_eq!(
            worksheet_path(&reference, "Bob's Sheet"),
            "/drives/b!drive/items/01ITEM/workbook/worksheets('Bob''s%20Sheet')"
        );
    }

    #[tokio::test]
    async fn reads_and_parses_the_worksheet() {
        let server = MockServer::start(script).await;
        let (reader, _) = reader_for(&server, "Sheet1");
        let snapshot = reader.read_snapshot("graph-token").await.unwrap();

        let workbook = &snapshot["workbook"];
        assert_eq!(workbook["name"], "synthetic.xlsx");
        assert_eq!(workbook["worksheet"], "Sheet1");
        assert_eq!(workbook["rowCount"], 4);
        assert_eq!(workbook["columnCount"], 6);
        assert_eq!(workbook["lastModifiedDateTime"], "2026-01-02T03:04:05.000Z");
        assert_eq!(workbook["fetchedAt"], "2026-05-01T12:00:00.000Z");
        assert_eq!(snapshot["months"].as_array().map(Vec::len), Some(3));
        assert!(snapshot["balanceRow"].is_object());
        assert!(snapshot["warnings"].is_array());

        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].path().starts_with("/shares/u!"));
        assert_eq!(
            requests[1].path_and_query,
            "/drives/fixture-drive/items/fixture-item/workbook/worksheets('Sheet1')\
             /usedRange?$select=address,rowCount,columnCount,values,formulas,numberFormat"
        );
        for request in &requests {
            assert_eq!(
                request.header("authorization").as_deref(),
                Some("Bearer graph-token")
            );
        }
    }

    #[tokio::test]
    async fn a_second_read_reuses_the_resolved_workbook() {
        let server = MockServer::start(script).await;
        let (reader, _) = reader_for(&server, "Sheet1");
        reader.read_snapshot("t").await.unwrap();
        reader.read_snapshot("t").await.unwrap();
        let shares = server
            .requests()
            .iter()
            .filter(|request| request.path().starts_with("/shares/"))
            .count();
        assert_eq!(shares, 1);
        assert_eq!(server.requests().len(), 3);
    }

    #[tokio::test]
    async fn a_missing_worksheet_invalidates_the_resolver_and_surfaces_the_404() {
        let server = MockServer::start(|request| {
            if request.path().starts_with("/shares/") {
                MockResponse::json(200, item())
            } else {
                MockResponse::json(
                    404,
                    json!({"error": {"code": "ItemNotFound", "message": "no sheet"}}),
                )
            }
        })
        .await;
        let (reader, _) = reader_for(&server, "Nope");
        let err = reader.read_snapshot("t").await.unwrap_err();
        match err {
            ApiError::Graph(graph) => {
                assert_eq!(graph.status, 404);
                assert_eq!(graph.code.as_deref(), Some("ItemNotFound"));
            }
            other => panic!("expected a Graph error, got {other:?}"),
        }
        // The cache was dropped, so the next read resolves the workbook again.
        let _ = reader.read_snapshot("t").await;
        let shares = server
            .requests()
            .iter()
            .filter(|request| request.path().starts_with("/shares/"))
            .count();
        assert_eq!(shares, 2);
    }

    #[tokio::test]
    async fn other_graph_errors_keep_the_resolved_workbook() {
        let server = MockServer::start(|request| {
            if request.path().starts_with("/shares/") {
                MockResponse::json(200, item())
            } else {
                MockResponse::json(
                    403,
                    json!({"error": {"code": "AccessDenied", "message": "denied"}}),
                )
            }
        })
        .await;
        let (reader, _) = reader_for(&server, "Sheet1");
        assert!(reader.read_snapshot("t").await.is_err());
        assert!(reader.read_snapshot("t").await.is_err());
        let shares = server
            .requests()
            .iter()
            .filter(|request| request.path().starts_with("/shares/"))
            .count();
        assert_eq!(shares, 1);
    }

    #[tokio::test]
    async fn read_meta_is_the_resolved_workbook() {
        let server = MockServer::start(script).await;
        let (reader, _) = reader_for(&server, "Sheet1");
        let meta = reader.read_meta("t").await.unwrap();
        assert_eq!(meta.drive_id, "fixture-drive");
        assert_eq!(meta.item_id, "fixture-item");
        assert_eq!(meta.name.as_deref(), Some("synthetic.xlsx"));
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_used_range_without_values_is_the_empty_snapshot() {
        let server = MockServer::start(|request| {
            if request.path().starts_with("/shares/") {
                MockResponse::json(200, item())
            } else {
                MockResponse::json(200, json!({"address": "Sheet1!A1"}))
            }
        })
        .await;
        let (reader, _) = reader_for(&server, "Sheet1");
        let snapshot = reader.read_snapshot("t").await.unwrap();
        let meta = snapshot["workbook"].as_object().unwrap();
        assert_eq!(meta["range"], "Sheet1!A1");
        assert!(!meta.contains_key("rowCount"));
        assert!(!meta.contains_key("columnCount"));
        assert_eq!(snapshot["warnings"], json!(["usedRange.values is empty"]));
    }

    #[tokio::test]
    async fn a_null_used_range_is_an_internal_error() {
        let server = MockServer::start(|request| {
            if request.path().starts_with("/shares/") {
                MockResponse::json(200, item())
            } else {
                MockResponse::json(200, Value::Null)
            }
        })
        .await;
        let (reader, _) = reader_for(&server, "Sheet1");
        match reader.read_snapshot("t").await.unwrap_err() {
            ApiError::Internal(message) => {
                assert_eq!(message, "Cannot read properties of null (reading 'values')")
            }
            other => panic!("expected an internal error, got {other:?}"),
        }
    }
}
