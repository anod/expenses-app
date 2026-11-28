//! The Graph collaborators `server.ts` builds once when the API runs in graph mode: the shared
//! client, the snapshot reader, the Excel backup writer and (when `ESOP_WORKBOOK_URL` is set) the
//! ESOP reader. The workbook URL is looked up on every resolve, so changing it in Settings takes
//! effect immediately.

use std::sync::Arc;
use std::time::Duration;

use crate::clock::Clock;
use crate::config::{Config, GraphConfig};
use crate::demo::controller::{lock, SharedRepo};
use crate::esop::reader::EsopReader;
use crate::graph::{
    ExcelWriter, GraphClient, GraphClientOptions, GraphReader, SharingUrl, WorkbookResolver,
};
use crate::zod::js_trim;

pub struct GraphServices {
    pub client: Arc<GraphClient>,
    pub reader: GraphReader,
    pub writer: ExcelWriter,
    /// Present only when `ESOP_WORKBOOK_URL` is set.
    pub esop: Option<EsopReader>,
}

impl GraphServices {
    /// `repo` must be the real repository: the workbook URL belongs to the user's settings, and
    /// the Graph routes are unreachable while demo mode is on.
    pub fn build(
        config: &Config,
        graph: &GraphConfig,
        repo: SharedRepo,
        clock: Clock,
    ) -> Result<Self, String> {
        let mut options = GraphClientOptions::new(
            graph.graph_base_url.clone(),
            Duration::from_millis(graph.graph_timeout_ms as u64),
        );
        options.writes_enabled = config.graph_writes_enabled;
        let client = Arc::new(GraphClient::new(options)?);

        let fallback = graph.onedrive_workbook_url.clone();
        let resolver = Arc::new(WorkbookResolver::new(
            client.clone(),
            SharingUrl::dynamic(move || {
                let settings = lock(&repo).get_settings()?;
                Ok(match settings.workbook_url {
                    Some(url) if !js_trim(&url).is_empty() => Some(js_trim(&url).to_string()),
                    _ => fallback.clone(),
                })
            }),
        ));

        let reader = GraphReader::new(
            client.clone(),
            resolver.clone(),
            graph.worksheet_name.clone(),
            clock.clone(),
        );
        // The ESOP workbook has its own fixed URL and resolver; it shares the Graph client.
        let esop = graph.esop_workbook_url.as_ref().map(|url| {
            EsopReader::new(
                client.clone(),
                Arc::new(WorkbookResolver::new(
                    client.clone(),
                    SharingUrl::Fixed(Some(url.clone())),
                )),
                graph.esop_worksheet_name.clone(),
                clock.clone(),
            )
        });
        let writer = ExcelWriter::new(client.clone(), resolver, clock);
        Ok(Self {
            client,
            reader,
            writer,
            esop,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::fixed_clock;
    use crate::config::load_config;
    use crate::db::{open_memory, StateRepo};
    use crate::esop::EsopOverrides;
    use crate::model::Settings;
    use crate::testkit::{MockResponse, MockServer, Recorded};
    use chrono::{TimeZone, Utc};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Mutex;

    const STORED_URL: &str = "https://onedrive.example/stored";
    const FALLBACK_URL: &str = "https://onedrive.example/from-env";

    fn clock() -> Clock {
        fixed_clock(Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap())
    }

    fn graph_env(graph_base: &str, writes: &str) -> HashMap<String, String> {
        let mut env: HashMap<String, String> = HashMap::new();
        for (key, value) in [
            ("EXPENSES_SOURCE", "graph"),
            (
                "MICROSOFT_CLIENT_ID",
                "11111111-1111-4111-8111-111111111111",
            ),
            ("GRAPH_BASE_URL", graph_base),
            ("GRAPH_TIMEOUT_MS", "2000"),
            ("EXPENSES_GRAPH_WRITES", writes),
            ("ONEDRIVE_WORKBOOK_URL", FALLBACK_URL),
            ("WORKSHEET_NAME", "Sheet1"),
        ] {
            env.insert(key.to_string(), value.to_string());
        }
        env
    }

    fn graph_config(graph_base: &str, writes: &str) -> Config {
        load_config(&graph_env(graph_base, writes)).unwrap()
    }

    fn repo() -> SharedRepo {
        let clock = clock();
        Arc::new(Mutex::new(StateRepo::new(
            open_memory(&clock).unwrap(),
            clock,
        )))
    }

    fn script(request: &Recorded) -> MockResponse {
        let path = request.path();
        if path.contains("/shares/") {
            return MockResponse::json(
                200,
                json!({
                    "id": "item-1",
                    "name": "synthetic.xlsx",
                    "parentReference": {"driveId": "drive-1"},
                    "lastModifiedDateTime": "2026-01-02T03:04:05.000Z",
                    "webUrl": "https://example.invalid/synthetic"
                }),
            );
        }
        MockResponse::status(404)
    }

    fn shares_requests(server: &MockServer) -> Vec<String> {
        server
            .requests()
            .into_iter()
            .filter(|request| request.path().contains("/shares/"))
            .map(|request| request.path().to_string())
            .collect()
    }

    #[tokio::test]
    async fn the_workbook_url_is_read_from_settings_on_every_resolve() {
        let server = MockServer::start(script).await;
        let config = graph_config(&server.origin, "true");
        let graph = config.graph.clone().unwrap();
        let repo = repo();
        let services = GraphServices::build(&config, &graph, repo.clone(), clock()).unwrap();

        // Nothing stored: the environment URL is used.
        services.reader.read_meta("token").await.unwrap();
        // Stored (with padding): the trimmed stored URL replaces it without a restart.
        let mut settings: Settings = lock(&repo).get_settings().unwrap();
        settings.workbook_url = Some(format!("  {STORED_URL}\n"));
        lock(&repo).upsert_settings(&settings).unwrap();
        services.reader.read_meta("token").await.unwrap();
        // Cached while unchanged.
        services.reader.read_meta("token").await.unwrap();

        let expected = |url: &str| {
            format!(
                "/shares/{}/driveItem",
                crate::graph::resolver::encode_sharing_url(url)
            )
        };
        let seen = shares_requests(&server);
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0], expected(FALLBACK_URL));
        assert_eq!(seen[1], expected(STORED_URL));
    }

    #[tokio::test]
    async fn a_blank_stored_url_falls_back_to_the_environment() {
        let server = MockServer::start(script).await;
        let config = graph_config(&server.origin, "true");
        let graph = config.graph.clone().unwrap();
        let repo = repo();
        let mut settings: Settings = lock(&repo).get_settings().unwrap();
        settings.workbook_url = Some("   ".to_string());
        lock(&repo).upsert_settings(&settings).unwrap();
        let services = GraphServices::build(&config, &graph, repo, clock()).unwrap();
        services.reader.read_meta("token").await.unwrap();
        let seen = shares_requests(&server);
        assert_eq!(
            seen,
            vec![format!(
                "/shares/{}/driveItem",
                crate::graph::resolver::encode_sharing_url(FALLBACK_URL)
            )]
        );
    }

    #[tokio::test]
    async fn the_write_switch_reaches_the_client() {
        let server = MockServer::start(script).await;
        for (value, expected) in [("true", true), ("false", false)] {
            let mut env = graph_env(&server.origin, value);
            env.insert("ESOP_WORKBOOK_URL".to_string(), ESOP_URL.to_string());
            let config = load_config(&env).unwrap();
            let graph = config.graph.clone().unwrap();
            let services = GraphServices::build(&config, &graph, repo(), clock()).unwrap();
            assert_eq!(services.client.writes_enabled(), expected);
            assert_eq!(services.writer.writes_enabled(), expected);
            assert_eq!(
                services.esop.as_ref().map(EsopReader::writes_enabled),
                Some(expected)
            );
        }
    }

    const ESOP_URL: &str = "https://onedrive.example/esop";

    fn services_with(server: &MockServer, esop: &[(&str, &str)]) -> GraphServices {
        let mut env = graph_env(&server.origin, "true");
        for (key, value) in esop {
            env.insert(key.to_string(), value.to_string());
        }
        let config = load_config(&env).unwrap();
        let graph = config.graph.clone().unwrap();
        GraphServices::build(&config, &graph, repo(), clock()).unwrap()
    }

    #[tokio::test]
    async fn the_esop_reader_exists_only_with_an_esop_workbook_url() {
        let server = MockServer::start(script).await;
        assert!(services_with(&server, &[]).esop.is_none());
        assert!(services_with(&server, &[("ESOP_WORKBOOK_URL", "")])
            .esop
            .is_none());
        assert!(services_with(&server, &[("ESOP_WORKBOOK_URL", ESOP_URL)])
            .esop
            .is_some());
    }

    #[tokio::test]
    async fn the_esop_reader_has_its_own_workbook_and_worksheet() {
        let server = MockServer::start(script).await;
        let services = services_with(
            &server,
            &[
                ("ESOP_WORKBOOK_URL", ESOP_URL),
                ("ESOP_WORKSHEET_NAME", "Equity"),
            ],
        );
        let esop = services.esop.as_ref().expect("an ESOP reader");
        esop.read_meta("token").await.unwrap();
        // The mock has no worksheet, so the read itself fails; only the request path matters.
        assert!(esop.read("token", &EsopOverrides::default()).await.is_err());

        let paths: Vec<String> = server
            .requests()
            .iter()
            .map(|request| request.path().to_string())
            .collect();
        // The ESOP URL is resolved once (the resolver caches it), never the Settings or
        // ONEDRIVE_WORKBOOK_URL one.
        assert_eq!(
            shares_requests(&server),
            vec![format!(
                "/shares/{}/driveItem",
                crate::graph::resolver::encode_sharing_url(ESOP_URL)
            )]
        );
        assert!(
            paths
                .iter()
                .any(|path| path.ends_with("/worksheets('Equity')/usedRange(valuesOnly=true)")),
            "{paths:?}"
        );
    }
}
