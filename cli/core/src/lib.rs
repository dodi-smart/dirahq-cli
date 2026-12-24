//! `dira-core` — the capture engine shared by the daemon and CLI.
//!
//! - [`model`]: the normalized event model (the source of truth).
//! - [`accounting`]: de-duplicated, idle-trimmed human-time math (property-tested).
//! - [`report`]: on-demand local reports computed from the event log.
//! - [`store`]: the append-only SQLite store.
//! - [`project`]: working-dir → canonical repo + identity resolution.
//! - [`otel`]: reducing, comparing and forwarding harness telemetry.
//! - [`config`]: layered configuration.

/// Whether build-release.yml built this binary. Every other build, whatever
/// directory it runs from, is a development build: the updater never replaces an
/// install from one (D-0004, DIRASH-0072). A path check alone misses a custom
/// `CARGO_TARGET_DIR`.
pub const RELEASE_BUILD: bool = option_env!("DIRA_RELEASE_BUILD").is_some();

pub mod accounting;
pub mod analytics;
pub mod config;
pub mod env;
pub mod httpclient;
pub mod identity;
pub mod instance;
pub mod loop_recipe;
pub mod model;
pub mod orchestration;
pub mod otel;
pub mod pricing;
pub mod process;
pub mod project;
pub mod protocol;
pub mod report;
pub mod runs;
pub mod runtime;
pub mod signing;
pub mod stats;
pub mod store;
pub mod stored_at;
pub mod sync;
pub mod tokens;
pub mod zavet;
pub mod zavet_specs;

pub use config::Config;
pub use model::{EventKind, RawEvent};
pub use store::Store;

/// Errors surfaced by the core engine.
///
/// The `sqlx`/`migrate` variants are boxed: those error types are large, and
/// keeping them inline would bloat every `Result<_, Error>` in the crate
/// (clippy::result_large_err).
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("database error: {0}")]
    Sqlx(Box<sqlx::Error>),
    #[error("migration error: {0}")]
    Migrate(Box<sqlx::migrate::MigrateError>),
    #[error(
        "{db} was last written by a newer dira/dirad (it records schema migration {version}, \
         which this binary does not know). Refusing to run against a newer schema. \
         Update this binary (`dira update`), or restore the version that wrote the database \
         (`dira update --version <that version>`)."
    )]
    SchemaNewer { version: i64, db: String },
    /// A store file 1.0 did not write (DIRASH-0080). It was not touched.
    #[error(
        "{db} was created by dira 0.x. dira 1.0 starts a new store and never touches that file. \
         Move it somewhere else with its -wal and -shm files, then run `dira daemon restart` (or \
         `dira daemon start` if none is running). The new store needs `dira login` again, \
         and `dira init opencode` if you use OpenCode. To keep using the old history, stay on \
         dira 0.15."
    )]
    PreV1Store { db: String },
    /// The main file is gone and a sidecar is not (DIRASH-0080).
    #[error(
        "{db} is gone, but its -wal or -shm file is still there. Those belong to the store that \
         was moved. Move them away too, then run `dira daemon restart` (or `dira daemon start` if \
         none is running)."
    )]
    OrphanedStoreFiles { db: String },
    #[error("time formatting error: {0}")]
    Time(String),
    #[error("time parse error: {0}")]
    Parse(String),
    #[error("decode error: {0}")]
    Decode(String),
    #[error("config error: {0}")]
    Config(String),
    #[error("crypto error: {0}")]
    Crypto(String),
}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        Error::Sqlx(Box::new(e))
    }
}

impl From<sqlx::migrate::MigrateError> for Error {
    fn from(e: sqlx::migrate::MigrateError) -> Self {
        Error::Migrate(Box::new(e))
    }
}

impl Error {
    /// Is this a store file dira leaves alone until the user has moved it?
    pub fn is_store_refusal(&self) -> bool {
        matches!(
            self,
            Error::PreV1Store { .. } | Error::OrphanedStoreFiles { .. }
        )
    }

    pub(crate) fn time(e: time::error::Format) -> Self {
        Error::Time(e.to_string())
    }
}
