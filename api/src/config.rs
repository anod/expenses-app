//! Environment configuration, validated through the same stages, defaults and messages as the
//! former Node API's `config.ts` (zod `Common`, then `DumpFields`, then `GraphFields`), plus the
//! few Rust-only switches: `EXPENSES_GRAPH_WRITES`, `DEMO_MODE_FILE` and the loopback-only test
//! endpoint overrides used by the server tests.

use crate::jsfmt::number_to_string;
use crate::jsval::JsVal;
use crate::zod::{self, js_trim, Abort, NumCheck, Res, StrCheck, ZFail, Zctx};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::path::Path;

pub const DEFAULT_CORS_ORIGIN: &str = "http://localhost:4200";
const DEFAULT_TENANT_ID: &str = "9188040d-6c67-4c5b-b112-36a304b66dad";
const DEFAULT_AUTHORITY: &str = "https://login.microsoftonline.com/consumers";
const DEFAULT_GRAPH_BASE_URL: &str = "https://graph.microsoft.com/v1.0";
const DEFAULT_GRAPH_SCOPES: &str = "Files.ReadWrite,User.Read";
const CORS_WILDCARD_MESSAGE: &str =
    "CORS_ORIGIN=* is not allowed; set it to the SPA origin (scheme + host[+port]).";
const REQUIRE_AUTH_MESSAGE: &str = "Invalid configuration: ALLOWED_OIDS must list at least one \
Microsoft `oid` when REQUIRE_AUTH=true. Otherwise any consenting Microsoft account could obtain \
a valid token for this app and call the API.";
const LOG_LEVELS: [&str; 6] = ["fatal", "error", "warn", "info", "debug", "trace"];
const NODE_ENVS: [&str; 3] = ["development", "production", "test"];
const SOURCES: [&str; 2] = ["graph", "dump"];

/// A configuration failure: `message` is exactly what the process prints before exiting 1.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigError {
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConfigError {}

impl ConfigError {
    fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// `bail()` in `config.ts`: one `  <path>: <message>` line per issue.
    fn from_issues(suffix: &str, issues: &[Value]) -> Self {
        let lines: Vec<String> = issues
            .iter()
            .map(|issue| {
                let path = issue
                    .get("path")
                    .and_then(Value::as_array)
                    .map(|parts| {
                        parts
                            .iter()
                            .map(|part| match part {
                                Value::String(text) => text.clone(),
                                other => other.to_string(),
                            })
                            .collect::<Vec<_>>()
                            .join(".")
                    })
                    .unwrap_or_default();
                let message = issue.get("message").and_then(Value::as_str).unwrap_or("");
                format!("  {path}: {message}")
            })
            .collect();
        Self::plain(format!(
            "Invalid configuration{suffix}:\n{}",
            lines.join("\n")
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpensesSource {
    Graph,
    Dump,
}

impl ExpensesSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ExpensesSource::Graph => "graph",
            ExpensesSource::Dump => "dump",
        }
    }
}

#[derive(Clone)]
pub struct GraphConfig {
    pub microsoft_client_id: String,
    pub microsoft_authority: String,
    pub graph_scopes: Vec<String>,
    pub onedrive_workbook_url: Option<String>,
    pub worksheet_name: String,
    pub esop_workbook_url: Option<String>,
    pub esop_worksheet_name: String,
    pub graph_base_url: String,
    pub graph_timeout_ms: f64,
    pub api_audience: Option<String>,
}

impl GraphConfig {
    /// `API_AUDIENCE || api://<clientId>`
    pub fn api_audience_value(&self) -> String {
        match &self.api_audience {
            Some(audience) if !audience.is_empty() => audience.clone(),
            _ => format!("api://{}", self.microsoft_client_id),
        }
    }

    /// The scope the SPA requests for this API.
    pub fn api_scope(&self) -> String {
        format!("{}/access", self.api_audience_value())
    }

