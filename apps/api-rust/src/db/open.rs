//! Opening the database and applying the shared SQL migrations (`openDb.ts`).
//!
//! The migrations are the Node API's files, embedded verbatim at build time, applied in
//! filename order, one transaction each, and recorded in `schema_migrations` exactly like Node
//! does so either server can open a database the other one created.

use crate::clock::{iso_millis, Clock};
use crate::migrations_embedded::MIGRATIONS;
use rusqlite::{params, Connection};
use std::collections::HashSet;
use std::path::Path;

/// Open (creating the parent directory and the file when needed) and migrate the database.
pub fn open_db(path: &Path, clock: &Clock) -> Result<Connection, String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
    }
    let conn = Connection::open(path)
        .map_err(|e| format!("cannot open database {}: {e}", path.display()))?;
    prepare(conn, clock)
}

/// A fresh in-memory database with every migration applied (the demo repository).
pub fn open_memory(clock: &Clock) -> Result<Connection, String> {
    let conn =
        Connection::open_in_memory().map_err(|e| format!("cannot open :memory: database: {e}"))?;
    prepare(conn, clock)
}

fn prepare(mut conn: Connection, clock: &Clock) -> Result<Connection, String> {
    // `PRAGMA journal_mode` answers with a row, so it has to be read.
    conn.query_row("PRAGMA journal_mode = WAL", [], |row| {
        row.get::<_, String>(0)
    })
    .map_err(|e| format!("PRAGMA journal_mode failed: {e}"))?;
    conn.execute_batch("PRAGMA foreign_keys = ON")
        .map_err(|e| format!("PRAGMA foreign_keys failed: {e}"))?;
    apply_migrations(&mut conn, clock).map_err(|e| format!("migration failed: {e}"))?;
    Ok(conn)
}

/// Apply every embedded migration that `schema_migrations` does not list yet.
pub fn apply_migrations(conn: &mut Connection, clock: &Clock) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)",
    )?;
    let applied: HashSet<i64> = {
        let mut stmt = conn.prepare("SELECT version FROM schema_migrations")?;
        let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
        rows.collect::<rusqlite::Result<HashSet<i64>>>()?
    };
    for (version, _name, sql) in MIGRATIONS {
        if applied.contains(version) {
            continue;
        }
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.execute(
            "INSERT INTO schema_migrations(version, applied_at) VALUES (?, ?)",
            params![version, iso_millis((clock)())],
        )?;
        tx.commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::system_clock;

    fn table_names(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    #[test]
    fn applies_every_migration_once() {
        let clock = system_clock();
        let mut conn = open_memory(&clock).unwrap();
        let versions: Vec<i64> = conn
            .prepare("SELECT version FROM schema_migrations ORDER BY version")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(versions, vec![1, 2, 3, 4, 5, 6, 7, 8, 10, 11, 12]);
        assert_eq!(MIGRATIONS.len(), versions.len());
        for expected in [
            "account",
            "credit_card",
            "ledger_entry",
            "recurring_skip",
            "recurring_template",
            "savings_pot",
            "schema_migrations",
            "settings",
        ] {
            assert!(
                table_names(&conn).iter().any(|n| n == expected),
                "missing table {expected}"
            );
        }
        // Re-running is a no-op.
        apply_migrations(&mut conn, &clock).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, versions.len() as i64);
        let applied_at: String = conn
            .query_row(
                "SELECT applied_at FROM schema_migrations WHERE version = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            applied_at.ends_with('Z') && applied_at.len() == 24,
            "{applied_at}"
        );
    }

    #[test]
    fn creates_parent_directories_and_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("deeper").join("expenses.db");
        let clock = system_clock();
        {
            let conn = open_db(&path, &clock).unwrap();
            conn.execute(
                "INSERT INTO account(id, bank_balance, as_of) VALUES (1, 5, '2026-01-01')",
                [],
            )
            .unwrap();
        }
        let conn = open_db(&path, &clock).unwrap();
        let balance: f64 = conn
            .query_row("SELECT bank_balance FROM account", [], |r| r.get(0))
            .unwrap();
        assert_eq!(balance, 5.0);
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let fk: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1);
    }
}
