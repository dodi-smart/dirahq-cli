//! Tell a dira 1.0 store from a 0.x one before anything opens it (DIRASH-0080).
//!
//! 1.0 starts a new store and never upgrades an old file, so an old file must
//! be refused untouched. Opening it with SQLite is already too late: a writable
//! open changes the file, a read-only open of a WAL database creates sidecars,
//! and an `immutable` open ignores the WAL, which is where a daemon that never
//! checkpointed keeps everything. So this reads the bytes itself: the database
//! header, and page 1 as the WAL last committed it.
//!
//! The mark is SQLite's `application_id` header field. [`super::Store::open`]
//! sets it on an empty database before the first table exists, so a file with
//! tables and no mark was not written by 1.0. 0.x never set it.

use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

/// `PRAGMA application_id` of a dira 1.0 store: "dira" in ASCII.
pub(super) const APPLICATION_ID: u32 = u32::from_be_bytes(*b"dira");

/// What the file at the store path is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StoreFile {
    /// Nothing there yet, or a database with no tables: free to initialize.
    Fresh,
    /// A 1.0 store (or a file SQLite itself will reject).
    Current,
    /// Has content 1.0 did not write.
    PreV1,
    /// No main file, but a WAL or its index: a store was moved in part. SQLite
    /// would delete that WAL, and a store created here would lose its own
    /// sidecars when the rest is moved.
    Orphaned,
}

const DB_HEADER: usize = 100;
/// The database header plus the start of page 1's b-tree header.
const PAGE1_PREFIX: usize = DB_HEADER + 8;
const WAL_HEADER: usize = 32;
const FRAME_HEADER: usize = 24;

/// Classify the store at `path` without changing a byte on disk.
pub(super) fn classify(path: &Path) -> std::io::Result<StoreFile> {
    let wal = super::with_suffix(path, "-wal");
    let Some(page1) = read_prefix(path)? else {
        let orphaned = wal.exists() || super::with_suffix(path, "-shm").exists();
        return Ok(if orphaned {
            StoreFile::Orphaned
        } else {
            StoreFile::Fresh
        });
    };
    if page1.len() >= 16 && !page1.starts_with(b"SQLite format 3\0") {
        return Ok(StoreFile::Current); // not SQLite: its own open will say so
    }
    match classify_page1(&page1) {
        StoreFile::Fresh => {}
        known => return Ok(known),
    }
    // The main file says nothing yet. The WAL may still hold the whole store.
    match wal_page1(&wal)? {
        Wal::Empty => Ok(StoreFile::Fresh),
        Wal::Page1(p) => Ok(classify_page1(&p)),
        // Frames, but none for page 1. Beside a real (still empty) database
        // that is a store being created. Beside a zero-byte one it is another
        // database's WAL, which SQLite would delete on open.
        Wal::NoPage1 if page1.len() >= PAGE1_PREFIX => Ok(StoreFile::Fresh),
        Wal::NoPage1 => Ok(StoreFile::PreV1),
    }
}

fn classify_page1(p: &[u8]) -> StoreFile {
    if p.len() < PAGE1_PREFIX {
        return StoreFile::Fresh;
    }
    if u32::from_be_bytes([p[68], p[69], p[70], p[71]]) == APPLICATION_ID {
        return StoreFile::Current;
    }
    // Page 1 is the root of the schema table. A leaf (0x0d) with no cells means
    // no table was ever created.
    let cells = u16::from_be_bytes([p[DB_HEADER + 3], p[DB_HEADER + 4]]);
    if p[DB_HEADER] == 0x0d && cells == 0 {
        StoreFile::Fresh
    } else {
        StoreFile::PreV1
    }
}

/// The first [`PAGE1_PREFIX`] bytes of `path`, fewer if it is shorter, `None`
/// if it does not exist.
fn read_prefix(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut buf = Vec::with_capacity(PAGE1_PREFIX);
    f.take(PAGE1_PREFIX as u64).read_to_end(&mut buf)?;
    Ok(Some(buf))
}

enum Wal {
    /// Missing, or holding no committed frame.
    Empty,
    /// The start of page 1 as of the last commit.
    Page1(Vec<u8>),
    NoPage1,
}

