//! The HTTP server.
//!
//! axum/hyper only provide the sockets and the HTTP/1 framing. Every request is answered by
//! [`dispatch`], which walks the middleware stack of the former Node API's `server.ts` in order:
//! CORS and `OPTIONS`, the JSON body parser, the `/api` mount headers, `/healthz`, `/api/config`,
//! the demo routes, the bearer guard, the forecast router, the Graph-token gate, the remaining
//! routers, the SPA fallback and the `404` page. Mount stripping, route matching, header rules and
//! error rendering come from `http::express`, `http::body`, `http` and `error`.

use std::collections::HashSet;
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::handler::Handler;
use axum::response::Response;
use serde_json::{json, Value};
use tokio::net::TcpListener;

use crate::auth::{self, AuthRejection, BearerGuard, RemoteJwks};
use crate::backup;
use crate::clock::{iso_millis, system_clock, Clock};
use crate::config::Config;
use crate::db::{self, StateRepo};
use crate::demo;
use crate::demo::controller::{default_flag_path, lock, DemoController, SharedRepo};
use crate::dump_reader::DumpReader;
use crate::error::{ApiError, ApiResult};
use crate::esop;
use crate::esop::market::MarketClient;
use crate::forecast;
use crate::graph::GraphServices;
use crate::http::body::{drain, read_json_body};
use crate::http::express::{api_mount, match_pattern, route_in_router, RouterOutcome};
use crate::http::static_files::Spa;
use crate::http::{apply_cors, apply_no_store, is_fresh, not_found_page, Out, Req};
use crate::jsval::JsVal;
use crate::paths;

/// How long a shutdown may take before the process gives up and exits non-zero.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Everything a request needs; built once at startup.
pub struct AppState {
    pub config: Config,
    pub repo_root: PathBuf,
    pub clock: Clock,
    /// The real (SQLite) repository. Handlers go through `demo.repo()`, which swaps in the
    /// in-memory demo repository while demo mode is on.
    pub repo: SharedRepo,
    pub demo: Arc<DemoController>,
    /// Present only when `REQUIRE_AUTH` is on in graph mode (`protectApi`).
    pub guard: Option<BearerGuard>,
    /// The newest `dump-*.json` file; `GET /api/expenses` without a Graph token reads it.
    pub dump_reader: DumpReader,
    /// Present only in graph mode.
    pub graph: Option<GraphServices>,
    /// Yahoo Finance quotes for the ESOP routes (`EXPENSES_MARKET_DATA_BASE_URL` redirects it in
    /// test mode).
    pub market: MarketClient,
    /// Present only when `SERVE_SPA` is on: `express.static` plus the `index.html` fallback.
    pub spa: Option<Spa>,
    pub started: Instant,
}

/// Opens the database, the demo controller and (when auth is required) the bearer guard.
pub fn build_state(
    config: Config,
    repo_root: &Path,
    clock: Clock,
    tz_env: Option<&str>,
) -> Result<AppState, String> {
    let db_path = paths::resolve(repo_root, &config.db_path);
    let connection = db::open_db(&db_path, &clock)?;
    tracing::info!(db_path = %db_path.display(), "sqlite ready");
    let repo: SharedRepo = Arc::new(Mutex::new(StateRepo::new(connection, clock.clone())));

    let flag_path = match &config.demo_mode_file {
        Some(file) => paths::resolve(repo_root, file),
        None => default_flag_path(&db_path),
    };
    let zone = demo::seed::process_time_zone(tz_env);
    let demo = Arc::new(DemoController::new(
        repo.clone(),
        flag_path,
        zone,
        clock.clone(),
    )?);

    let guard = match (&config.graph, config.require_auth) {
        (Some(graph), true) => {
            let tenant = config.microsoft_tenant_id.as_str();
            let jwks_url = config
                .jwks_url_override
                .clone()
                .unwrap_or_else(|| auth::default_jwks_url(tenant));
            let jwks = Arc::new(RemoteJwks::new(&jwks_url, clock.clone())?);
            Some(BearerGuard::new(
                auth::default_issuer(tenant),
                graph.audiences(),
                config.allowed_oids.iter().cloned().collect::<HashSet<_>>(),
                jwks,
                clock.clone(),
            ))
        }
        _ => None,
    };

    let graph = match &config.graph {
        Some(graph_config) => Some(GraphServices::build(
            &config,
            graph_config,
            repo.clone(),
            clock.clone(),
        )?),
        None => None,
    };
    let dump_reader = DumpReader::new(paths::resolve(repo_root, &config.dumps_dir), clock.clone());
    let market = MarketClient::new(config.market_data_base_url.as_deref(), clock.clone())?;
    let spa = if config.serve_spa {
        let spa_dir = paths::resolve(repo_root, &config.spa_dir)
            .to_string_lossy()
            .into_owned();
        tracing::info!(spa_dir = %spa_dir, "serving SPA static files");
        Some(Spa::new(&spa_dir))
    } else {
        None
    };

    Ok(AppState {
        config,
        repo_root: repo_root.to_path_buf(),
        clock,
        repo,
        demo,
        guard,
        dump_reader,
        graph,
        market,
        spa,
        started: Instant::now(),
    })
}

/// `app.listen(PORT)`: dual-stack `::` when the host has IPv6, plain IPv4 otherwise.
pub async fn bind(port: u16) -> std::io::Result<TcpListener> {
    match TcpListener::bind(("::", port)).await {
        Ok(listener) => Ok(listener),
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::AddrInUse | ErrorKind::PermissionDenied
            ) =>
        {
            Err(err)
        }
        Err(_) => TcpListener::bind(("0.0.0.0", port)).await,
    }
}

pub async fn serve<F>(
    listener: TcpListener,
    state: Arc<AppState>,
    shutdown: F,
) -> std::io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    // `handle` applies every HTTP rule itself, so it is served as a bare service. A `Router`
    // would add `Content-Length: 0` to the body-less answers, and hyper keeps that header on a
    // `HEAD` 304 where Node sends none.
    axum::serve(listener, handle.with_state(state).into_make_service())
        .with_graceful_shutdown(shutdown)
        .await
}

/// Registers the SIGTERM/SIGINT handlers now (call it inside the runtime) and resolves once one
/// arrives. Like `server.ts`, a shutdown that has not finished after five seconds exits 1.
pub fn shutdown_signal() -> impl Future<Output = ()> + Send + 'static {
    #[cfg(unix)]
    let mut signals = {
        use tokio::signal::unix::{signal, SignalKind};
        (
            signal(SignalKind::terminate()).expect("install the SIGTERM handler"),
            signal(SignalKind::interrupt()).expect("install the SIGINT handler"),
        )
    };
    async move {
        #[cfg(unix)]
        let name = tokio::select! {
            _ = signals.0.recv() => "SIGTERM",
            _ = signals.1.recv() => "SIGINT",
        };
        #[cfg(not(unix))]
        let name = {
            let _ = tokio::signal::ctrl_c().await;
            "SIGINT"
        };
        tracing::info!(signal = name, "shutting down");
        tokio::spawn(async {
            tokio::time::sleep(SHUTDOWN_GRACE).await;
            std::process::exit(1);
        });
    }
}