    /// The accepted token audiences: the API URI and the bare client id.
    pub fn audiences(&self) -> Vec<String> {
        vec![self.api_audience_value(), self.microsoft_client_id.clone()]
    }
}

/// The OneDrive share URLs are capability tokens, so they never reach a log line.
impl fmt::Debug for GraphConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redact = |url: &Option<String>| url.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("GraphConfig")
            .field("microsoft_client_id", &self.microsoft_client_id)
            .field("microsoft_authority", &self.microsoft_authority)
            .field("graph_scopes", &self.graph_scopes)
            .field(
                "onedrive_workbook_url",
                &redact(&self.onedrive_workbook_url),
            )
            .field("worksheet_name", &self.worksheet_name)
            .field("esop_workbook_url", &redact(&self.esop_workbook_url))
            .field("esop_worksheet_name", &self.esop_worksheet_name)
            .field("graph_base_url", &self.graph_base_url)
            .field("graph_timeout_ms", &self.graph_timeout_ms)
            .field("api_audience", &self.api_audience)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    /// `PORT` is validated as a positive integer only, so it can still exceed 65535; see
    /// [`Config::listen_port`].
    pub port: f64,
    pub log_level: String,
    pub node_env: String,
    pub cors_origin: String,
    pub expenses_source: ExpensesSource,
    pub serve_spa: bool,
    pub spa_dir: String,
    pub require_auth: bool,
    pub microsoft_tenant_id: String,
    pub allowed_oids: Vec<String>,
    pub dumps_dir: String,
    pub db_path: String,
    pub graph: Option<GraphConfig>,
    /// `EXPENSES_GRAPH_WRITES`: when false every Microsoft Graph mutation is refused with an
    /// explicit error. Reads are unaffected.
    pub graph_writes_enabled: bool,
    /// `DEMO_MODE_FILE`: overrides `<dirname(DB_PATH)>/demo-mode.json`.
    pub demo_mode_file: Option<String>,
    /// `EXPENSES_JWKS_URL`: test-only override (`NODE_ENV=test`, loopback host).
    pub jwks_url_override: Option<String>,
    /// `EXPENSES_MARKET_DATA_BASE_URL`: test-only Yahoo override (`NODE_ENV=test`, loopback host).
    pub market_data_base_url: Option<String>,
}

impl Config {
    pub fn is_graph(&self) -> bool {
        self.graph.is_some()
    }

    /// The TCP port to bind. Node's `app.listen` throws `ERR_SOCKET_BAD_PORT` above 65535.
    pub fn listen_port(&self) -> Result<u16, String> {
        if self.port >= 1.0 && self.port <= 65535.0 && self.port.fract() == 0.0 {
            Ok(self.port as u16)
        } else {
            Err(format!(
                "RangeError [ERR_SOCKET_BAD_PORT]: options.port should be >= 0 and < 65536. \
Received type number ({}).",
                number_to_string(self.port)
            ))
        }
    }
}

struct Common {
    port: f64,
    log_level: String,
    node_env: String,
    cors_origin: String,
    expenses_source: String,
    serve_spa: bool,
    spa_dir: String,
    require_auth: bool,
    microsoft_tenant_id: String,
    allowed_oids: Vec<String>,
}

