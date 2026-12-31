//! Sync resets, and the writes that must not undo one (DIRASH-0105).
//!
//! What the cloud acknowledged is kept in `meta`: cursors, the batch chain, noted
//! gaps, chunks set aside. A sender reads it, waits for the cloud, and writes how
//! far it got. A reset can land in between: a resync, a nuke, a new link from
//! another process, a cloud that lost its log. The sender would then write its old
//! place over the reset, and what the reset wanted sent again never would be.
//!
//! So every reset counts itself in `meta`, in the transaction that makes it, and
//! a sender writes only if the count is still the one it started with. Both
//! transactions take the write lock first, so one is entirely before the other,
//! in whichever process they run.

use super::Store;
use crate::sync::knowledge::{
    META_KNOWLEDGE_DECISION_CURSOR, META_KNOWLEDGE_GUARD_CURSOR, META_KNOWLEDGE_LOOP_LINT_PREFIX,
    META_KNOWLEDGE_SPEC_CURSOR, META_KNOWLEDGE_STATS_PREFIX, META_KNOWLEDGE_TRAILER_CURSOR,
};
use crate::sync::{
    gaps::META_SYNC_GAPS, META_ARTIFACTS_CURSOR, META_BATCH_PREV_HASH, META_BATCH_SEQ,
    META_CHAIN_EPOCH, META_CLOUD_WATERMARK, META_LAST_EPOCH, META_MEETING_CURSOR, META_SYNC_CURSOR,
    META_SYNC_QUARANTINE, META_SYNC_RESETS, META_TOKEN_CURSOR,
};
use crate::Error;
use sqlx::{Sqlite, SqliteConnection, Transaction};

/// How many resets the store had seen when a sender began. Read it before
/// anything else the sender reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResetMark(i64);

/// A reset in the making. Nothing of it shows before [`SyncReset::commit`].
pub(crate) struct SyncReset {
    pub(super) tx: Transaction<'static, Sqlite>,
}

async fn get(conn: &mut SqliteConnection, key: &str) -> Result<Option<String>, Error> {
    Ok(sqlx::query_scalar("SELECT value FROM meta WHERE key = ?1")
        .bind(key)
        .fetch_optional(conn)
        .await?)
}

async fn set(conn: &mut SqliteConnection, key: &str, value: &str) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(conn)
    .await?;
    Ok(())
}

async fn number(conn: &mut SqliteConnection, key: &str) -> Result<i64, Error> {
    let value = get(conn, key).await?;
    Ok(value.and_then(|v| v.parse().ok()).unwrap_or(0))
}

impl Store {
    pub async fn reset_mark(&self) -> Result<ResetMark, Error> {
        let mut conn = self.pool.acquire().await?;
        Ok(ResetMark(number(&mut conn, META_SYNC_RESETS).await?))
    }

    /// A transaction for what a sender learned since `mark`, or `None` when a
    /// reset came in between and none of it holds any more.
    pub(super) async fn begin_since(
        &self,
        mark: ResetMark,
    ) -> Result<Option<Transaction<'static, Sqlite>>, Error> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = ResetMark(number(&mut tx, META_SYNC_RESETS).await?);
        Ok((now == mark).then_some(tx))
    }

    /// [`Store::meta_set_many`], unless there was a reset since `mark`. `false`
    /// says there was one, and nothing is written.
    #[must_use = "`false` means that nothing was written"]
    pub async fn meta_set_since(
        &self,
        mark: ResetMark,
        pairs: &[(&str, &str)],
    ) -> Result<bool, Error> {
        let Some(mut tx) = self.begin_since(mark).await? else {
            return Ok(false);
        };
        for (key, value) in pairs {
            set(&mut tx, key, value).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Start a reset. It counts itself, so no reset can forget to.
    pub(crate) async fn begin_reset(&self) -> Result<SyncReset, Error> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let count = number(&mut tx, META_SYNC_RESETS).await? + 1;
        set(&mut tx, META_SYNC_RESETS, &count.to_string()).await?;
        Ok(SyncReset { tx })
    }
}

impl SyncReset {
    pub(crate) async fn get(&mut self, key: &str) -> Result<Option<String>, Error> {
        Ok(get(&mut self.tx, key).await?.filter(|v| !v.is_empty()))
    }

    pub(crate) async fn set(&mut self, key: &str, value: &str) -> Result<(), Error> {
        set(&mut self.tx, key, value).await
    }

