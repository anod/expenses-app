//! Replays `tests/golden/spa-cases.json` against the real server over raw TCP.
//!
//! The golden was recorded from the genuine Node API (`express.static` plus the `index.html`
//! fallback of `apps/api/src/server.ts`) serving five fixture directories with pinned mtimes.
//! The same directories are rebuilt in a temp dir, the Rust server is started over each of them
//! and every recorded request is replayed: the status, every recorded header and the body must
//! match. Fixture paths that appear in error messages are rewritten to the temp dir (and the
//! `Content-Length`/`ETag` derived from such a body are recomputed).
#![cfg(unix)]

use expenses_api::clock::fixed_clock;
use expenses_api::config::load_config;
use expenses_api::http::weak_etag;
use expenses_api::server::{build_state, serve};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const GOLDEN: &str = include_str!("golden/spa-cases.json");

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

struct Running {
    addr: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
    _data: tempfile::TempDir,
}

impl Running {
    async fn finish(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let _ = self.task.await;
    }
}

fn build_fixture(spec: &Value, root: &Path) {
    fs::create_dir_all(root).unwrap();
    for dir in spec["dirs"].as_array().unwrap() {
        fs::create_dir_all(root.join(dir.as_str().unwrap())).unwrap();
    }
    for file in spec["files"].as_array().unwrap() {
        let path = root.join(file["path"].as_str().unwrap());
        let mut handle = fs::File::create(&path).unwrap();
        handle
            .write_all(file["content"].as_str().unwrap().as_bytes())
            .unwrap();
        let ms = file["mtimeMs"].as_f64().unwrap() as u64;
        handle
            .set_modified(UNIX_EPOCH + Duration::from_millis(ms))
            .unwrap();
    }
    for link in spec["links"].as_array().into_iter().flatten() {
        std::os::unix::fs::symlink(
            link["target"].as_str().unwrap(),
            root.join(link["path"].as_str().unwrap()),
        )
        .unwrap();
    }
}

async fn start(spa_dir: &Path) -> Running {
    let data = tempfile::Builder::new()
        .prefix("spa-data-")
        .tempdir()
        .unwrap();
    let mut vars: HashMap<String, String> = HashMap::new();
    for (key, value) in [
        ("NODE_ENV", "test"),
        ("EXPENSES_SOURCE", "dump"),
        ("SERVE_SPA", "true"),
        ("CORS_ORIGIN", "http://localhost:4200"),
    ] {
        vars.insert(key.to_string(), value.to_string());
    }
    vars.insert(
        "DB_PATH".to_string(),
        data.path()
            .join("expenses.db")
            .to_string_lossy()
            .into_owned(),
    );
    vars.insert(
        "DUMPS_DIR".to_string(),
        data.path().join("dumps").to_string_lossy().into_owned(),
    );
    vars.insert(
        "SPA_DIR".to_string(),
        spa_dir.to_string_lossy().into_owned(),
    );
    let config = load_config(&vars).expect("config");
    let at = chrono::DateTime::parse_from_rfc3339("2026-11-27T12:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let state =
        Arc::new(build_state(config, data.path(), fixed_clock(at), Some("UTC")).expect("state"));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, wait) = oneshot::channel::<()>();
    let task = tokio::spawn(serve(listener, state, async move {
        let _ = wait.await;
    }));
    Running {
        addr,
        stop: Some(stop),
        task,
        _data: data,
    }
}

async fn exchange(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: Option<&str>,
) -> std::io::Result<Vec<u8>> {
    let mut stream = TcpStream::connect(addr).await?;
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(text) = body {
        head.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            text.len()
        ));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if let Some(text) = body {
        stream.write_all(text.as_bytes()).await?;
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    Ok(raw)
}

fn parse_reply(raw: &[u8]) -> Result<Reply, String> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| format!("no response head in {} bytes", raw.len()))?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("bad status line {status_line:?}"))?;
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| format!("bad header line {line:?}"))?;
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_string();
        match headers.iter_mut().find(|(known, _)| *known == name) {
            Some((_, joined)) => {
                joined.push_str(", ");
                joined.push_str(&value);
            }
            None => headers.push((name, value)),
        }
    }
    Ok(Reply {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    })
}

fn clip(text: &str) -> String {
    let mut shown: String = text.chars().take(160).collect();
    if text.chars().count() > 160 {
        shown.push('…');
    }
    shown
}

/// `/healthz` reports the process uptime, so its body (and the length and ETag derived from it)
/// differs on every run.
fn is_healthz(path: &str) -> bool {
    matches!(path.split('?').next(), Some("/healthz" | "/healthz/"))
}

fn without_uptime(text: &str) -> Option<Value> {
    let mut value: Value = serde_json::from_str(text).ok()?;
    let object = value.as_object_mut()?;
    object.get("uptime")?.as_f64()?;
    object.insert("uptime".to_string(), Value::from(0));
    Some(value)
}

