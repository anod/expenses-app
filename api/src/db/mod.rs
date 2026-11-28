//! SQLite state: the connection/migration runner and the `StateRepo` port.

pub mod open;
pub mod repo;

pub use open::{apply_migrations, open_db, open_memory};
pub use repo::StateRepo;