/// The server entry point: state, listener, request loop; returns after a graceful shutdown.
pub async fn run(config: Config, repo_root: PathBuf) -> Result<(), String> {
    match &config.graph {
        Some(graph) => tracing::info!(
            source = config.expenses_source.as_str(),
            repo_root = %repo_root.display(),
            port = config.port,
            authority = %graph.microsoft_authority,
            scopes = ?graph.graph_scopes,
            worksheet = %graph.worksheet_name,
            "starting api"
        ),
        None => tracing::info!(
            source = config.expenses_source.as_str(),
            repo_root = %repo_root.display(),
            port = config.port,
            dumps_dir = %config.dumps_dir,
            "starting api"
        ),
    }
    let tz = std::env::var("TZ").ok();
    let state = Arc::new(build_state(
        config,
        &repo_root,
        system_clock(),
        tz.as_deref(),
    )?);
    let port = state.config.listen_port()?;
    let shutdown = shutdown_signal();
    let listener = bind(port)
        .await
        .map_err(|err| format!("listen failed on port {port}: {err}"))?;
    tracing::info!(port, "API listening");
    serve(listener, state, shutdown)
        .await
        .map_err(|err| format!("server error: {err}"))
}

async fn handle(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let started = Instant::now();
    let (parts, body) = request.into_parts();
    let req = Req::from_parts(&parts);
    let head = req.is_head();

    // The handler runs to completion even when the client goes away, and a panic becomes a 500.
    let task = {
        let state = state.clone();
        let req = req.clone();
        tokio::spawn(async move { dispatch(&state, &req, body).await })
    };
    let out = match task.await {
        Ok(out) => out,
        Err(err) => {
            tracing::error!(error = %err, "request handler failed");
            let mut base = Out::default();
            apply_cors(&mut base, &state.config.cors_origin);
            error_out(&ApiError::internal("Internal Server Error")).merge_onto(base.headers)
        }
    };
    tracing::info!(
        method = %req.method,
        path = %req.path,
        status = out.status,
        response_time_ms = started.elapsed().as_millis() as u64,
        "request completed"
    );
    out.into_response(head)
}

async fn dispatch(state: &Arc<AppState>, req: &Req, body: Body) -> Out {
    let mut base = Out::default();
    apply_cors(&mut base, &state.config.cors_origin);

    if req.method == "OPTIONS" {
        drain(body).await;
        return Out::new(204).merge_onto(base.headers);
    }

    let json = match read_json_body(req, body).await {
        Ok(value) => value,
        Err(err) => return error_out(&err).merge_onto(base.headers),
    };

    let mount = api_mount(&req.path);
    if mount.is_some() {
        apply_no_store(&mut base);
    }
    route(state, req, mount.as_deref(), json)
        .await
        .merge_onto(base.headers)
}

/// `needsGraphPassthroughToken` in `server.ts`, evaluated against the mount-stripped path.
fn needs_graph_passthrough_token(path: &str) -> bool {
    path == "/expenses"
        || path.starts_with("/workbook/")
        || path.starts_with("/backup/")
        || path == "/esop"
        || path.starts_with("/esop/status")
}

async fn route(state: &Arc<AppState>, req: &Req, mount: Option<&str>, body: JsVal) -> Out {
    let method = req.method.as_str();
    let get_like = method == "GET" || method == "HEAD";

    if get_like && match_pattern("/healthz", &req.path).is_some() {
        return healthz(state, req);
    }
    if get_like && match_pattern("/api/config", &req.path).is_some() {
        return api_config(state);
    }

    let Some(mount_path) = mount else {
        return unmatched(state, req, false).await;
    };

    match route_in_router(demo::routes::ROUTES, method, mount_path) {
        RouterOutcome::Matched { handler, .. } => {
            let state = state.clone();
            let req = req.clone();
            return json_result(
                run_blocking(move || {
                    demo::routes::handle(
                        handler,
                        &req,
                        &body,
                        &state.demo,
                        &state.config.cors_origin,
                    )
                })
                .await,
            );
        }
        RouterOutcome::LayerError(err) => return error_out(&err),
        RouterOutcome::NoMatch => {}
    }

    let demo_active = state.demo.is_active();
    if let Some(guard) = &state.guard {
        if !demo_active {
            if let Err(rejection) = guard.verify(req.header("authorization").as_deref()).await {
                return rejection_out(&rejection);
            }
        }
    }

    match route_in_router(forecast::routes::ROUTES, method, mount_path) {
        RouterOutcome::Matched { handler, params } => {
            let demo = state.demo.clone();
            if handler == forecast::Route::GetForecast {
                return match run_blocking(move || get_forecast(&demo)).await {
                    Ok(out) => out,
                    Err(err) => error_out(&err),
                };
            }
            if let Some(read) = handler.plain_read() {
                return match run_blocking(move || read_entity(&demo, read)).await {
                    Ok(out) => out,
                    Err(err) => error_out(&err),
                };
            }
            return json_result(
                run_blocking(move || {
                    let repo = demo.repo();
                    let guard = lock(&repo);
                    forecast::routes::handle(handler, &params, &body, &guard)
                })
                .await,
            );
        }
        RouterOutcome::LayerError(err) => return error_out(&err),
        RouterOutcome::NoMatch => {}
    }

    let mut graph_token: Option<String> = None;
    if state.config.is_graph() && !demo_active && needs_graph_passthrough_token(mount_path) {
        match auth::require_graph_token(req.header("x-ms-graph-token").as_deref()) {
            Ok(token) => graph_token = Some(token),
            Err(err) => return error_out(&err),
        }
    }

    match route_in_router(backup::routes::ROUTES, method, mount_path) {
        RouterOutcome::Matched { handler, .. } => {
            let deps = backup::routes::BackupDeps {
                demo: &state.demo,
                writer: state.graph.as_ref().map(|graph| &graph.writer),
                graph_token: graph_token.as_deref(),
            };
            return json_result(backup::routes::handle(handler, &body, &deps).await);
        }
        RouterOutcome::LayerError(err) => return error_out(&err),
        RouterOutcome::NoMatch => {}
    }

    match route_in_router(esop::routes::ROUTES, method, mount_path) {
        RouterOutcome::Matched { handler, .. } => {
            let deps = esop::routes::EsopDeps {
                demo: &state.demo,
                reader: state.graph.as_ref().and_then(|graph| graph.esop.as_ref()),
                market: &state.market,
                clock: &state.clock,
            };
            return json_result(esop::routes::handle(handler, req, &body, &deps).await);
        }
        RouterOutcome::LayerError(err) => return error_out(&err),
        RouterOutcome::NoMatch => {}
    }

    if get_like {
        if match_pattern("/api/expenses", &req.path).is_some() {
            return expenses(state, graph_token.as_deref()).await;
        }
        if match_pattern("/api/workbook/status", &req.path).is_some() {
            return workbook_status(state, graph_token.as_deref()).await;
        }
    }

    unmatched(state, req, true).await
}

