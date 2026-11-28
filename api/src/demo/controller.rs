//! Runtime-toggleable demo mode (port of `demo/demoController.ts`).
//!
//! - The real repository is backed by the on-disk SQLite database, which is always open.
//! - The demo repository is an in-memory SQLite seeded from `build_demo_state` on every
//!   activation. Edits live in memory only: turning demo mode off discards them and the next
//!   activation starts from a fresh seed.
//! - The active flag survives restarts in a small JSON file next to the database (or at
//!   `DEMO_MODE_FILE`), so no database migration is involved.

use super::seed::{build_demo_state, local_today};
use crate::clock::Clock;
use crate::db::{open_memory, StateRepo};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// A repository shared between request tasks. `rusqlite::Connection` is `Send` but not `Sync`,
/// so every access takes the mutex (and runs off the async executor).
pub type SharedRepo = Arc<Mutex<StateRepo>>;

/// Lock a mutex, carrying on with the data of a task that panicked while holding it.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Inner {
    active: bool,
    demo_repo: Option<SharedRepo>,
}

pub struct DemoController {
    flag_path: PathBuf,
    real_repo: SharedRepo,
    /// IANA zone the seed reads "today" in (Node's process-local zone).
    zone: String,
    clock: Clock,
    inner: Mutex<Inner>,
}

/// Where the flag lives by default: `demo-mode.json` beside the database file.
pub fn default_flag_path(real_db_path: &Path) -> PathBuf {
    real_db_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
        .join("demo-mode.json")
}

impl DemoController {
    /// Creates the flag's directory, reads the persisted flag and, when it is on, seeds the demo
    /// repository straight away.
    pub fn new(
        real_repo: SharedRepo,
        flag_path: PathBuf,
        zone: String,
        clock: Clock,
    ) -> Result<Self, String> {
        if let Some(dir) = flag_path.parent() {
            if !dir.as_os_str().is_empty() && !dir.exists() {
                std::fs::create_dir_all(dir)
                    .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
            }
        }
        let active = read_flag(&flag_path);
        let controller = Self {
            flag_path,
            real_repo,
            zone,
            clock,
            inner: Mutex::new(Inner {
                active,
                demo_repo: None,
            }),
        };
        if active {
            let demo_repo = controller.seed_demo_repo()?;
            lock(&controller.inner).demo_repo = Some(demo_repo);
            tracing::warn!(
                "demo mode is ACTIVE on startup (persisted flag) \u{2014} serving in-memory fake data"
            );
        }
        Ok(controller)
    }

    pub fn is_active(&self) -> bool {
        lock(&self.inner).active
    }

    /// The repository the forecast routes should use right now.
    pub fn repo(&self) -> SharedRepo {
        let inner = lock(&self.inner);
        match (&inner.demo_repo, inner.active) {
            (Some(demo), true) => Arc::clone(demo),
            _ => Arc::clone(&self.real_repo),
        }
    }

    /// Turn demo mode on or off and return the resulting state. A failed seed leaves the mode
    /// unchanged, like the exception it is in Node.
    pub fn set_active(&self, enabled: bool) -> Result<bool, String> {
        let mut inner = lock(&self.inner);
        if enabled == inner.active {
            return Ok(inner.active);
        }
        if enabled {
            inner.demo_repo = Some(self.seed_demo_repo()?);
            tracing::warn!(
                "demo mode ENABLED \u{2014} serving in-memory fake data; real DB is untouched"
            );
        } else {
            inner.demo_repo = None;
            tracing::info!("demo mode DISABLED \u{2014} back to real DB");
        }
        inner.active = enabled;
        self.write_flag(enabled);
        Ok(enabled)
    }

    fn seed_demo_repo(&self) -> Result<SharedRepo, String> {
        let conn = open_memory(&self.clock)?;
        let repo = StateRepo::new(conn, Arc::clone(&self.clock));
        let demo = build_demo_state(local_today((self.clock)(), &self.zone));
        let seed = |result: rusqlite::Result<()>| result.map_err(|e| e.to_string());
        seed(repo.upsert_account(&demo.account))?;
        seed(repo.upsert_settings(&demo.settings))?;
        for card in &demo.cards {
            seed(repo.upsert_card(card))?;
        }
        for pot in &demo.pots {
            seed(repo.upsert_pot(pot))?;
        }
        for template in &demo.recurring {
            seed(repo.upsert_recurring(template))?;
        }
        for entry in &demo.ledger {
            seed(repo.upsert_ledger(entry))?;
        }
        Ok(Arc::new(Mutex::new(repo)))
    }

    fn write_flag(&self, active: bool) {
        let result = if active {
            std::fs::write(&self.flag_path, "{\n  \"enabled\": true\n}")
        } else if self.flag_path.exists() {
            std::fs::remove_file(&self.flag_path)
        } else {
            Ok(())
        };
        if let Err(err) = result {
            tracing::error!(error = %err, "failed to persist demo-mode flag");
        }
    }
}

/// `JSON.parse(readFileSync(path, 'utf8')).enabled === true`; anything unreadable means off.
fn read_flag(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    let parsed = std::fs::read(path)
        .map_err(|e| e.to_string())
        .and_then(|bytes| {
            serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes))
                .map_err(|e| e.to_string())
        });
    match parsed {
        Ok(Value::Null) => {
            tracing::warn!("failed to read demo-mode flag; defaulting to off");
            false
        }
        Ok(value) => value.get("enabled") == Some(&Value::Bool(true)),
        Err(err) => {
            tracing::warn!(error = %err, "failed to read demo-mode flag; defaulting to off");
            false
        }
    }
}