/// `/^(1|true|yes|on)$/i` — ASCII case folding only, like a JavaScript regex without the `u` flag.
fn is_truthy(text: &str) -> bool {
    matches!(
        text.to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn flag_s(_cx: &mut Zctx, v: Option<&JsVal>) -> Res<bool> {
    // The environment only ever holds strings, which `z.union([z.string(), z.boolean()])` takes.
    match v {
        Some(JsVal::Str(text)) => Ok(is_truthy(text)),
        _ => Ok(false),
    }
}

/// `s.split(',').map((x) => x.trim()).filter(Boolean)`
fn csv(text: &str) -> Vec<String> {
    text.split(',')
        .map(|part| js_trim(part).to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

fn non_empty_s(cx: &mut Zctx, v: Option<&JsVal>, default: &str) -> Res<String> {
    cx.defaulted(v, default.to_string(), |cx, v| {
        cx.string(v, &[StrCheck::Min(1)])
    })
}

fn common(cx: &mut Zctx, v: Option<&JsVal>) -> Res<Common> {
    let obj = cx.object(v)?;
    let port = cx.field(obj, "PORT", |cx, v| {
        cx.defaulted(v, 4000.0, |cx, v| {
            cx.coerce_number(v, &[NumCheck::Int, NumCheck::Min(0.0, false)])
        })
    });
    let log_level = cx.field(obj, "LOG_LEVEL", |cx, v| {
        cx.defaulted(v, "info".to_string(), |cx, v| cx.enum_of(v, &LOG_LEVELS))
    });
    let node_env = cx.field(obj, "NODE_ENV", |cx, v| {
        cx.defaulted(v, "development".to_string(), |cx, v| {
            cx.enum_of(v, &NODE_ENVS)
        })
    });
    let cors_origin = cx.field(obj, "CORS_ORIGIN", |cx, v| {
        let value = cx.defaulted(v, DEFAULT_CORS_ORIGIN.to_string(), |cx, v| {
            cx.string(v, &[])
        })?;
        if value == "*" {
            cx.custom(CORS_WILDCARD_MESSAGE);
        }
        Ok(value)
    });
    let expenses_source = cx.field(obj, "EXPENSES_SOURCE", |cx, v| {
        cx.defaulted(v, "graph".to_string(), |cx, v| cx.enum_of(v, &SOURCES))
    });
    let serve_spa = cx.field(obj, "SERVE_SPA", flag_s);
    let spa_dir = cx.field(obj, "SPA_DIR", |cx, v| {
        non_empty_s(cx, v, "./web/dist/web/browser")
    });
    let require_auth = cx.field(obj, "REQUIRE_AUTH", flag_s);
    let microsoft_tenant_id = cx.field(obj, "MICROSOFT_TENANT_ID", |cx, v| {
        non_empty_s(cx, v, DEFAULT_TENANT_ID)
    });
    let allowed_oids = cx.field(obj, "ALLOWED_OIDS", |cx, v| {
        cx.defaulted(v, Vec::new(), |cx, v| {
            cx.string(v, &[]).map(|text| csv(&text))
        })
    });
    let (
        Ok(port),
        Ok(log_level),
        Ok(node_env),
        Ok(cors_origin),
        Ok(expenses_source),
        Ok(serve_spa),
        Ok(spa_dir),
        Ok(require_auth),
        Ok(microsoft_tenant_id),
        Ok(allowed_oids),
    ) = (
        port,
        log_level,
        node_env,
        cors_origin,
        expenses_source,
        serve_spa,
        spa_dir,
        require_auth,
        microsoft_tenant_id,
        allowed_oids,
    )
    else {
        return Err(Abort);
    };
    Ok(Common {
        port,
        log_level,
        node_env,
        cors_origin,
        expenses_source,
        serve_spa,
        spa_dir,
        require_auth,
        microsoft_tenant_id,
        allowed_oids,
    })
}

fn dump_fields(cx: &mut Zctx, v: Option<&JsVal>) -> Res<(String, String)> {
    let obj = cx.object(v)?;
    let dumps_dir = cx.field(obj, "DUMPS_DIR", |cx, v| non_empty_s(cx, v, "./dumps"));
    let db_path = cx.field(obj, "DB_PATH", |cx, v| {
        non_empty_s(cx, v, "./data/expenses.db")
    });
    let (Ok(dumps_dir), Ok(db_path)) = (dumps_dir, db_path) else {
        return Err(Abort);
    };
    Ok((dumps_dir, db_path))
}

/// zod's `z.string().uuid()` (the version-agnostic 8-4-4-4-12 hex shape).
fn guid_ok(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// zod's `z.string().url()` is `new URL(value)` (WHATWG parsing).
fn url_ok(text: &str) -> bool {
    url::Url::parse(text).is_ok()
}

fn url_s(cx: &mut Zctx, v: Option<&JsVal>) -> Res<String> {
    cx.string(v, &[StrCheck::Regex(url_ok, Some("Invalid url"))])
}

/// `z.string().url(message).optional().or(z.literal('').transform(() => undefined))`
fn optional_url_s(cx: &mut Zctx, v: Option<&JsVal>, message: &'static str) -> Res<Option<String>> {
    cx.union(
        v,
        |cx, v| {
            cx.optional(v, |cx, v| {
                cx.string(v, &[StrCheck::Regex(url_ok, Some(message))])
            })
        },
        |cx, v| cx.literal_str(v, "").map(|()| None),
    )
}

fn graph_fields(cx: &mut Zctx, v: Option<&JsVal>) -> Res<GraphConfig> {
    let obj = cx.object(v)?;
    let microsoft_client_id = cx.field(obj, "MICROSOFT_CLIENT_ID", |cx, v| {
        cx.string(
            v,
            &[StrCheck::Regex(
                guid_ok,
                Some("MICROSOFT_CLIENT_ID must be a GUID"),
            )],
        )
    });
    let microsoft_authority = cx.field(obj, "MICROSOFT_AUTHORITY", |cx, v| {
        cx.defaulted(v, DEFAULT_AUTHORITY.to_string(), url_s)
    });
    let graph_scopes = cx.field(obj, "GRAPH_SCOPES", |cx, v| {
        cx.defaulted(v, csv(DEFAULT_GRAPH_SCOPES), |cx, v| {
            cx.string(v, &[]).map(|text| csv(&text))
        })
    });
    let onedrive_workbook_url = cx.field(obj, "ONEDRIVE_WORKBOOK_URL", |cx, v| {
        optional_url_s(cx, v, "ONEDRIVE_WORKBOOK_URL must be a URL")
    });
    let worksheet_name = cx.field(obj, "WORKSHEET_NAME", |cx, v| non_empty_s(cx, v, "Sheet1"));
    let esop_workbook_url = cx.field(obj, "ESOP_WORKBOOK_URL", |cx, v| {
        optional_url_s(cx, v, "ESOP_WORKBOOK_URL must be a URL")
    });
    let esop_worksheet_name = cx.field(obj, "ESOP_WORKSHEET_NAME", |cx, v| {
        non_empty_s(cx, v, "ESOP")
    });
    let graph_base_url = cx.field(obj, "GRAPH_BASE_URL", |cx, v| {
        cx.defaulted(v, DEFAULT_GRAPH_BASE_URL.to_string(), url_s)
    });
    let graph_timeout_ms = cx.field(obj, "GRAPH_TIMEOUT_MS", |cx, v| {
        cx.defaulted(v, 15_000.0, |cx, v| {
            cx.coerce_number(v, &[NumCheck::Int, NumCheck::Min(0.0, false)])
        })
    });
    let api_audience = cx.field(obj, "API_AUDIENCE", |cx, v| {
        cx.optional(v, |cx, v| cx.string(v, &[]))
            .map(|audience| audience.filter(|text| !text.is_empty()))
    });
    let (
        Ok(microsoft_client_id),
        Ok(microsoft_authority),
        Ok(graph_scopes),
        Ok(onedrive_workbook_url),
        Ok(worksheet_name),
        Ok(esop_workbook_url),
        Ok(esop_worksheet_name),
        Ok(graph_base_url),
        Ok(graph_timeout_ms),
        Ok(api_audience),
    ) = (
        microsoft_client_id,
        microsoft_authority,
        graph_scopes,
        onedrive_workbook_url,
        worksheet_name,
        esop_workbook_url,
        esop_worksheet_name,
        graph_base_url,
        graph_timeout_ms,
        api_audience,
    )
    else {
        return Err(Abort);
    };
    Ok(GraphConfig {
        microsoft_client_id,
        microsoft_authority,
        graph_scopes,
        onedrive_workbook_url,
        worksheet_name,
        esop_workbook_url,
        esop_worksheet_name,
        graph_base_url,
        graph_timeout_ms,
        api_audience,
    })
}

fn run_stage<T>(
    env: &JsVal,
    suffix: &str,
    schema: impl FnOnce(&mut Zctx, Option<&JsVal>) -> Res<T>,
) -> Result<T, ConfigError> {
    match zod::parse(env, schema) {
        Ok(value) => Ok(value),
        Err(ZFail::Issues(issues)) => Err(ConfigError::from_issues(suffix, &issues)),
        Err(ZFail::Thrown(message)) => Err(ConfigError::plain(format!(
            "Invalid configuration{suffix}: {message}"
        ))),
    }
}

/// The host of a loopback test endpoint (`127.0.0.0/8`, `::1` or `localhost`) over http(s).
fn is_loopback_http_url(text: &str) -> bool {
    let Ok(parsed) = url::Url::parse(text) else {
        return false;
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn parse_graph_writes(raw: &str) -> Option<bool> {
    match js_trim(raw).to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

struct Extras {
    graph_writes_enabled: bool,
    demo_mode_file: Option<String>,
    jwks_url_override: Option<String>,
    market_data_base_url: Option<String>,
}

fn non_empty_var<'a>(env: &'a HashMap<String, String>, key: &str) -> Option<&'a String> {
    env.get(key).filter(|value| !value.is_empty())
}

/// The Rust-only variables, reported with the same layout as the zod stages. Values are never
/// echoed: they can be paths or URLs.
fn parse_extras(env: &HashMap<String, String>, node_env: &str) -> Result<Extras, ConfigError> {
    let mut problems: Vec<(&str, &str)> = Vec::new();

    let graph_writes_enabled = match env.get("EXPENSES_GRAPH_WRITES") {
        None => true,
        Some(raw) => match parse_graph_writes(raw) {
            Some(enabled) => enabled,
            None => {
                problems.push((
                    "EXPENSES_GRAPH_WRITES",
                    "Invalid value. Expected one of true, false, 1, 0, yes, no, on, off",
                ));
                true
            }
        },
    };

    let demo_mode_file = non_empty_var(env, "DEMO_MODE_FILE").cloned();

    let mut loopback_override = |key: &'static str| -> Option<String> {
        let value = non_empty_var(env, key)?;
        if node_env != "test" {
            problems.push((key, "Only honored when NODE_ENV=test"));
            None
        } else if !is_loopback_http_url(value) {
            problems.push((
                key,
                "Must be an http(s) URL on a loopback host (127.0.0.1, ::1 or localhost)",
            ));
            None
        } else {
            Some(value.clone())
        }
    };
    let jwks_url_override = loopback_override("EXPENSES_JWKS_URL");
    let market_data_base_url = loopback_override("EXPENSES_MARKET_DATA_BASE_URL");

    if !problems.is_empty() {
        let lines: Vec<String> = problems
            .iter()
            .map(|(key, message)| format!("  {key}: {message}"))
            .collect();
        return Err(ConfigError::plain(format!(
            "Invalid configuration:\n{}",
            lines.join("\n")
        )));
    }
    Ok(Extras {
        graph_writes_enabled,
        demo_mode_file,
        jwks_url_override,
        market_data_base_url,
    })
}

fn env_to_jsval(env: &HashMap<String, String>) -> JsVal {
    let mut entries: Vec<(String, JsVal)> = env
        .iter()
        .map(|(key, value)| (key.clone(), JsVal::Str(value.clone())))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    JsVal::Obj(entries)
}

/// `loadConfig(env)`.
pub fn load_config(env: &HashMap<String, String>) -> Result<Config, ConfigError> {
    let jsenv = env_to_jsval(env);
    let common = run_stage(&jsenv, "", common)?;
    let (dumps_dir, db_path) = run_stage(&jsenv, "", dump_fields)?;
    let source = if common.expenses_source == "dump" {
        ExpensesSource::Dump
    } else {
        ExpensesSource::Graph
    };

    let graph = if source == ExpensesSource::Graph {
        let graph = run_stage(
            &jsenv,
            " (required when EXPENSES_SOURCE=graph)",
            graph_fields,
        )?;
        if common.require_auth && common.allowed_oids.is_empty() {
            return Err(ConfigError::plain(REQUIRE_AUTH_MESSAGE));
        }
        Some(graph)
    } else {
        None
    };

    let extras = parse_extras(env, &common.node_env)?;
    Ok(Config {
        port: common.port,
        log_level: common.log_level,
        node_env: common.node_env,
        cors_origin: common.cors_origin,
        expenses_source: source,
        serve_spa: common.serve_spa,
        spa_dir: common.spa_dir,
        require_auth: common.require_auth,
        microsoft_tenant_id: common.microsoft_tenant_id,
        allowed_oids: common.allowed_oids,
        dumps_dir,
        db_path,
        graph,
        graph_writes_enabled: extras.graph_writes_enabled,
        demo_mode_file: extras.demo_mode_file,
        jwks_url_override: extras.jwks_url_override,
        market_data_base_url: extras.market_data_base_url,
    })
}

/// The process environment, skipping anything that is not valid Unicode.
pub fn env_from_process() -> HashMap<String, String> {
    std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

/// `dotenv` with `override: false`: variables already present win, and among the files the first
/// one that defines a key wins. Malformed lines are skipped, like dotenv does.
pub fn load_dotenv_files(env: &mut HashMap<String, String>, files: &[&Path]) {
    for file in files {
        let Ok(entries) = dotenvy::from_path_iter(file) else {
            continue;
        };
        for entry in entries.take(100_000) {
            if let Ok((key, value)) = entry {
                env.entry(key).or_insert(value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    fn dump_env(extra: &[(&str, &str)]) -> HashMap<String, String> {
        let mut vars = env(&[("EXPENSES_SOURCE", "dump")]);
        vars.extend(env(extra));
        vars
    }

    const CLIENT_ID: &str = "11111111-1111-4111-8111-111111111111";

    fn graph_env(extra: &[(&str, &str)]) -> HashMap<String, String> {
        let mut vars = env(&[("MICROSOFT_CLIENT_ID", CLIENT_ID)]);
        vars.extend(env(extra));
        vars
    }

    fn error(vars: &HashMap<String, String>) -> String {
        load_config(vars)
            .expect_err("config should be rejected")
            .message
    }

    #[test]
    fn dump_defaults() {
        let config = load_config(&dump_env(&[])).unwrap();
        assert_eq!(config.port, 4000.0);
        assert_eq!(config.log_level, "info");
        assert_eq!(config.node_env, "development");
        assert_eq!(config.cors_origin, "http://localhost:4200");
        assert_eq!(config.expenses_source, ExpensesSource::Dump);
        assert!(!config.serve_spa && !config.require_auth);
        assert_eq!(config.spa_dir, "./web/dist/web/browser");
        assert_eq!(
            config.microsoft_tenant_id,
            "9188040d-6c67-4c5b-b112-36a304b66dad"
        );
        assert!(config.allowed_oids.is_empty());
        assert_eq!(config.dumps_dir, "./dumps");
        assert_eq!(config.db_path, "./data/expenses.db");
        assert!(config.graph.is_none() && !config.is_graph());
        assert!(config.graph_writes_enabled);
        assert!(config.demo_mode_file.is_none());
    }

    #[test]
    fn source_defaults_to_graph_and_needs_a_client_id() {
        assert_eq!(
            error(&env(&[])),
            "Invalid configuration (required when EXPENSES_SOURCE=graph):\n  \
MICROSOFT_CLIENT_ID: Required"
        );
        let config = load_config(&graph_env(&[])).unwrap();
        assert_eq!(config.expenses_source, ExpensesSource::Graph);
        let graph = config.graph.unwrap();
        assert_eq!(graph.microsoft_authority, DEFAULT_AUTHORITY);
        assert_eq!(graph.graph_base_url, DEFAULT_GRAPH_BASE_URL);
        assert_eq!(graph.graph_scopes, vec!["Files.ReadWrite", "User.Read"]);
        assert_eq!(graph.worksheet_name, "Sheet1");
        assert_eq!(graph.esop_worksheet_name, "ESOP");
        assert_eq!(graph.graph_timeout_ms, 15_000.0);
        assert!(graph.onedrive_workbook_url.is_none() && graph.api_audience.is_none());
    }

    #[test]
    fn port_messages_follow_zod() {
        let cases = [
            ("abc", "Expected number, received nan"),
            ("1.5", "Expected integer, received float"),
            ("0", "Number must be greater than 0"),
            ("", "Number must be greater than 0"),
            ("-3", "Number must be greater than 0"),
        ];
        for (value, message) in cases {
            assert_eq!(
                error(&dump_env(&[("PORT", value)])),
                format!("Invalid configuration:\n  PORT: {message}"),
                "PORT={value:?}"
            );
        }
        assert_eq!(
            load_config(&dump_env(&[("PORT", " 8080 ")])).unwrap().port,
            8080.0
        );
    }

    #[test]
    fn oversized_ports_pass_validation_but_cannot_listen() {
        let config = load_config(&dump_env(&[("PORT", "70000")])).unwrap();
        assert_eq!(
            config.listen_port().unwrap_err(),
            "RangeError [ERR_SOCKET_BAD_PORT]: options.port should be >= 0 and < 65536. \
Received type number (70000)."
        );
        assert_eq!(
            load_config(&dump_env(&[("PORT", "4000")]))
                .unwrap()
                .listen_port(),
            Ok(4000)
        );
    }

    #[test]
    fn enum_and_cors_messages() {
        assert_eq!(
            error(&dump_env(&[("LOG_LEVEL", "verbose")])),
            "Invalid configuration:\n  LOG_LEVEL: Invalid enum value. Expected 'fatal' | 'error' \
| 'warn' | 'info' | 'debug' | 'trace', received 'verbose'"
        );
        assert_eq!(
            error(&dump_env(&[("NODE_ENV", "")])),
            "Invalid configuration:\n  NODE_ENV: Invalid enum value. Expected 'development' | \
'production' | 'test', received ''"
        );
        assert_eq!(
            error(&env(&[("EXPENSES_SOURCE", "excel")])),
            "Invalid configuration:\n  EXPENSES_SOURCE: Invalid enum value. Expected 'graph' | \
'dump', received 'excel'"
        );
        assert_eq!(
            error(&dump_env(&[("CORS_ORIGIN", "*")])),
            "Invalid configuration:\n  CORS_ORIGIN: CORS_ORIGIN=* is not allowed; set it to the \
SPA origin (scheme + host[+port])."
        );
    }

    #[test]
    fn issues_come_in_schema_order_and_stages_stop_at_the_first_failure() {
        assert_eq!(
            error(&dump_env(&[
                ("ALLOWED_OIDS", ","),
                ("SPA_DIR", ""),
                ("LOG_LEVEL", "x"),
                ("PORT", "0"),
            ])),
            "Invalid configuration:\n  PORT: Number must be greater than 0\n  LOG_LEVEL: Invalid \
enum value. Expected 'fatal' | 'error' | 'warn' | 'info' | 'debug' | 'trace', received 'x'\n  \
SPA_DIR: String must contain at least 1 character(s)"
        );
        // The dump stage is only reached once the common stage passed.
        assert_eq!(
            error(&dump_env(&[("DB_PATH", ""), ("PORT", "0")])),
            "Invalid configuration:\n  PORT: Number must be greater than 0"
        );
        assert_eq!(
            error(&dump_env(&[("DB_PATH", ""), ("DUMPS_DIR", "")])),
            "Invalid configuration:\n  DUMPS_DIR: String must contain at least 1 character(s)\n  \
DB_PATH: String must contain at least 1 character(s)"
        );
    }

    #[test]
    fn boolean_flags_accept_one_true_yes_on_only() {
        for value in ["1", "true", "TRUE", "Yes", "oN"] {
            let config =
                load_config(&dump_env(&[("SERVE_SPA", value), ("REQUIRE_AUTH", value)])).unwrap();
            assert!(config.serve_spa && config.require_auth, "{value}");
        }
        for value in ["0", "", "false", "enabled", "truee", " true", "yeſ"] {
            let config =
                load_config(&dump_env(&[("SERVE_SPA", value), ("REQUIRE_AUTH", value)])).unwrap();
            assert!(!config.serve_spa && !config.require_auth, "{value:?}");
        }
    }

    #[test]
    fn allowed_oids_are_trimmed_and_blanks_dropped() {
        let config = load_config(&dump_env(&[("ALLOWED_OIDS", " a ,, b\t, ,c")])).unwrap();
        assert_eq!(config.allowed_oids, vec!["a", "b", "c"]);
    }

    #[test]
    fn graph_fields_follow_zod() {
        let config = load_config(&graph_env(&[
            ("GRAPH_SCOPES", " Files.Read , ,User.Read "),
            (
                "ONEDRIVE_WORKBOOK_URL",
                "https://example.invalid/synthetic-a",
            ),
            ("ESOP_WORKBOOK_URL", ""),
            ("API_AUDIENCE", ""),
            ("GRAPH_TIMEOUT_MS", "200"),
            ("WORKSHEET_NAME", "Data"),
        ]))
        .unwrap();
        let graph = config.graph.unwrap();
        assert_eq!(graph.graph_scopes, vec!["Files.Read", "User.Read"]);
        assert_eq!(
            graph.onedrive_workbook_url.as_deref(),
            Some("https://example.invalid/synthetic-a")
        );
        assert!(graph.esop_workbook_url.is_none());
        assert!(graph.api_audience.is_none());
        assert_eq!(graph.api_audience_value(), format!("api://{CLIENT_ID}"));
        assert_eq!(graph.api_scope(), format!("api://{CLIENT_ID}/access"));
        assert_eq!(
            graph.audiences(),
            vec![format!("api://{CLIENT_ID}"), CLIENT_ID.to_string()]
        );
        assert_eq!(graph.graph_timeout_ms, 200.0);
        assert_eq!(graph.worksheet_name, "Data");

        let custom = load_config(&graph_env(&[("API_AUDIENCE", "api://custom")])).unwrap();
        assert_eq!(custom.graph.unwrap().api_scope(), "api://custom/access");
    }

    #[test]
    fn graph_field_messages_follow_zod() {
        assert_eq!(
            error(&env(&[("MICROSOFT_CLIENT_ID", "not-a-guid")])),
            "Invalid configuration (required when EXPENSES_SOURCE=graph):\n  MICROSOFT_CLIENT_ID: \
MICROSOFT_CLIENT_ID must be a GUID"
        );
        assert_eq!(
            error(&graph_env(&[
                ("MICROSOFT_AUTHORITY", "login"),
                ("ONEDRIVE_WORKBOOK_URL", "nope"),
                ("ESOP_WORKBOOK_URL", "also nope"),
                ("GRAPH_BASE_URL", ""),
                ("GRAPH_TIMEOUT_MS", "1.5"),
                ("ESOP_WORKSHEET_NAME", ""),
            ])),
            "Invalid configuration (required when EXPENSES_SOURCE=graph):\n  MICROSOFT_AUTHORITY: \
Invalid url\n  ONEDRIVE_WORKBOOK_URL: ONEDRIVE_WORKBOOK_URL must be a URL\n  ESOP_WORKBOOK_URL: \
ESOP_WORKBOOK_URL must be a URL\n  ESOP_WORKSHEET_NAME: String must contain at least 1 \
character(s)\n  GRAPH_BASE_URL: Invalid url\n  GRAPH_TIMEOUT_MS: Expected integer, received float"
        );
    }

    #[test]
    fn graph_mode_with_required_auth_needs_an_allowlist() {
        assert_eq!(
            error(&graph_env(&[("REQUIRE_AUTH", "true")])),
            "Invalid configuration: ALLOWED_OIDS must list at least one Microsoft `oid` when \
REQUIRE_AUTH=true. Otherwise any consenting Microsoft account could obtain a valid token for this \
app and call the API."
        );
        let config = load_config(&graph_env(&[
            ("REQUIRE_AUTH", "true"),
            ("ALLOWED_OIDS", "33333333-3333-4333-8333-333333333333"),
        ]))
        .unwrap();
        assert!(config.require_auth);
        // Dump mode never checks it: its routes are not behind the guard.
        assert!(load_config(&dump_env(&[("REQUIRE_AUTH", "true")])).is_ok());
    }

    #[test]
    fn graph_writes_switch_is_strict() {
        for (value, expected) in [
            ("false", false),
            ("0", false),
            ("NO", false),
            (" off ", false),
            ("true", true),
            ("1", true),
            ("Yes", true),
            ("on", true),
        ] {
            let config = load_config(&dump_env(&[("EXPENSES_GRAPH_WRITES", value)])).unwrap();
            assert_eq!(config.graph_writes_enabled, expected, "{value:?}");
        }
        for value in ["", "maybe", "disabled", "2"] {
            assert_eq!(
                error(&dump_env(&[("EXPENSES_GRAPH_WRITES", value)])),
                "Invalid configuration:\n  EXPENSES_GRAPH_WRITES: Invalid value. Expected one of \
true, false, 1, 0, yes, no, on, off",
                "{value:?}"
            );
        }
    }

    #[test]
    fn test_endpoints_need_test_mode_and_a_loopback_host() {
        let ok = load_config(&dump_env(&[
            ("NODE_ENV", "test"),
            ("EXPENSES_JWKS_URL", "http://127.0.0.1:9/jwks"),
            ("EXPENSES_MARKET_DATA_BASE_URL", "http://localhost:9/market"),
        ]))
        .unwrap();
        assert_eq!(
            ok.jwks_url_override.as_deref(),
            Some("http://127.0.0.1:9/jwks")
        );
        assert_eq!(
            ok.market_data_base_url.as_deref(),
            Some("http://localhost:9/market")
        );
        assert!(load_config(&dump_env(&[
            ("NODE_ENV", "test"),
            ("EXPENSES_JWKS_URL", "http://[::1]:9/jwks"),
        ]))
        .is_ok());

        assert_eq!(
            error(&dump_env(&[
                ("NODE_ENV", "production"),
                ("EXPENSES_JWKS_URL", "http://127.0.0.1:9/jwks"),
            ])),
            "Invalid configuration:\n  EXPENSES_JWKS_URL: Only honored when NODE_ENV=test"
        );
        for url in [
            "https://attacker.example/jwks",
            "http://127.0.0.1.example/jwks",
            "ftp://127.0.0.1/jwks",
            "not a url",
        ] {
            assert_eq!(
                error(&dump_env(&[
                    ("NODE_ENV", "test"),
                    ("EXPENSES_MARKET_DATA_BASE_URL", url),
                ])),
                "Invalid configuration:\n  EXPENSES_MARKET_DATA_BASE_URL: Must be an http(s) URL on \
a loopback host (127.0.0.1, ::1 or localhost)",
                "{url}"
            );
        }
        // An empty value means "not set".
        assert!(load_config(&dump_env(&[("EXPENSES_JWKS_URL", "")]))
            .unwrap()
            .jwks_url_override
            .is_none());
    }

    #[test]
    fn debug_output_never_shows_workbook_urls() {
        let secret = "https://example.invalid/share?token=SECRET-CAPABILITY";
        let config = load_config(&graph_env(&[
            ("ONEDRIVE_WORKBOOK_URL", secret),
            ("ESOP_WORKBOOK_URL", secret),
        ]))
        .unwrap();
        let printed = format!("{config:?}");
        assert!(!printed.contains("SECRET-CAPABILITY"), "{printed}");
        assert!(printed.contains("[REDACTED]"));
    }

    #[test]
    fn dotenv_files_never_override_and_the_first_file_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let first = dir.join("first.env");
        let second = dir.join("second.env");
        std::fs::write(&first, "A=from-first\nB=from-first\n").unwrap();
        std::fs::write(
            &second,
            "B=from-second\nC=from-second\nD=\"quoted value\"\n",
        )
        .unwrap();
        let mut vars = env(&[("A", "from-process")]);
        load_dotenv_files(
            &mut vars,
            &[first.as_path(), second.as_path(), &dir.join("missing.env")],
        );
        assert_eq!(vars["A"], "from-process");
        assert_eq!(vars["B"], "from-first");
        assert_eq!(vars["C"], "from-second");
        assert_eq!(vars["D"], "quoted value");
    }
}