/// `GET /api/expenses`: the parsed workbook, live from Graph when the caller passed a Graph token
/// (the gate above only records one for the exact path `/api/expenses`, as in Node), otherwise
/// from the newest dump file.
async fn expenses(state: &Arc<AppState>, graph_token: Option<&str>) -> Out {
    if state.demo.is_active() {
        return Out::json(
            409,
            &json!({
                "error": "DEMO_MODE_ACTIVE",
                "message": "Workbook view is disabled in demo mode.",
            }),
        );
    }
    json_result(read_snapshot(state, graph_token).await)
}

/// `GET /api/workbook/status`.
async fn workbook_status(state: &Arc<AppState>, graph_token: Option<&str>) -> Out {
    if state.demo.is_active() {
        return Out::json(
            409,
            &json!({
                "error": "DEMO_MODE_ACTIVE",
                "message": "Workbook status is unavailable in demo mode.",
            }),
        );
    }
    json_result(workbook_status_body(state, graph_token).await)
}

async fn workbook_status_body(
    state: &Arc<AppState>,
    graph_token: Option<&str>,
) -> ApiResult<Value> {
    if let (Some(graph), Some(token)) = (&state.graph, graph_token) {
        let workbook = graph.reader.read_meta(token).await?;
        return Ok(json!({
            "source": "graph",
            "workbook": workbook,
            "fetchedAt": iso_millis((state.clock)()),
        }));
    }
    let snapshot = read_dump_snapshot(state).await?;
    let workbook = snapshot.get("workbook").cloned().unwrap_or(Value::Null);
    let fetched_at = workbook.get("fetchedAt").cloned().unwrap_or(Value::Null);
    Ok(json!({"source": "dump", "workbook": workbook, "fetchedAt": fetched_at}))
}

async fn read_snapshot(state: &Arc<AppState>, graph_token: Option<&str>) -> ApiResult<Value> {
    match (&state.graph, graph_token) {
        (Some(graph), Some(token)) => graph.reader.read_snapshot(token).await,
        _ => read_dump_snapshot(state).await,
    }
}

async fn read_dump_snapshot(state: &Arc<AppState>) -> ApiResult<Value> {
    let state = state.clone();
    run_blocking(move || state.dump_reader.read_latest_snapshot()).await
}

/// What is left once no route claimed the request: the SPA (`express.static`, then the
/// `index.html` fallback, which also answers requests under `/api/` that match a real file) or
/// the `404` page. `mounted` is true for requests that went through the `/api` mount.
async fn unmatched(state: &Arc<AppState>, req: &Req, mounted: bool) -> Out {
    let get_like = req.method == "GET" || req.method == "HEAD";
    let spa = match &state.spa {
        Some(spa) if get_like => spa.clone(),
        _ => return not_found_page(&req.method, &req.path),
    };
    let req = req.clone();
    match run_blocking(move || Ok(spa.serve(&req, mounted))).await {
        Ok(out) => out,
        Err(err) => error_out(&err),
    }
}

fn healthz(state: &AppState, req: &Req) -> Out {
    let body = json!({
        "status": "ok",
        "uptime": state.started.elapsed().as_secs_f64(),
        "source": state.config.expenses_source.as_str(),
        "demo": state.demo.is_active(),
    });
    let mut out = Out::json(200, &body);
    let etag = out.get("etag").map(str::to_string);
    if is_fresh(req, etag.as_deref(), None) {
        out.status = 304;
        out.remove("content-type");
        out.remove("content-length");
        out.remove("transfer-encoding");
        out.body.clear();
    }
    out
}

fn api_config(state: &AppState) -> Out {
    let value = if state.demo.is_active() {
        json!({"source": "demo", "auth": null, "demo": true})
    } else if let Some(graph) = &state.config.graph {
        let api_scope = graph.api_scope();
        let mut scopes = graph.graph_scopes.clone();
        scopes.push(api_scope.clone());
        json!({
            "source": "graph",
            "auth": {
                "clientId": graph.microsoft_client_id,
                "authority": graph.microsoft_authority,
                "scopes": scopes,
                "apiScopes": [api_scope],
                "graphScopes": graph.graph_scopes,
            },
            "demo": false,
        })
    } else {
        json!({"source": "dump", "auth": null, "demo": false})
    };
    Out::json(200, &value)
}

/// `GET /api/forecast`: the engine result goes straight to JSON text (no `Value` tree). Reading
/// the state is the only part under the repository lock; serializing and hashing the large
/// body happen after it is released.
fn get_forecast(demo: &DemoController) -> ApiResult<Out> {
    let result = {
        let repo = demo.repo();
        let guard = lock(&repo);
        forecast::compute::compute_forecast_result(&guard)?
    };
    Ok(Out::json_bytes(
        200,
        forecast::compute::serialize_forecast(&result)?,
    ))
}

/// The plain `GET` reads (`/account`, `/cards`, `/pots`, `/ledger`, `/recurring`, `/settings`),
/// serialized straight from the rows read under the repository lock.
fn read_entity(demo: &DemoController, read: forecast::Read) -> ApiResult<Out> {
    let repo = demo.repo();
    let body = read.json(&lock(&repo))?;
    Ok(Out::json_bytes(200, body))
}

fn json_result(result: ApiResult<Value>) -> Out {
    match result {
        Ok(value) => Out::json(200, &value),
        Err(err) => error_out(&err),
    }
}

/// `errorHandler.ts`: the status and body contract of every failure.
fn error_out(err: &ApiError) -> Out {
    let (status, body) = err.status_and_body();
    if status >= 500 {
        tracing::error!(status, error = %err, "request failed");
    }
    Out::json(status, &body)
}

fn rejection_out(rejection: &AuthRejection) -> Out {
    let mut out = Out::json(rejection.status(), &rejection.body());
    if let Some(challenge) = rejection.www_authenticate() {
        out.set_bytes("www-authenticate", &challenge);
    }
    out
}