/// Walk the WAL's frames (<https://sqlite.org/fileformat2.html#walformat>).
/// Frames whose salt differs from the header's are leftovers from before a
/// reset, and frames after the last commit were never applied.
fn wal_page1(path: &Path) -> std::io::Result<Wal> {
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Wal::Empty),
        Err(e) => return Err(e),
    };
    let mut head = [0u8; WAL_HEADER];
    if !read_full(&mut f, &mut head)? {
        return Ok(Wal::Empty);
    }
    let be = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    let page_size = u64::from(be(&head[8..12]));
    let salt = &head[16..24];
    let (mut committed, mut pending, mut any): (Option<Vec<u8>>, Option<Vec<u8>>, bool) =
        (None, None, false);
    let mut at = WAL_HEADER as u64;
    let mut frame = [0u8; FRAME_HEADER];
    loop {
        f.seek(SeekFrom::Start(at))?;
        if !read_full(&mut f, &mut frame)? || &frame[8..16] != salt {
            break;
        }
        if be(&frame[0..4]) == 1 {
            let mut page = vec![0u8; PAGE1_PREFIX];
            if !read_full(&mut f, &mut page)? {
                break;
            }
            pending = Some(page);
        }
        // A non-zero database size marks a commit frame.
        if be(&frame[4..8]) != 0 {
            any = true;
            committed = pending.take().or(committed);
            // Once ours, always ours: nothing removes the mark.
            if committed
                .as_deref()
                .is_some_and(|p| classify_page1(p) == StoreFile::Current)
            {
                break;
            }
        }
        at += FRAME_HEADER as u64 + page_size;
    }
    Ok(match (committed, any) {
        (Some(p), _) => Wal::Page1(p),
        (None, true) => Wal::NoPage1,
        (None, false) => Wal::Empty,
    })
}