/// Compares one replayed exchange with its recording. `twin` is the rewritten body of the `GET`
/// answer a `HEAD` case mirrors, which fixes the `Content-Length` and `ETag` a `HEAD` reports.
fn differences(
    case: &Value,
    from: &str,
    to: &str,
    twin: Option<&str>,
    reply: &Reply,
) -> Vec<String> {
    let mut problems = Vec::new();
    let method = case["method"].as_str().unwrap();
    let volatile = is_healthz(case["path"].as_str().unwrap());
    let status = case["status"].as_u64().unwrap() as u16;
    if reply.status != status {
        problems.push(format!("status {} != {}", reply.status, status));
    }
    let recorded = case["text"].as_str().unwrap_or_default();
    let text = recorded.replace(from, to);
    let basis = if text != recorded {
        Some(text.as_str())
    } else {
        twin
    };
    let mut expected: Vec<(String, String)> = case["resHeaders"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, value)| (name.clone(), value.as_str().unwrap().to_string()))
        .collect();
    if let Some(basis) = basis {
        for (name, value) in expected.iter_mut() {
            match name.as_str() {
                "content-length" => *value = basis.len().to_string(),
                "etag" => *value = weak_etag(basis.as_bytes()),
                _ => {}
            }
        }
    }
    let derived = |name: &str| volatile && matches!(name, "content-length" | "etag");
    for (name, want) in expected.iter().filter(|(name, _)| !derived(name)) {
        match reply.headers.iter().find(|(known, _)| known == name) {
            None => problems.push(format!("missing header {name}: {want:?}")),
            Some((_, got)) if got != want => {
                problems.push(format!("header {name}: {got:?} != {want:?}"))
            }
            Some(_) => {}
        }
    }
    for (name, got) in &reply.headers {
        if matches!(name.as_str(), "date" | "connection") || derived(name) {
            continue;
        }
        if !expected.iter().any(|(known, _)| known == name) {
            problems.push(format!("extra header {name}: {got:?}"));
        }
    }
    let body = String::from_utf8_lossy(&reply.body).into_owned();
    if volatile && method != "HEAD" {
        if without_uptime(&body).is_none() || without_uptime(&body) != without_uptime(&text) {
            problems.push(format!("body {:?} != {:?}", clip(&body), clip(&text)));
        }
        let header = |name: &str| {
            reply
                .headers
                .iter()
                .find(|(known, _)| known == name)
                .map(|(_, value)| value.as_str())
        };
        if header("content-length") != Some(reply.body.len().to_string().as_str()) {
            problems.push(format!(
                "content-length {:?} for a {}-byte body",
                header("content-length"),
                reply.body.len()
            ));
        }
        if header("etag") != Some(weak_etag(&reply.body).as_str()) {
            problems.push(format!("etag {:?} does not match the body", header("etag")));
        }
    } else if body != text {
        problems.push(format!("body {:?} != {:?}", clip(&body), clip(&text)));
    }
    problems
}

#[tokio::test]
async fn every_recorded_spa_exchange_matches_node() {
    let golden: Value = serde_json::from_str(GOLDEN).unwrap();
    let cases = golden["cases"].as_array().unwrap();
    assert!(cases.len() > 400, "golden has {} cases", cases.len());
    let origin = golden["corsOrigin"].as_str().unwrap();
    assert_eq!(origin, "http://localhost:4200");

    let workspace = tempfile::Builder::new()
        .prefix("spa-fixtures-")
        .tempdir()
        .unwrap();
    let mut failures: Vec<String> = Vec::new();
    let mut replayed = 0usize;
    for (id, spec) in golden["fixtures"].as_object().unwrap() {
        let root = workspace.path().join(id);
        build_fixture(spec, &root);
        let recorded_dir = spec["dir"].as_str().unwrap();
        let actual_dir = root.to_string_lossy().into_owned();
        // `GET` answers that quote the fixture directory; their `HEAD` twins report its length.
        let twins: HashMap<&str, String> = cases
            .iter()
            .filter(|case| case["server"] == id.as_str() && case["method"] == "GET")
            .filter_map(|case| {
                let text = case["text"].as_str()?;
                text.contains(recorded_dir).then(|| {
                    (
                        case["path"].as_str().unwrap(),
                        text.replace(recorded_dir, &actual_dir),
                    )
                })
            })
            .collect();
        let running = start(&root).await;
        for case in cases.iter().filter(|case| case["server"] == id.as_str()) {
            let method = case["method"].as_str().unwrap();
            let path = case["path"].as_str().unwrap();
            let headers: Vec<(String, String)> = case["headers"]
                .as_object()
                .map(|object| {
                    object
                        .iter()
                        .map(|(name, value)| (name.clone(), value.as_str().unwrap().to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let body = match &case["json"] {
                Value::Null => None,
                json => Some(serde_json::to_string(json).unwrap()),
            };
            let name = case["name"].as_str().unwrap();
            replayed += 1;
            let raw = match tokio::time::timeout(
                Duration::from_secs(10),
                exchange(running.addr, method, path, &headers, body.as_deref()),
            )
            .await
            {
                Ok(Ok(raw)) => raw,
                Ok(Err(err)) => {
                    failures.push(format!("[{id}] {name}: {method} {path}: io error {err}"));
                    continue;
                }
                Err(_) => {
                    failures.push(format!("[{id}] {name}: {method} {path}: timed out"));
                    continue;
                }
            };
            let reply = match parse_reply(&raw) {
                Ok(reply) => reply,
                Err(err) => {
                    failures.push(format!("[{id}] {name}: {method} {path}: {err}"));
                    continue;
                }
            };
            let twin = twins
                .get(path)
                .map(String::as_str)
                .filter(|_| method == "HEAD");
            let problems = differences(case, recorded_dir, &actual_dir, twin, &reply);
            if !problems.is_empty() {
                failures.push(format!(
                    "[{id}] {name}: {method} {path}\n      {}",
                    problems.join("\n      ")
                ));
            }
        }
        running.finish().await;
    }
    assert_eq!(replayed, cases.len(), "every case belongs to a fixture");
    assert!(
        failures.is_empty(),
        "{} of {} recorded exchanges differ from Node:\n{}",
        failures.len(),
        replayed,
        failures.join("\n")
    );
}
