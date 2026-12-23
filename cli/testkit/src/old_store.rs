//! A dira 0.15.0 store on disk, and the proof that nobody touched it
//! (DIRASH-0080).

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{ConnectOptions, SqliteConnection};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::SystemTime;

/// Build the store at `db`. Until the returned connection is dropped, the files
/// are what a killed daemon leaves: one empty page in `db` and everything in
/// its WAL.
pub async fn create_old_store(db: &Path) -> SqliteConnection {
    let mut conn = SqliteConnectOptions::new()
        .filename(db)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .connect()
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../testdata/store-0.15.0.sql"))
        .execute(&mut conn)
        .await
        .unwrap();
    conn
}

/// File name to bytes and modification time.
pub type StoreFiles = BTreeMap<String, (Vec<u8>, SystemTime)>;

/// `db` and everything beside it named after it: its sidecars, and anything
/// that should not be there.
pub fn store_files(db: &Path) -> StoreFiles {
    let stem = db.file_name().unwrap().to_string_lossy().into_owned();
    std::fs::read_dir(db.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_name().to_string_lossy().starts_with(&stem))
        .map(|e| {
            let modified = e.metadata().unwrap().modified().unwrap();
            let name = e.file_name().to_string_lossy().into_owned();
            (name, (std::fs::read(e.path()).unwrap(), modified))
        })
        .collect()
}
