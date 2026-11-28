//! `scripts/backup-db.ts`: an online backup of the SQLite database plus retention pruning.
//!
//! Safe to run while the API is serving: the source is opened read-only and copied through
//! SQLite's online backup API, exactly like `better-sqlite3`'s `db.backup()`.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags};

use crate::{paths, zod};

const DEFAULT_DB_PATH: &str = "/data/expenses.db";
const DEFAULT_RETENTION: f64 = 14.0;
/// `better-sqlite3` waits up to five seconds for a locked database.
const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);
const BACKUP_PREFIX: &str = "expenses-";
const BACKUP_SUFFIX: &str = ".db";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub db_path: String,
    pub backup_dir: String,
    /// How many backups survive pruning (at least one).
    pub retention: usize,
}

/// `DB_PATH`, `BACKUP_DIR` and `BACKUP_RETENTION` with the Node defaults.
///
/// `Number(BACKUP_RETENTION)` is NaN for text that is not a number, and `slice(NaN)` then deletes
/// every backup including the one just written. That is a trap rather than a contract, so a
/// non-numeric `BACKUP_RETENTION` is refused before anything is written.
pub fn settings_from_env(env: &HashMap<String, String>) -> Result<Settings, String> {
    let db_path = env
        .get("DB_PATH")
        .cloned()
        .unwrap_or_else(|| DEFAULT_DB_PATH.to_string());
    let retention = match env.get("BACKUP_RETENTION") {
        Some(raw) => {
            let number = zod::string_to_number(raw);
            if number.is_nan() {
                return Err(format!("BACKUP_RETENTION is not a number: {raw}"));
            }
            number
        }
        None => DEFAULT_RETENTION,
    };
    let retention = retention.max(1.0);
    let retention = if retention.is_infinite() {
        usize::MAX
    } else {
        retention.trunc() as usize
    };
    let backup_dir = match env.get("BACKUP_DIR") {
        Some(dir) => dir.clone(),
        None => paths::resolve(&paths::dirname(Path::new(&db_path)), "backups")
            .to_string_lossy()
            .into_owned(),
    };
    Ok(Settings {
        db_path,
        backup_dir,
        retention,
    })
}

/// `YYYY-MM-DDTHH-mm-ssZ` in UTC.
pub fn timestamp(now: DateTime<Utc>) -> String {
    now.format("%Y-%m-%dT%H-%M-%SZ").to_string()
}

/// `/^expenses-.*\.db$/`; `.` does not match line terminators.
fn is_backup_name(name: &str) -> bool {
    name.starts_with(BACKUP_PREFIX)
        && name.ends_with(BACKUP_SUFFIX)
        && !name.contains(['\n', '\r', '\u{2028}', '\u{2029}'])
}

/// Writes one backup, then prunes; every progress line goes through `log`.
pub fn backup_once(
    settings: &Settings,
    now: DateTime<Utc>,
    log: &mut dyn FnMut(String),
) -> Result<(), String> {
    let backup_dir = Path::new(&settings.backup_dir);
    fs::create_dir_all(backup_dir)
        .map_err(|err| format!("could not create {}: {err}", settings.backup_dir))?;
    let out = paths::resolve(
        backup_dir,
        &format!("{BACKUP_PREFIX}{}{BACKUP_SUFFIX}", timestamp(now)),
    );

    {
        let source = Connection::open_with_flags(
            &settings.db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|err| format!("could not open {}: {err}", settings.db_path))?;
        source
            .busy_timeout(BUSY_TIMEOUT)
            .map_err(|e| e.to_string())?;
        let mut target = Connection::open(&out)
            .map_err(|err| format!("could not create {}: {err}", out.display()))?;
        let backup = Backup::new(&source, &mut target).map_err(|e| e.to_string())?;
        backup
            .run_to_completion(100, Duration::from_millis(0), None)
            .map_err(|e| format!("backup of {} failed: {e}", settings.db_path))?;
    }

    let size = fs::metadata(&out).map_err(|e| e.to_string())?.len();
    log(format!("backup: wrote {} ({size} bytes)", out.display()));

    // `readdirSync` is name-sorted (libuv's scandir); the mtime sort is stable.
    let mut names: Vec<String> = fs::read_dir(backup_dir)
        .map_err(|e| e.to_string())?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| is_backup_name(name))
        .collect();
    names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    let mut existing: Vec<(String, SystemTime)> = Vec::with_capacity(names.len());
    for name in names {
        let modified = fs::metadata(backup_dir.join(&name))
            .and_then(|meta| meta.modified())
            .map_err(|e| e.to_string())?;
        existing.push((name, modified));
    }
    existing.sort_by(|a, b| b.1.cmp(&a.1));

    let mut deleted = 0usize;
    for (name, _) in existing.iter().skip(settings.retention) {
        fs::remove_file(backup_dir.join(name)).map_err(|e| e.to_string())?;
        log(format!("backup: pruned {name}"));
        deleted += 1;
    }
    log(format!(
        "backup: kept {} of {} files",
        existing.len() - deleted,
        existing.len()
    ));
    Ok(())
}