/// `read_exact` that reports a short file as `false`.
fn read_full(f: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<bool> {
    match f.read_exact(buf) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Error, Store};
    use dira_testkit::store_files;
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
    use sqlx::Connection;
    use sqlx::SqlitePool;
    use std::path::PathBuf;

    async fn wal_pool(path: &Path) -> SqlitePool {
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal),
            )
            .await
            .unwrap()
    }

    /// Copy a database and its sidecars as they are on disk right now, which is
    /// what a killed daemon leaves.
    fn copy_live(from: &Path, to_dir: &Path) -> PathBuf {
        std::fs::create_dir_all(to_dir).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let src = super::super::with_suffix(from, suffix);
            if src.exists() {
                std::fs::copy(&src, to_dir.join(src.file_name().unwrap())).unwrap();
            }
        }
        to_dir.join(from.file_name().unwrap())
    }

    /// A dira 0.15.0 store in each state its daemon can leave it in.
    async fn old_stores(dir: &Path) -> Vec<(&'static str, PathBuf)> {
        let live = dir.join("live/dira.db");
        std::fs::create_dir_all(live.parent().unwrap()).unwrap();
        let mut old = dira_testkit::create_old_store(&live).await;
        // Killed before its first checkpoint: the main file is one empty page
        // and the WAL holds everything.
        let unsynced = copy_live(&live, &dir.join("wal-only"));
        assert_eq!(std::fs::metadata(&unsynced).unwrap().len(), 4096);

        let checkpoint = "PRAGMA wal_checkpoint(TRUNCATE)";
        sqlx::query(checkpoint).execute(&mut old).await.unwrap();
        sqlx::query("INSERT INTO meta (key, value) VALUES ('later', '1')")
            .execute(&mut old)
            .await
            .unwrap();
        let both = copy_live(&live, &dir.join("main-and-wal"));

        sqlx::query(checkpoint).execute(&mut old).await.unwrap();
        old.close().await.unwrap();
        let clean = copy_live(&live, &dir.join("clean-stop"));

        // The user moved the main file and left the rest.
        let orphan = copy_live(&unsynced, &dir.join("orphan-wal"));
        std::fs::remove_file(&orphan).unwrap();
        // Or everything but the index, which says nothing about its store.
        let index = copy_live(&unsynced, &dir.join("orphan-shm"));
        std::fs::remove_file(&index).unwrap();
        std::fs::remove_file(super::super::with_suffix(&index, "-wal")).unwrap();

        vec![
            ("wal-only", unsynced),
            ("main-and-wal", both),
            ("clean-stop", clean),
            ("orphan-wal", orphan),
            ("orphan-shm", index),
        ]
    }

    /// The promise of DIRASH-0080: a refused 0.x store is byte-identical
    /// afterwards, sidecars included, and nothing is added beside it.
    #[tokio::test]
    async fn a_0_15_store_is_refused_and_left_byte_identical() {
        let tmp = tempfile::tempdir().unwrap();
        for (state, db) in old_stores(tmp.path()).await {
            let before = store_files(&db);
            for attempt in [
                Store::open(&db).await.err(),
                Store::open_readonly(&db).await.err(),
                Store::check_compatible(&db).err(),
            ] {
                let err = attempt.unwrap_or_else(|| panic!("{state}: must be refused"));
                assert!(err.is_store_refusal(), "{state}: {err:?}");
                let orphaned = matches!(err, Error::OrphanedStoreFiles { .. });
                assert_eq!(orphaned, state.starts_with("orphan"), "{state}: {err:?}");
                let msg = err.to_string();
                assert!(msg.contains(&db.display().to_string()), "{state}: {msg}");
                assert!(orphaned || msg.contains("dira 0.x"), "{state}: {msg}");
                assert!(msg.contains("Move"), "names the manual step: {msg}");
                assert!(!msg.contains("dira update"), "wrong advice: {msg}");
            }
            assert!(store_files(&db) == before, "{state}: the files changed");
        }
    }

    /// Our own store is never mistaken for an old one, whichever half of it the
    /// WAL holds, and neither is one whose setup was cut short.
    #[tokio::test]
    async fn a_1_0_store_opens_in_every_state() {
        let tmp = tempfile::tempdir().unwrap();
        let live = tmp.path().join("live/dira.db");
        assert_eq!(classify(&live).unwrap(), StoreFile::Fresh, "nothing there");

        let store = Store::open(&live).await.unwrap();
        store.meta_set("k", "v").await.unwrap();
        let wal_only = copy_live(&live, &tmp.path().join("wal-only"));
        store.wal_checkpoint_truncate().await.unwrap();
        store.vacuum().await.unwrap();
        store.wal_checkpoint_truncate().await.unwrap();
        let checkpointed = copy_live(&live, &tmp.path().join("checkpointed"));
        for db in [&live, &wal_only, &checkpointed] {
            assert_eq!(classify(db).unwrap(), StoreFile::Current, "{db:?}");
        }
        for db in [&wal_only, &checkpointed] {
            let again = Store::open(db).await.unwrap();
            assert_eq!(again.meta_get("k").await.unwrap().as_deref(), Some("v"));
        }

        let empty = tmp.path().join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(classify(&empty).unwrap(), StoreFile::Fresh, "zero bytes");
        let no_tables = tmp.path().join("no-tables.db");
        wal_pool(&no_tables).await.close().await;
        assert_eq!(classify(&no_tables).unwrap(), StoreFile::Fresh);
        Store::open(&no_tables).await.unwrap();
        assert_eq!(classify(&no_tables).unwrap(), StoreFile::Current);
    }

    /// Only committed frames of the current WAL count: a stale tail from before
    /// a reset, a torn frame and an uncommitted one do not.
    #[test]
    fn the_wal_walk_reads_only_what_was_committed() {
        let tmp = tempfile::tempdir().unwrap();
        let wal = tmp.path().join("x.db-wal");
        let page = |app: u32| {
            let mut p = vec![0u8; 512];
            p[68..72].copy_from_slice(&app.to_be_bytes());
            p[DB_HEADER] = 0x05;
            p
        };
        let head = |salt: u8| {
            let mut h = vec![0u8; WAL_HEADER];
            h[8..12].copy_from_slice(&512u32.to_be_bytes());
            h[16..24].fill(salt);
            h
        };
        let frame = |pgno: u32, commit: u32, salt: u8, page: &[u8]| {
            let mut f = Vec::new();
            f.extend(pgno.to_be_bytes());
            f.extend(commit.to_be_bytes());
            f.extend([salt; 8]);
            f.extend([0u8; 8]);
            f.extend(page);
            f
        };
        let app_of = |bytes: Vec<u8>| {
            std::fs::write(&wal, bytes).unwrap();
            match wal_page1(&wal).unwrap() {
                Wal::Page1(p) => Some(u32::from_be_bytes([p[68], p[69], p[70], p[71]])),
                Wal::NoPage1 => Some(u32::MAX),
                Wal::Empty => None,
            }
        };
        assert_eq!(app_of(vec![]), None);
        assert_eq!(app_of(head(1)), None);
        let committed = [head(1), frame(1, 0, 1, &page(7)), frame(2, 2, 1, &page(0))].concat();
        assert_eq!(app_of(committed.clone()), Some(7));
        let uncommitted = [committed.clone(), frame(1, 0, 1, &page(8))].concat();
        assert_eq!(app_of(uncommitted), Some(7));
        let stale = [committed.clone(), frame(1, 1, 9, &page(8))].concat();
        assert_eq!(app_of(stale), Some(7));
        let torn = [committed, frame(1, 1, 1, &page(8))[..60].to_vec()].concat();
        assert_eq!(app_of(torn), Some(7));
        assert_eq!(
            app_of([head(1), frame(3, 3, 1, &page(0))].concat()),
            Some(u32::MAX)
        );
    }
}