/// Runs blocking work (SQLite, filesystem) off the async executor.
async fn run_blocking<T, F>(work: F) -> ApiResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> ApiResult<T> + Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(err) => Err(ApiError::internal(format!("blocking task failed: {err}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::fixed_clock;
    use crate::config::load_config;
    use crate::fixtures;
    use crate::testkit::{MockResponse, MockServer, Recorded};
    use std::collections::HashMap;
    use tokio::sync::oneshot;

    const CLIENT_ID: &str = "11111111-1111-4111-8111-111111111111";
    const OID: &str = "33333333-3333-4333-8333-333333333333";
    const ORIGIN: &str = "http://localhost:4200";

    struct TestServer {
        base: String,
        client: reqwest::Client,
        dir: tempfile::TempDir,
        shutdown: Option<oneshot::Sender<()>>,
        task: tokio::task::JoinHandle<std::io::Result<()>>,
    }

    impl TestServer {
        async fn start(extra: &[(&str, &str)]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut vars: HashMap<String, String> = HashMap::new();
            let mut set = |key: &str, value: &str| {
                vars.insert(key.to_string(), value.to_string());
            };
            set("NODE_ENV", "test");
            set("EXPENSES_SOURCE", "dump");
            set("DB_PATH", &dir.path().join("expenses.db").to_string_lossy());
            set("DUMPS_DIR", &dir.path().join("dumps").to_string_lossy());
            for (key, value) in extra {
                set(key, value);
            }
            let config = load_config(&vars).expect("config");
            let at = chrono::DateTime::parse_from_rfc3339("2026-11-27T12:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc);
            let state = Arc::new(
                build_state(config, dir.path(), fixed_clock(at), Some("UTC")).expect("state"),
            );
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (shutdown, stop) = oneshot::channel::<()>();
            let task = tokio::spawn(serve(listener, state, async move {
                let _ = stop.await;
            }));
            Self {
                base: format!("http://{addr}"),
                client: reqwest::Client::builder().no_proxy().build().unwrap(),
                dir,
                shutdown: Some(shutdown),
                task,
            }
        }

        fn url(&self, path: &str) -> String {
            format!("{}{}", self.base, path)
        }

        async fn get(&self, path: &str) -> reqwest::Response {
            self.client.get(self.url(path)).send().await.unwrap()
        }
    }

    fn graph_auth() -> Vec<(&'static str, &'static str)> {
        vec![
            ("EXPENSES_SOURCE", "graph"),
            ("MICROSOFT_CLIENT_ID", CLIENT_ID),
            ("REQUIRE_AUTH", "true"),
            ("ALLOWED_OIDS", OID),
        ]
    }

    fn header<'a>(res: &'a reqwest::Response, name: &str) -> Option<&'a str> {
        res.headers().get(name).and_then(|v| v.to_str().ok())
    }

    fn assert_cors(res: &reqwest::Response) {
        assert_eq!(header(res, "access-control-allow-origin"), Some(ORIGIN));
        assert_eq!(
            header(res, "access-control-allow-methods"),
            Some("GET,POST,PATCH,OPTIONS")
        );
        assert_eq!(
            header(res, "access-control-allow-headers"),
            Some("Content-Type,Authorization,X-MS-Graph-Token")
        );
        assert_eq!(header(res, "vary"), Some("Origin"));
    }

    fn assert_no_store(res: &reqwest::Response) {
        assert_eq!(
            header(res, "cache-control"),
            Some("no-store, no-cache, must-revalidate")
        );
        assert_eq!(header(res, "pragma"), Some("no-cache"));
        assert_eq!(header(res, "expires"), Some("0"));
    }

    #[tokio::test]
    async fn healthz_is_public_json_without_cache_headers() {
        let server = TestServer::start(&[]).await;
        let res = server.get("/healthz").await;
        assert_eq!(res.status(), 200);
        assert_cors(&res);
        assert_eq!(
            header(&res, "content-type"),
            Some("application/json; charset=utf-8")
        );
        assert!(res.headers().get("cache-control").is_none());
        assert!(res.headers().get("etag").is_some());
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["status"], "ok");
        assert_eq!(body["source"], "dump");
        assert_eq!(body["demo"], false);
        assert!(body["uptime"].is_number());
    }

    #[tokio::test]
    async fn healthz_head_and_conditional_requests_follow_express() {
        let server = TestServer::start(&[]).await;
        let res = server
            .client
            .head(server.url("/healthz"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert!(res.bytes().await.unwrap().is_empty());

        let res = server
            .client
            .head(server.url("/HEALTHZ/"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert!(header(&res, "content-length").is_some());

        let res = server
            .client
            .get(server.url("/healthz"))
            .header("if-none-match", "*")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 304);
        assert!(res.headers().get("content-type").is_none());
        assert!(res.headers().get("content-length").is_none());
        assert_cors(&res);
        assert!(res.bytes().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn forecast_is_served_through_the_api_mount_headers() {
        let server = TestServer::start(&[]).await;
        let res = server
            .client
            .get(server.url("/api/forecast"))
            .header("if-none-match", "*")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert_cors(&res);
        assert_no_store(&res);
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["startDate"], "2026-11-27");
        assert!(body["days"].is_array());

        let res = server
            .client
            .head(server.url("/api/forecast"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert!(header(&res, "content-length").is_some());
    }

    #[tokio::test]
    async fn the_forecast_body_is_the_mutation_echo_byte_for_byte() {
        let server = TestServer::start(&[]).await;
        let mut echo = String::new();
        for (path, body) in [
            (
                "/api/pots",
                json!({"name": "Rainy", "balance": 1000.5, "asOf": "2026-11-27"}),
            ),
            (
                "/api/ledger",
                json!({
                    "id": "l1", "date": "2026-12-05", "description": "rent",
                    "amount": -2345.67, "channel": "bank", "status": "pending"
                }),
            ),
        ] {
            let res = server
                .client
                .post(server.url(path))
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 200, "{path}");
            echo = res.text().await.unwrap();
        }

        let res = server.get("/api/forecast").await;
        assert_eq!(res.status(), 200);
        assert_eq!(
            header(&res, "content-type"),
            Some("application/json; charset=utf-8")
        );
        let etag = header(&res, "etag").map(str::to_string);
        let text = res.text().await.unwrap();
        assert!(text.len() > 2_000, "{} bytes", text.len());
        assert_eq!(
            etag.as_deref(),
            Some(crate::http::weak_etag(text.as_bytes()).as_str())
        );
        // `{"entity":…,"forecast":<the forecast>}` is built from the value tree of the same state.
        assert!(
            echo.ends_with(&format!(r#","forecast":{text}}}"#)),
            "the GET body is not the echoed forecast"
        );
    }

    #[tokio::test]
    async fn options_answers_204_with_only_the_cors_headers() {
        let server = TestServer::start(&[]).await;
        for path in ["/api/cards", "/healthz", "/anything"] {
            let res = server
                .client
                .request(reqwest::Method::OPTIONS, server.url(path))
                .body("{not json")
                .header("content-type", "application/json")
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 204, "{path}");
            assert_cors(&res);
            assert!(res.headers().get("cache-control").is_none(), "{path}");
            assert!(res.headers().get("content-type").is_none(), "{path}");
            assert!(res.bytes().await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn unknown_routes_get_the_finalhandler_page() {
        let server = TestServer::start(&[]).await;
        let res = server.get("/api/nope").await;
        assert_eq!(res.status(), 404);
        assert_cors(&res);
        assert_no_store(&res);
        assert_eq!(
            header(&res, "content-type"),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            header(&res, "content-security-policy"),
            Some("default-src 'none'")
        );
        assert_eq!(header(&res, "x-content-type-options"), Some("nosniff"));
        assert!(res.text().await.unwrap().contains("Cannot GET /api/nope"));

        let res = server.get("/elsewhere").await;
        assert_eq!(res.status(), 404);
        assert!(res.headers().get("cache-control").is_none());

        let res = server
            .client
            .put(server.url("/api/account"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 404);
        assert!(res
            .text()
            .await
            .unwrap()
            .contains("Cannot PUT /api/account"));
    }

    #[tokio::test]
    async fn malformed_json_is_a_400_with_cors_only() {
        let server = TestServer::start(&[]).await;
        let res = server
            .client
            .post(server.url("/api/cards"))
            .header("content-type", "application/json")
            .body("{bad")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400);
        assert_cors(&res);
        assert!(res.headers().get("cache-control").is_none());
        let body: Value = res.json().await.unwrap();
        assert_eq!(
            body,
            json!({
                "error": "BAD_REQUEST",
                "message": "Expected property name or '}' in JSON at position 1 (line 1 column 2)"
            })
        );
    }

    #[tokio::test]
    async fn undecodable_route_params_end_in_the_error_handler() {
        let server = TestServer::start(&[]).await;
        let res = server.get("/api/cards/%").await;
        assert_eq!(res.status(), 400);
        assert_no_store(&res);
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["error"], "BAD_REQUEST");
        assert_eq!(body["message"], "Failed to decode param '%'");
    }

    #[tokio::test]
    async fn ledger_round_trips_through_the_sqlite_repository() {
        let server = TestServer::start(&[]).await;
        let created = server
            .client
            .post(server.url("/api/ledger"))
            .json(&json!({
                "id": "l1",
                "date": "2026-02-30",
                "description": "raw date",
                "amount": -12.5,
                "channel": "bank",
                "status": "pending"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), 200);
        let listed: Value = server.get("/api/ledger").await.json().await.unwrap();
        let entries = listed.as_array().expect("ledger list");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["date"], "2026-02-30");
        let forecast = server.get("/api/forecast").await;
        assert_eq!(forecast.status(), 200);
    }

    #[tokio::test]
    async fn bearer_guard_protects_every_api_path_but_not_the_public_ones() {
        let server = TestServer::start(&graph_auth()).await;
        for path in [
            "/api/account",
            "/api/forecast",
            "/api/nope",
            "/api/expenses",
        ] {
            let res = server.get(path).await;
            assert_eq!(res.status(), 401, "{path}");
            assert_cors(&res);
            assert_no_store(&res);
            assert!(
                header(&res, "www-authenticate").is_some_and(|v| v.starts_with("Bearer")),
                "{path}"
            );
            let body: Value = res.json().await.unwrap();
            assert_eq!(body["error"], "UNAUTHENTICATED", "{path}");
        }
        for path in ["/healthz", "/api/config", "/api/demo"] {
            assert_eq!(server.get(path).await.status(), 200, "{path}");
        }
        let res = server.get("/api/config").await;
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["source"], "graph");
        assert_eq!(body["auth"]["clientId"], CLIENT_ID);
        assert_eq!(
            body["auth"]["apiScopes"],
            json!([format!("api://{CLIENT_ID}/access")])
        );
        assert_eq!(body["demo"], false);
    }

    #[tokio::test]
    async fn graph_token_gate_runs_after_the_forecast_router() {
        let yahoo = MockServer::start(fixtures::yahoo_script).await;
        let server = TestServer::start(&[
            ("EXPENSES_SOURCE", "graph"),
            ("MICROSOFT_CLIENT_ID", CLIENT_ID),
            ("EXPENSES_MARKET_DATA_BASE_URL", yahoo.origin.as_str()),
        ])
        .await;
        let res = server.get("/api/forecast").await;
        assert_eq!(res.status(), 200);
        let res = server.get("/api/expenses").await;
        assert_eq!(res.status(), 400);
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["error"], "GRAPH_TOKEN_MISSING");
        for path in ["/api/workbook/status", "/api/esop", "/api/esop/status"] {
            let res = server.get(path).await;
            assert_eq!(res.status(), 400, "{path}");
            let body: Value = res.json().await.unwrap();
            assert_eq!(body["error"], "GRAPH_TOKEN_MISSING", "{path}");
        }
        let res = server
            .client
            .post(server.url("/api/backup/excel"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400);
        // `/esop/market` is not one of the pass-through paths: it needs no token at all.
        let res = server.get("/api/esop/market").await;
        assert_eq!(res.status(), 200);
        assert_eq!(json_of(res).await["usdNisRate"], 3.6);
        assert_eq!(yahoo.requests().len(), 2);
    }

    #[tokio::test]
    async fn demo_mode_switches_state_and_bypasses_the_guard() {
        let server = TestServer::start(&graph_auth()).await;
        let denied = server
            .client
            .post(server.url("/api/demo"))
            .header("origin", "https://example.invalid")
            .json(&json!({"enabled": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), 403);

        let enabled = server
            .client
            .post(server.url("/api/demo"))
            .header("origin", ORIGIN)
            .json(&json!({"enabled": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(enabled.status(), 200);
        assert!(server.dir.path().join("demo-mode.json").exists());

        let config: Value = server.get("/api/config").await.json().await.unwrap();
        assert_eq!(
            config,
            json!({"source": "demo", "auth": null, "demo": true})
        );
        let health: Value = server.get("/healthz").await.json().await.unwrap();
        assert_eq!(health["demo"], true);
        assert_eq!(server.get("/api/account").await.status(), 200);
        assert_eq!(server.get("/api/forecast").await.status(), 200);
    }

    #[tokio::test]
    async fn esop_and_backup_without_a_workbook_are_not_configured() {
        let server = TestServer::start(&[]).await;
        for path in ["/api/esop", "/api/esop/status"] {
            let res = server.get(path).await;
            assert_eq!(res.status(), 501, "{path}");
            assert_eq!(
                json_of(res).await,
                json!({
                    "error": "ESOP_NOT_CONFIGURED",
                    "message": "Set ESOP_WORKBOOK_URL and run in graph mode to enable ESOP."
                }),
                "{path}"
            );
        }
        let res = server
            .client
            .post(server.url("/api/backup/excel"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 503);
        assert_eq!(
            json_of(res).await,
            json!({
                "error": "GRAPH_NOT_CONFIGURED",
                "message": "Excel backup is unavailable: no Graph workbook is configured for this server."
            })
        );
    }

    fn synthetic_dump() -> String {
        json!({
            "workbook": {
                "name": "synthetic.xlsx",
                "worksheet": "Sheet1",
                "lastModifiedDateTime": "2026-01-02T03:04:05.000Z"
            },
            "usedRange": {
                "address": "Sheet1!A1:F4",
                "rowCount": 4,
                "columnCount": 6,
                "values": [
                    ["source", "day", "description", "10-Jan-26", "10-Feb-26", "10-Mar-26"],
                    ["", "", "счет", 10000, 9987.75, 9975.5],
                    ["", 12, "Synthetic bill", -12.25, -12.25, ""],
                    ["sample-card", 31, "Synthetic income", "", 25.5, 0]
                ]
            }
        })
        .to_string()
    }

    fn write_dump(server: &TestServer, name: &str, text: &str) {
        let dir = server.dir.path().join("dumps");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), text).unwrap();
    }

    async fn json_of(res: reqwest::Response) -> Value {
        res.json().await.unwrap()
    }

    #[tokio::test]
    async fn expenses_and_workbook_status_read_the_newest_dump_file() {
        let server = TestServer::start(&[]).await;
        write_dump(&server, "dump-2026-01-01.json", "{invalid");
        write_dump(&server, "dump-2026-02-01.json", &synthetic_dump());
        write_dump(&server, "notes.json", "{invalid");

        let res = server.get("/api/expenses").await;
        assert_eq!(res.status(), 200);
        assert_cors(&res);
        assert_no_store(&res);
        let snapshot = json_of(res).await;
        assert_eq!(snapshot["workbook"]["name"], "synthetic.xlsx");
        assert_eq!(snapshot["workbook"]["range"], "Sheet1!A1:F4");
        assert_eq!(
            snapshot["workbook"]["fetchedAt"],
            "2026-11-27T12:00:00.000Z"
        );

        let status = server.get("/api/workbook/status").await;
        assert_eq!(status.status(), 200);
        let body = json_of(status).await;
        assert_eq!(body["source"], "dump");
        assert_eq!(body["workbook"]["name"], "synthetic.xlsx");
        assert_eq!(body["fetchedAt"], "2026-11-27T12:00:00.000Z");
        assert_eq!(
            body.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["source", "workbook", "fetchedAt"]
        );

        let head = server
            .client
            .head(server.url("/api/expenses"))
            .send()
            .await
            .unwrap();
        assert_eq!(head.status(), 200);
        assert!(head.bytes().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn without_a_dump_file_the_workbook_routes_are_a_503() {
        let server = TestServer::start(&[]).await;
        for path in ["/api/expenses", "/api/workbook/status"] {
            let res = server.get(path).await;
            assert_eq!(res.status(), 503, "{path}");
            let body = json_of(res).await;
            assert_eq!(body["error"], "NO_DUMP_FOUND", "{path}");
            let dumps_dir = server.dir.path().join("dumps");
            assert_eq!(
                body["message"],
                format!(
                    "No dump file found in {}. Run `npm run dump` first.",
                    dumps_dir.display()
                ),
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn a_corrupt_dump_is_a_500_with_the_parse_message() {
        let server = TestServer::start(&[]).await;
        write_dump(&server, "dump-1.json", "{invalid");
        for path in ["/api/expenses", "/api/workbook/status"] {
            let res = server.get(path).await;
            assert_eq!(res.status(), 500, "{path}");
            let body = json_of(res).await;
            assert_eq!(
                body,
                json!({
                    "error": "INTERNAL_ERROR",
                    "message": "Expected property name or '}' in JSON at position 1 (line 1 column 2)"
                }),
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn workbook_views_are_disabled_in_demo_mode() {
        let server = TestServer::start(&[]).await;
        write_dump(&server, "dump-1.json", &synthetic_dump());
        let enabled = server
            .client
            .post(server.url("/api/demo"))
            .header("origin", ORIGIN)
            .json(&json!({"enabled": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(enabled.status(), 200);

        let res = server.get("/api/expenses").await;
        assert_eq!(res.status(), 409);
        assert_eq!(
            json_of(res).await,
            json!({
                "error": "DEMO_MODE_ACTIVE",
                "message": "Workbook view is disabled in demo mode."
            })
        );
        let res = server.get("/api/workbook/status").await;
        assert_eq!(res.status(), 409);
        assert_eq!(
            json_of(res).await,
            json!({
                "error": "DEMO_MODE_ACTIVE",
                "message": "Workbook status is unavailable in demo mode."
            })
        );
    }

    fn graph_workbook_script(request: &Recorded) -> MockResponse {
        let path = request.path().to_string();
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
        if path.ends_with("/usedRange") {
            return MockResponse::json(
                200,
                serde_json::from_str::<Value>(&synthetic_dump()).unwrap()["usedRange"].clone(),
            );
        }
        MockResponse::status(404)
    }

    async fn graph_server(mock: &MockServer) -> TestServer {
        TestServer::start(&[
            ("EXPENSES_SOURCE", "graph"),
            ("MICROSOFT_CLIENT_ID", CLIENT_ID),
            ("GRAPH_BASE_URL", mock.origin.as_str()),
            ("GRAPH_TIMEOUT_MS", "2000"),
            ("ONEDRIVE_WORKBOOK_URL", "https://onedrive.example/shared"),
            ("WORKSHEET_NAME", "Sheet1"),
        ])
        .await
    }

    #[tokio::test]
    async fn graph_mode_reads_the_workbook_with_the_callers_token() {
        let mock = MockServer::start(graph_workbook_script).await;
        let server = graph_server(&mock).await;

        let res = server
            .client
            .get(server.url("/api/expenses"))
            .header("x-ms-graph-token", "caller-token")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let snapshot = json_of(res).await;
        assert_eq!(snapshot["workbook"]["name"], "synthetic.xlsx");
        assert_eq!(snapshot["workbook"]["worksheet"], "Sheet1");

        let res = server
            .client
            .get(server.url("/api/workbook/status"))
            .header("x-ms-graph-token", "caller-token")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let body = json_of(res).await;
        assert_eq!(body["source"], "graph");
        assert_eq!(
            body["workbook"],
            json!({
                "driveId": "drive-1",
                "itemId": "item-1",
                "name": "synthetic.xlsx",
                "lastModifiedDateTime": "2026-01-02T03:04:05.000Z",
                "webUrl": "https://example.invalid/synthetic"
            })
        );
        assert_eq!(body["fetchedAt"], "2026-11-27T12:00:00.000Z");

        let requests = mock.requests();
        assert!(!requests.is_empty());
        for request in &requests {
            assert_eq!(request.method, "GET");
            assert_eq!(
                request.header("authorization").as_deref(),
                Some("Bearer caller-token"),
                "{}",
                request.path_and_query
            );
        }
    }

    #[tokio::test]
    async fn graph_failures_are_mapped_like_the_error_handler() {
        let mock = MockServer::start(|_| {
            MockResponse::json(
                403,
                json!({"error": {"code": "accessDenied", "message": "synthetic"}}),
            )
        })
        .await;
        let server = graph_server(&mock).await;
        let res = server
            .client
            .get(server.url("/api/expenses"))
            .header("x-ms-graph-token", "caller-token")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403);
        let body = json_of(res).await;
        assert_eq!(body["error"], "accessDenied");
        assert!(body["message"]
            .as_str()
            .unwrap()
            .starts_with("Microsoft Graph denied access (accessDenied)."));
    }

    #[tokio::test]
    async fn case_and_slash_variants_skip_the_graph_gate_and_read_the_dump() {
        let mock = MockServer::start(graph_workbook_script).await;
        let server = graph_server(&mock).await;
        write_dump(&server, "dump-1.json", &synthetic_dump());
        for path in ["/api/Expenses", "/api/expenses/", "/api/Workbook/status"] {
            let res = server
                .client
                .get(server.url(path))
                .header("x-ms-graph-token", "caller-token")
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 200, "{path}");
            let body = json_of(res).await;
            let name = body["workbook"]["name"].as_str();
            assert_eq!(name, Some("synthetic.xlsx"), "{path}");
        }
        // Without a token the gate does not fire for these spellings either.
        assert_eq!(server.get("/api/Expenses").await.status(), 200);
        assert!(mock.requests().is_empty(), "Graph must not be called");
    }

    /// One mock that plays the main workbook, the ESOP workbook and the backup target at once.
    /// They share a drive item; the request decides what comes back.
    fn graph_esop_script(request: &Recorded) -> MockResponse {
        if fixtures::is_used_range(request) {
            return MockResponse::json(200, fixtures::esop_range());
        }
        if request.method == "GET" && request.path().ends_with("/usedRange") {
            return MockResponse::json(
                200,
                serde_json::from_str::<Value>(&synthetic_dump()).unwrap()["usedRange"].clone(),
            );
        }
        fixtures::backup_workbook_response(request, &["Sheet1", "ESOP"])
    }

    /// A graph-mode server with an ESOP workbook; `writes` is `EXPENSES_GRAPH_WRITES`.
    async fn esop_server(graph: &MockServer, yahoo: &MockServer, writes: &str) -> TestServer {
        TestServer::start(&[
            ("EXPENSES_SOURCE", "graph"),
            ("MICROSOFT_CLIENT_ID", CLIENT_ID),
            ("GRAPH_BASE_URL", graph.origin.as_str()),
            ("GRAPH_TIMEOUT_MS", "2000"),
            ("ONEDRIVE_WORKBOOK_URL", "https://onedrive.example/shared"),
            ("WORKSHEET_NAME", "Sheet1"),
            ("ESOP_WORKBOOK_URL", "https://onedrive.example/esop"),
            ("ESOP_WORKSHEET_NAME", "ESOP"),
            ("EXPENSES_MARKET_DATA_BASE_URL", yahoo.origin.as_str()),
            ("EXPENSES_GRAPH_WRITES", writes),
        ])
        .await
    }

    async fn call(
        server: &TestServer,
        method: reqwest::Method,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut request = server.client.request(method, server.url(path));
        if let Some(token) = token {
            request = request.header("x-ms-graph-token", token);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let res = request.send().await.unwrap();
        let status = res.status().as_u16();
        (status, json_of(res).await)
    }

    fn assert_bearer(graph: &MockServer, token: &str) {
        let requests = graph.requests();
        assert!(!requests.is_empty());
        for request in &requests {
            assert_eq!(
                request.header("authorization").as_deref(),
                Some(format!("Bearer {token}").as_str()),
                "{} {}",
                request.method,
                request.path_and_query
            );
        }
    }

    #[tokio::test]
    async fn graph_esop_routes_check_the_token_where_node_does() {
        use reqwest::Method;
        let graph = MockServer::start(graph_esop_script).await;
        let yahoo = MockServer::start(fixtures::yahoo_script).await;
        let server = esop_server(&graph, &yahoo, "true").await;
        let passthrough = json!({
            "error": "GRAPH_TOKEN_MISSING",
            "message": "X-MS-Graph-Token header is required for Microsoft Graph passthrough routes"
        });
        let required = json!({
            "error": "GRAPH_TOKEN_REQUIRED",
            "message": "Missing X-MS-Graph-Token header."
        });

        // The gate in front of the routers answers for these paths, and a blank token is no token.
        for token in [None, Some("   ")] {
            for path in ["/api/esop", "/api/esop/status"] {
                let answer = call(&server, Method::GET, path, token, None).await;
                assert_eq!(answer, (400, passthrough.clone()), "{path} {token:?}");
            }
        }
        let backup = call(
            &server,
            Method::POST,
            "/api/backup/excel",
            None,
            Some(json!({})),
        )
        .await;
        assert_eq!(backup, (400, passthrough.clone()));

        // Everywhere else the route's own check answers, and it asks for the token as 401.
        let writes = [
            (Method::GET, "/api/esop/", None),
            (Method::POST, "/api/esop/market/update", Some(json!({}))),
            (
                Method::POST,
                "/api/esop/market-values/update",
                Some(json!({"usdNisRate": 3.7, "currentPriceUsd": 455})),
            ),
            (
                Method::POST,
                "/api/esop/settings/update",
                Some(json!({"lockDownDays": 365, "incomeTaxRate": 0.25})),
            ),
        ];
        for (method, path, body) in writes {
            let answer = call(&server, method, path, None, body).await;
            assert_eq!(answer, (401, required.clone()), "{path}");
        }

        // `/api/Backup/excel` skips the gate and reaches the route, which has its own message.
        let (status, body) = call(
            &server,
            Method::POST,
            "/api/Backup/excel",
            None,
            Some(json!({})),
        )
        .await;
        assert_eq!(status, 400);
        assert_eq!(
            body,
            json!({
                "error": "GRAPH_TOKEN_MISSING",
                "message": "X-MS-Graph-Token header is required for Excel backup"
            })
        );

        assert!(graph.requests().is_empty(), "no token, no Graph traffic");
        assert!(yahoo.requests().is_empty());
    }

    #[tokio::test]
    async fn graph_esop_reads_forward_the_callers_token() {
        use reqwest::Method;
        let graph = MockServer::start(graph_esop_script).await;
        let yahoo = MockServer::start(fixtures::yahoo_script).await;
        let server = esop_server(&graph, &yahoo, "true").await;

        let (status, body) = call(
            &server,
            Method::GET,
            "/api/esop/status",
            Some("caller-token"),
            None,
        )
        .await;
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
                "fetchedAt": "2026-11-27T12:00:00.000Z"
            })
        );

        let (status, body) = call(
            &server,
            Method::GET,
            "/api/esop?usdNisRate=4",
            Some("caller-token"),
            None,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(body["assumptions"]["usdNisRate"], 4);
        assert_eq!(body["assumptions"]["currentPriceUsd"], 25);
        assert_eq!(body["assumptions"]["asOf"], "2026-11-27");
        assert_eq!(body["grants"].as_array().map(Vec::len), Some(1));

        assert!(graph
            .requests()
            .iter()
            .all(|request| request.method == "GET"));
        assert_bearer(&graph, "caller-token");
        assert!(yahoo.requests().is_empty());
    }

    #[tokio::test]
    async fn graph_esop_writes_reach_the_workbook_with_the_callers_token() {
        use reqwest::Method;
        let graph = MockServer::start(graph_esop_script).await;
        let yahoo = MockServer::start(fixtures::yahoo_script).await;
        let server = esop_server(&graph, &yahoo, "true").await;
        let stamp = "2026-11-27T12:00:00.000Z";

        let (status, body) = call(
            &server,
            Method::POST,
            "/api/esop/market-values/update",
            Some("caller-token"),
            Some(json!({"usdNisRate": 3.75, "currentPriceUsd": 30.25})),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(
            body["applied"],
            json!({"usdNisRate": 3.75, "currentPriceUsd": 30.25})
        );
        let patches = fixtures::range_patches(&graph);
        assert_eq!(patches.len(), 2);
        assert_eq!(patches[0].json(), json!({"values": [[3.75], [30.25]]}));
        assert_eq!(
            patches[1].json(),
            json!({"values": [[stamp], [stamp]], "numberFormat": [["@"], ["@"]]})
        );
        assert_bearer(&graph, "caller-token");
        graph.clear();

        let (status, body) = call(
            &server,
            Method::POST,
            "/api/esop/settings/update",
            Some("caller-token"),
            Some(json!({"lockDownDays": 365, "incomeTaxRate": 0.25})),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(
            body["applied"],
            json!({"lockDownDays": 365, "incomeTaxRate": 0.25})
        );
        let patches = fixtures::range_patches(&graph);
        assert_eq!(patches.len(), 2);
        assert_eq!(patches[0].json(), json!({"values": [[365]]}));
        assert_eq!(patches[1].json(), json!({"values": [[0.25]]}));
        assert_bearer(&graph, "caller-token");
        graph.clear();

        let (status, body) = call(
            &server,
            Method::POST,
            "/api/esop/market/update",
            Some("caller-token"),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(body["stock"]["symbol"], "MSFT");
        assert_eq!(body["stock"]["price"], 440);
        assert_eq!(body["fx"]["symbol"], "USDILS=X");
        assert_eq!(body["fx"]["price"], 3.6);
        let patches = fixtures::range_patches(&graph);
        assert_eq!(patches.len(), 2);
        assert_eq!(patches[0].json(), json!({"values": [[3.6], [440]]}));
        assert_eq!(
            patches[1].json(),
            json!({"values": [[stamp], [stamp]], "numberFormat": [["@"], ["@"]]})
        );
        assert_bearer(&graph, "caller-token");
        assert_eq!(yahoo.requests().len(), 2);
    }

    #[tokio::test]
    async fn graph_backup_writes_the_snapshot_with_the_callers_token() {
        use reqwest::Method;
        let graph = MockServer::start(graph_esop_script).await;
        let yahoo = MockServer::start(fixtures::yahoo_script).await;
        let server = esop_server(&graph, &yahoo, "true").await;

        let (status, body) = call(
            &server,
            Method::POST,
            "/api/backup/excel",
            Some("caller-token"),
            Some(json!({"targetSheet": "Mine", "rawSheetName": "Raw"})),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(body["workbook"], "synthetic.xlsx");
        assert_eq!(body["targetSheet"], "Mine");
        assert_eq!(body["rawSheet"], "Raw");
        assert_eq!(body["mode"], "overwrite");
        assert_eq!(body["syncedAt"], "2026-11-27T12:00:00.000Z");

        let requests = graph.requests();
        let adds = requests
            .iter()
            .filter(|request| request.method == "POST" && request.path().ends_with("/add"))
            .count();
        assert_eq!(adds, 2, "neither sheet existed");
        assert_eq!(fixtures::range_patches(&graph).len(), 2);
        assert_bearer(&graph, "caller-token");
        assert!(yahoo.requests().is_empty());
    }

    #[tokio::test]
    async fn disabled_graph_writes_refuse_every_write_route_and_leave_reads_alone() {
        use reqwest::Method;
        let graph = MockServer::start(graph_esop_script).await;
        let yahoo = MockServer::start(fixtures::yahoo_script).await;
        let server = esop_server(&graph, &yahoo, "false").await;
        let refused = json!({
            "error": "GRAPH_WRITES_DISABLED",
            "message": "Microsoft Graph writes are disabled on this server (EXPENSES_GRAPH_WRITES=false)."
        });

        let writes = [
            ("/api/backup/excel", json!({})),
            ("/api/esop/market/update", json!({})),
            (
                "/api/esop/market-values/update",
                json!({"usdNisRate": 3.7, "currentPriceUsd": 455}),
            ),
            (
                "/api/esop/settings/update",
                json!({"lockDownDays": 365, "incomeTaxRate": 0.25}),
            ),
        ];
        for (path, body) in writes {
            let answer = call(
                &server,
                Method::POST,
                path,
                Some("caller-token"),
                Some(body),
            )
            .await;
            assert_eq!(answer, (403, refused.clone()), "{path}");
        }
        assert!(graph.requests().is_empty(), "a refusal is not an attempt");
        assert!(yahoo.requests().is_empty(), "nor does it fetch quotes");

        let (status, _) = call(
            &server,
            Method::GET,
            "/api/esop",
            Some("caller-token"),
            None,
        )
        .await;
        assert_eq!(status, 200);
        assert!(graph
            .requests()
            .iter()
            .all(|request| request.method == "GET"));
    }

    #[tokio::test]
    async fn demo_mode_serves_the_esop_and_refuses_the_backup_without_graph() {
        use reqwest::Method;
        let graph = MockServer::start(graph_esop_script).await;
        let yahoo = MockServer::start(fixtures::yahoo_script).await;
        let server = esop_server(&graph, &yahoo, "true").await;
        let enabled = server
            .client
            .post(server.url("/api/demo"))
            .header("origin", ORIGIN)
            .json(&json!({"enabled": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(enabled.status(), 200);

        // Demo mode skips the token gate, so no token is needed.
        let (status, body) = call(&server, Method::GET, "/api/esop", None, None).await;
        assert_eq!(status, 200);
        assert_eq!(body["assumptions"]["currentPriceUsd"], 430);
        let (status, body) = call(&server, Method::GET, "/api/esop/status", None, None).await;
        assert_eq!(status, 200);
        assert_eq!(body["source"], "demo");
        let (status, body) = call(
            &server,
            Method::POST,
            "/api/esop/settings/update",
            None,
            Some(json!({"lockDownDays": 365, "incomeTaxRate": 0.25})),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(
            body["applied"],
            json!({"lockDownDays": 365, "incomeTaxRate": 0.25})
        );
        let (status, body) = call(
            &server,
            Method::POST,
            "/api/backup/excel",
            None,
            Some(json!({})),
        )
        .await;
        assert_eq!(status, 409);
        assert_eq!(body["error"], "DEMO_MODE_ACTIVE");

        assert!(graph.requests().is_empty());
        assert!(yahoo.requests().is_empty());
    }

    #[tokio::test]
    async fn graceful_shutdown_completes_with_an_idle_keep_alive_client() {
        let mut server = TestServer::start(&[]).await;
        assert_eq!(server.get("/healthz").await.status(), 200);
        let _ = server.shutdown.take().unwrap().send(());
        let finished = tokio::time::timeout(Duration::from_secs(5), &mut server.task).await;
        assert!(
            matches!(finished, Ok(Ok(Ok(())))),
            "server did not stop: {finished:?}"
        );
    }
}