/// The `backup-db` subcommand; returns the process exit code.
pub fn run(env: &HashMap<String, String>) -> i32 {
    let result = settings_from_env(env)
        .and_then(|settings| backup_once(&settings, Utc::now(), &mut |line| println!("{line}")));
    match result {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("backup failed: {message}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn seed_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);
             INSERT INTO t (v) VALUES ('alpha'), ('beta');",
        )
        .unwrap();
    }

    fn collect(settings: &Settings, at: DateTime<Utc>) -> Result<Vec<String>, String> {
        let mut lines = Vec::new();
        backup_once(settings, at, &mut |line| lines.push(line))?;
        Ok(lines)
    }

    #[test]
    fn defaults_match_the_node_script() {
        let settings = settings_from_env(&env(&[])).unwrap();
        assert_eq!(settings.db_path, "/data/expenses.db");
        assert_eq!(settings.backup_dir, "/data/backups");
        assert_eq!(settings.retention, 14);
    }

    #[test]
    fn backup_dir_follows_the_database_directory() {
        let settings = settings_from_env(&env(&[("DB_PATH", "/var/lib/x/state.db")])).unwrap();
        assert_eq!(settings.backup_dir, "/var/lib/x/backups");
        let settings = settings_from_env(&env(&[
            ("DB_PATH", "/var/lib/x/state.db"),
            ("BACKUP_DIR", "/mnt/b"),
        ]))
        .unwrap();
        assert_eq!(settings.backup_dir, "/mnt/b");
    }

    #[test]
    fn retention_follows_number_semantics() {
        let retention = |raw: &str| {
            settings_from_env(&env(&[("BACKUP_RETENTION", raw)])).map(|settings| settings.retention)
        };
        assert_eq!(retention("3"), Ok(3));
        assert_eq!(retention(" 5 "), Ok(5));
        assert_eq!(retention("2.9"), Ok(2));
        assert_eq!(retention("0"), Ok(1));
        assert_eq!(retention("-4"), Ok(1));
        assert_eq!(retention(""), Ok(1));
        assert_eq!(retention("Infinity"), Ok(usize::MAX));
        assert!(retention("many").is_err());
    }

    #[test]
    fn timestamps_are_utc_and_filename_safe() {
        let at = Utc.with_ymd_and_hms(2026, 3, 7, 4, 5, 9).unwrap();
        assert_eq!(timestamp(at), "2026-03-07T04-05-09Z");
    }

    #[test]
    fn only_expense_backups_are_candidates() {
        assert!(is_backup_name("expenses-2026-03-07T04-05-09Z.db"));
        assert!(is_backup_name("expenses-.db"));
        assert!(!is_backup_name("expenses.db"));
        assert!(!is_backup_name("expenses-2026.db.tmp"));
        assert!(!is_backup_name("other-2026.db"));
        assert!(!is_backup_name("expenses-a\nb.db"));
    }

    #[test]
    fn writes_a_readable_copy_and_logs_like_node() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("expenses.db");
        seed_db(&db);
        let backups = dir.path().join("backups");
        let settings = Settings {
            db_path: db.to_string_lossy().into_owned(),
            backup_dir: backups.to_string_lossy().into_owned(),
            retention: 14,
        };
        let at = Utc.with_ymd_and_hms(2026, 3, 7, 4, 5, 9).unwrap();
        let lines = collect(&settings, at).unwrap();

        let out = backups.join("expenses-2026-03-07T04-05-09Z.db");
        let size = fs::metadata(&out).unwrap().len();
        assert_eq!(
            lines,
            vec![
                format!("backup: wrote {} ({size} bytes)", out.display()),
                "backup: kept 1 of 1 files".to_string(),
            ]
        );
        let copy = Connection::open_with_flags(&out, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let values: Vec<String> = copy
            .prepare("SELECT v FROM t ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(values, ["alpha", "beta"]);
    }

    #[test]
    fn prunes_the_oldest_by_modification_time() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("expenses.db");
        seed_db(&db);
        let backups = dir.path().join("backups");
        fs::create_dir_all(&backups).unwrap();
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        // Name order is deliberately the reverse of age; unrelated files are never touched.
        for (name, age) in [
            ("expenses-a.db", 30u64),
            ("expenses-b.db", 20),
            ("expenses-c.db", 10),
            ("keep-me.db", 40),
            ("notes.txt", 50),
        ] {
            let path = backups.join(name);
            fs::write(&path, "x").unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(base + Duration::from_secs(age))
                .unwrap();
        }
        let settings = Settings {
            db_path: db.to_string_lossy().into_owned(),
            backup_dir: backups.to_string_lossy().into_owned(),
            retention: 2,
        };
        let at = Utc.with_ymd_and_hms(2026, 3, 7, 4, 5, 9).unwrap();
        let lines = collect(&settings, at).unwrap();
        // The fresh backup is the newest and `a` has the newest seeded mtime, so `b` and `c` go.
        assert_eq!(
            &lines[1..],
            [
                "backup: pruned expenses-b.db".to_string(),
                "backup: pruned expenses-c.db".to_string(),
                "backup: kept 2 of 4 files".to_string(),
            ]
        );
        let mut left: Vec<String> = fs::read_dir(&backups)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "expenses-2026-03-07T04-05-09Z.db",
                "expenses-a.db",
                "keep-me.db",
                "notes.txt"
            ]
        );
    }

    #[test]
    fn a_missing_database_is_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("missing.db");
        let settings = Settings {
            db_path: db.to_string_lossy().into_owned(),
            backup_dir: dir.path().join("backups").to_string_lossy().into_owned(),
            retention: 14,
        };
        let at = Utc.with_ymd_and_hms(2026, 3, 7, 4, 5, 9).unwrap();
        assert!(collect(&settings, at).is_err());
        assert!(!db.exists());
    }
}
