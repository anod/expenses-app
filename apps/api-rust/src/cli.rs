//! The command line of the `expenses-api` binary.
//!
//! * `expenses-api` / `expenses-api serve` runs the server (the Node `server.js`).
//! * `expenses-api healthcheck [--url URL]` probes `/healthz` (the container `HEALTHCHECK`).
//! * `expenses-api backup-db` takes a SQLite online backup (the Node `backup-db.js`).

use std::time::Duration;

use crate::{backup_db, config, logging, paths, server};

pub const USAGE: &str = "\
Usage: expenses-api [COMMAND]

Commands:
  serve                     Run the API server (default)
  healthcheck [--url URL]   Exit 0 when GET /healthz answers 2xx
                            (default http://127.0.0.1:$PORT/healthz, PORT defaults to 4000)
  backup-db                 Write a SQLite online backup (DB_PATH, BACKUP_DIR, BACKUP_RETENTION)
  help                      Show this text
";

const HEALTHCHECK_TIMEOUT: Duration = Duration::from_secs(3);
const WORKER_STACK_SIZE: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Serve,
    Healthcheck { url: Option<String> },
    BackupDb,
    Help,
}

/// Parses the arguments after the program name.
pub fn parse(args: &[String]) -> Result<Command, String> {
    let Some(first) = args.first() else {
        return Ok(Command::Serve);
    };
    let rest = &args[1..];
    match first.as_str() {
        "serve" => no_arguments(rest).map(|()| Command::Serve),
        "backup-db" => no_arguments(rest).map(|()| Command::BackupDb),
        "help" | "-h" | "--help" => Ok(Command::Help),
        "healthcheck" => {
            let mut url = None;
            let mut rest = rest.iter();
            while let Some(arg) = rest.next() {
                if arg == "--url" {
                    let value = rest.next().ok_or("--url needs a value")?;
                    url = Some(value.clone());
                } else if let Some(value) = arg.strip_prefix("--url=") {
                    url = Some(value.to_string());
                } else {
                    return Err(format!("unexpected argument for healthcheck: {arg}"));
                }
            }
            Ok(Command::Healthcheck { url })
        }
        other => Err(format!("unknown command: {other}")),
    }
}

fn no_arguments(rest: &[String]) -> Result<(), String> {
    match rest.first() {
        None => Ok(()),
        Some(arg) => Err(format!("unexpected argument: {arg}")),
    }
}

/// `--url` when given, otherwise the loopback `/healthz` of the configured `PORT`.
pub fn healthcheck_url(url: Option<&str>, port_env: Option<&str>) -> String {
    if let Some(url) = url {
        return url.to_string();
    }
    let port = port_env
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|port| *port > 0)
        .unwrap_or(4000);
    format!("http://127.0.0.1:{port}/healthz")
}

/// `fetch(url).then(r => r.ok)`, without proxies and with a short timeout.
pub async fn healthcheck(url: &str, timeout: Duration) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(timeout)
        .build()
        .map_err(|err| err.to_string())?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|err| err.to_string())?;
    if response.status().is_success() {
        Ok(())
    } else {
        Err(format!("{url} answered {}", response.status()))
    }
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(WORKER_STACK_SIZE)
        .build()
        .map_err(|err| format!("could not start the async runtime: {err}"))
}

fn serve_command() -> Result<(), String> {
    let repo_root = paths::find_repo_root();
    let mut env = config::env_from_process();
    config::load_dotenv_files(&mut env, &[repo_root.join(".env").as_path()]);
    let config = config::load_config(&env).map_err(|err| err.to_string())?;
    logging::init(&config.log_level, &config.node_env);
    runtime()?.block_on(server::run(config, repo_root))
}

fn healthcheck_command(url: Option<&str>) -> Result<(), String> {
    let port = std::env::var("PORT").ok();
    let url = healthcheck_url(url, port.as_deref());
    runtime()?.block_on(healthcheck(&url, HEALTHCHECK_TIMEOUT))
}

/// Runs the binary; returns the process exit code.
pub fn main_with(args: &[String]) -> i32 {
    let command = match parse(args) {
        Ok(command) => command,
        Err(message) => {
            eprintln!("{message}\n\n{USAGE}");
            return 2;
        }
    };
    let result = match command {
        Command::Help => {
            print!("{USAGE}");
            return 0;
        }
        Command::Serve => serve_command(),
        Command::Healthcheck { url } => healthcheck_command(url.as_deref()),
        Command::BackupDb => {
            return backup_db::run(&config::env_from_process());
        }
    };
    match result {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("{message}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn no_arguments_serves() {
        assert_eq!(parse(&args(&[])), Ok(Command::Serve));
        assert_eq!(parse(&args(&["serve"])), Ok(Command::Serve));
    }

    #[test]
    fn subcommands_parse() {
        assert_eq!(parse(&args(&["backup-db"])), Ok(Command::BackupDb));
        assert_eq!(parse(&args(&["--help"])), Ok(Command::Help));
        assert_eq!(
            parse(&args(&["healthcheck"])),
            Ok(Command::Healthcheck { url: None })
        );
        assert_eq!(
            parse(&args(&["healthcheck", "--url", "http://x/y"])),
            Ok(Command::Healthcheck {
                url: Some("http://x/y".into())
            })
        );
        assert_eq!(
            parse(&args(&["healthcheck", "--url=http://x/y"])),
            Ok(Command::Healthcheck {
                url: Some("http://x/y".into())
            })
        );
    }

    #[test]
    fn bad_arguments_are_rejected() {
        assert!(parse(&args(&["nope"])).is_err());
        assert!(parse(&args(&["serve", "extra"])).is_err());
        assert!(parse(&args(&["backup-db", "extra"])).is_err());
        assert!(parse(&args(&["healthcheck", "--url"])).is_err());
        assert!(parse(&args(&["healthcheck", "extra"])).is_err());
    }

    #[test]
    fn healthcheck_url_defaults_to_the_configured_port() {
        assert_eq!(healthcheck_url(None, None), "http://127.0.0.1:4000/healthz");
        assert_eq!(
            healthcheck_url(None, Some("4123")),
            "http://127.0.0.1:4123/healthz"
        );
        assert_eq!(
            healthcheck_url(None, Some("nope")),
            "http://127.0.0.1:4000/healthz"
        );
        assert_eq!(
            healthcheck_url(None, Some("0")),
            "http://127.0.0.1:4000/healthz"
        );
        assert_eq!(healthcheck_url(Some("http://h/z"), Some("1")), "http://h/z");
    }
}