    /// Everything the cloud acknowledged is owed again. The only list of it. The
    /// batch chain is not in it: see [`Self::restart_chain`].
    pub(crate) async fn forget_acknowledgements(&mut self) -> Result<(), Error> {
        for (key, blank) in [
            (META_SYNC_CURSOR, ""),
            (META_ARTIFACTS_CURSOR, ""),
            (META_TOKEN_CURSOR, ""),
            (META_MEETING_CURSOR, "0"),
            (META_CLOUD_WATERMARK, ""),
            (META_LAST_EPOCH, ""),
            // Everything goes out again, what was missing or refused included.
            (META_SYNC_GAPS, ""),
            (META_SYNC_QUARANTINE, ""),
            (META_KNOWLEDGE_DECISION_CURSOR, ""),
            (META_KNOWLEDGE_SPEC_CURSOR, ""),
            (META_KNOWLEDGE_TRAILER_CURSOR, ""),
            (META_KNOWLEDGE_GUARD_CURSOR, ""),
        ] {
            self.set(key, blank).await?;
        }
        // Per-repo snapshots: acknowledged loop lints (DIRASH-0070), and when the
        // coverage counts were last sent.
        for prefix in [META_KNOWLEDGE_LOOP_LINT_PREFIX, META_KNOWLEDGE_STATS_PREFIX] {
            sqlx::query("DELETE FROM meta WHERE substr(key, 1, length(?1)) = ?1")
                .bind(prefix)
                .execute(&mut *self.tx)
                .await?;
        }
        Ok(())
    }

    /// Start a new batch-chain epoch at seq 0 (DIRASH-0052). The cloud keys a
    /// chain by device and epoch, so seq 0 again in the old epoch would collide
    /// with batches it holds.
    pub(crate) async fn restart_chain(&mut self) -> Result<(), Error> {
        let epoch = number(&mut self.tx, META_CHAIN_EPOCH).await? + 1;
        self.set(META_CHAIN_EPOCH, &epoch.to_string()).await?;
        self.set(META_BATCH_SEQ, "").await?;
        self.set(META_BATCH_PREV_HASH, "").await
    }

    pub(crate) async fn commit(self) -> Result<(), Error> {
        Ok(self.tx.commit().await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{identity, sync};

    /// Every way to reset counts itself, also when it comes from another process.
    #[tokio::test]
    async fn nothing_learned_before_a_reset_is_written_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dira.db");
        let daemon = Store::open(&path).await.unwrap();
        let cli = Store::open(&path).await.unwrap();
        for reset in ["link", "resync", "rewind", "new log", "relink", "nuke"] {
            let mark = daemon.reset_mark().await.unwrap();
            let ack = [(META_SYNC_CURSOR, "old"), (META_BATCH_SEQ, "7")];
            assert!(daemon.meta_set_since(mark, &ack).await.unwrap(), "{reset}");
            match reset {
                "link" => identity::bind_device(&cli, "d1", "g1").await.unwrap(),
                "relink" => identity::bind_device(&cli, "d2", "g2").await.unwrap(),
                "resync" => sync::forget_acknowledgements(&cli).await.unwrap(),
                "rewind" => sync::rewind_events(&cli, "01A").await.unwrap(),
                "new log" => sync::start_over(&cli, "e2").await.unwrap(),
                _ => {
                    cli.nuke().await.unwrap();
                }
            }
            let late = [(META_SYNC_CURSOR, "late"), (META_BATCH_SEQ, "8")];
            assert!(!daemon.meta_set_since(mark, &late).await.unwrap());
            for key in [META_SYNC_CURSOR, META_BATCH_SEQ] {
                let value = daemon.meta_get(key).await.unwrap().unwrap();
                assert!(!["late", "8"].contains(&value.as_str()), "{reset}: {key}");
            }
            let mark = daemon.reset_mark().await.unwrap();
            assert!(daemon.meta_set_since(mark, &[]).await.unwrap(), "{reset}");
        }
    }

    /// A wiped store has no chunk set aside and no gap to warn about.
    #[tokio::test]
    async fn a_nuke_forgets_all_a_resync_forgets() {
        let store = Store::open_in_memory().await.unwrap();
        for key in [META_SYNC_QUARANTINE, META_SYNC_GAPS] {
            store.meta_set(key, "[{}]").await.unwrap();
        }
        store.nuke().await.unwrap();
        for key in [META_SYNC_QUARANTINE, META_SYNC_GAPS] {
            assert_eq!(store.meta_get(key).await.unwrap().as_deref(), Some(""));
        }
    }
}
