//! The local store: an append-only SQLite event log plus a small meta table.
//!
//! WAL mode lets the daemon write while the CLI reads concurrently. Reports are
//! computed on demand from the log, plus what compaction kept of events it
//! deleted ([`history`]).

use crate::model::{EventKind, RawEvent, PROBE_LIKE_PATTERN};
use crate::project::CapturedCommit;
use crate::stored_at::{display_at, RawAt, StoredAt};
use crate::sync::{ArtifactRow, TokenRow};
use crate::tokens::TokenTurn;
use crate::zavet::LineageNode;
use crate::Error;
use dira_contract::{Harness, SpecSource};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};
use std::collections::HashMap;
use std::path::Path;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// Handle to the local SQLite store. Cheap to clone (wraps a pool).
#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
}

/// [`EventKind::is_human_signal`] as a SQL list.
macro_rules! human_signal_kinds {
    () => {
        "('user_prompt','permission_decision','manual_start','manual_tick','manual_stop')"
    };
}
use human_signal_kinds;

mod analytics;
mod compat;
mod history;
mod meetings;
mod otel;
pub use history::{agent_seconds, Compacted, HumanSignal, SessionHistory};
pub use meetings::{wire_str, DetectionConfidence, MeetingState, NewMeeting, StoredMeeting};
pub use otel::{OtelCursor, OtelWritten};

impl Store {
    /// Refuse a store file dira 1.0 did not write (DIRASH-0080). Reads a few
    /// bytes, opens nothing with SQLite and changes nothing, so any command can
    /// ask, with or without a running daemon.
    pub fn check_compatible(path: &Path) -> Result<(), Error> {
        Self::classify(path).map(|_| ())
    }

    fn classify(path: &Path) -> Result<compat::StoreFile, Error> {
        let file = compat::classify(path).map_err(sqlx::Error::Io)?;
        let db = path.display().to_string();
        match file {
            compat::StoreFile::PreV1 => Err(Error::PreV1Store { db }),
            compat::StoreFile::Orphaned => Err(Error::OrphanedStoreFiles { db }),
            usable => Ok(usable),
        }
    }

    /// Open (creating if needed) the store at `path`, enable WAL, and migrate.
    /// A 0.x file is refused first, before anything is created or opened.
    pub async fn open(path: &Path) -> Result<Self, Error> {
        let file = Self::classify(path)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        // Pre-create the db file owner-only (0600) so it never briefly exists
        // world-readable between SQLite's create and our post-connect chmod — it
        // holds the keychain-fallback secret + bearer. Best-effort, unix-only;
        // SQLite then opens the already-restricted file.
        #[cfg(unix)]
        if !path.exists() {
            use std::os::unix::fs::OpenOptionsExt;
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path);
        }
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true);

        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(opts)
            .await?;

        // The db holds the keychain-fallback device secret (see `identity`) and the
        // bearer token, so it must not be world-readable. Tighten to owner-only on
        // unix; a no-op elsewhere. Best-effort (a failure to chmod must not stop the
        // daemon from starting), but we tighten the WAL/SHM sidecars too since they
        // mirror the main file's pages.
        #[cfg(unix)]
        restrict_to_owner_0600(path);

        // Mark the file as a 1.0 store before its first table exists, so a crash
        // half way through setup never leaves one that looks like 0.x.
        if file == compat::StoreFile::Fresh {
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "PRAGMA application_id = {}",
                compat::APPLICATION_ID
            )))
            .execute(&pool)
            .await?;
        }

        // Strict migration validation is deliberate (DIRASH-0035): a database
        // last written by a NEWER binary records migrations this one has never
        // heard of, and running against that schema anyway trades a clean
        // startup refusal for undefined behavior on the billing-critical event
        // log. We keep the refusal but make it actionable — the raw sqlx
        // `VersionMissing` names a bare number and nothing else, and under
        // launchd that cryptic line is all a respawn-looping daemon leaves
        // behind.
        if let Err(e) = sqlx::migrate!("./migrations").run(&pool).await {
            if let sqlx::migrate::MigrateError::VersionMissing(v) = e {
                return Err(Error::SchemaNewer {
                    version: v,
                    db: path.display().to_string(),
                });
            }
            return Err(e.into());
        }
        Ok(Self { pool })
    }

    /// Open `path` read-only, for a probe that must not write anything —
    /// never creates the file, never migrates.
    ///
    /// **Why `immutable(true)`, not just `read_only(true)`.** Opening a
    /// WAL-mode database with `read_only(true)` alone still writes: SQLite
    /// creates the `-wal`/`-shm` sidecar files so it can consult the
    /// wal-index, even though the connection can never write a row. That
    /// still trips a `--print` snapshot comparison (DIRASH-0029 rule 3:
    /// detection never writes). Confirmed empirically on this codebase — a
    /// bare `read_only(true)` open of a freshly-migrated WAL db left
    /// `-wal`/`-shm` behind; `read_only(true)` plus `immutable(true)` left
    /// nothing. `immutable` tells SQLite the file will not change for the
    /// life of the connection, which skips the wal-index setup entirely.
    ///
    /// It also skips what is still only in the WAL, which under a running daemon
    /// can be everything since the last checkpoint: a device linked an hour ago
    /// read as not linked. So when both sidecars are there already, the store is
    /// opened with them. That creates no file, and it sees every committed row.
    ///
    /// A 0.x file is refused here too: its rows are not this version's.
    pub async fn open_readonly(path: &Path) -> Result<Self, Error> {
        Self::check_compatible(path)?;
        let beside = |suffix: &str| {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            Path::new(&name).exists()
        };
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .read_only(true)
            .immutable(!(beside("-wal") && beside("-shm")));

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await?;
        Ok(Self { pool })
    }

    /// Open an in-memory store (tests).
    pub async fn open_in_memory() -> Result<Self, Error> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().in_memory(true))
            .await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        Ok(Self { pool })
    }

    /// Append a normalized event. This is the only write on the capture path.
    pub async fn append(&self, ev: &RawEvent) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO events
                (id, at, session_id, harness, kind, cwd, project, identity_email, branch, tool, label, activity, note, spec,
                 host_session, workspace, spawned, parent_session, trigger, trigger_name)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
        )
        .bind(&ev.id)
        .bind(StoredAt(ev.at))
        .bind(&ev.session_id)
        .bind(enum_str(&ev.harness))
        .bind(enum_str(&ev.kind))
        .bind(&ev.cwd)
        .bind(&ev.project)
        .bind(&ev.identity_email)
        .bind(&ev.branch)
        .bind(&ev.tool)
        .bind(&ev.label)
        .bind(&ev.activity)
        .bind(&ev.note)
        .bind(&ev.spec)
        .bind(&ev.lineage.host_session)
        .bind(&ev.lineage.workspace)
        .bind(&ev.lineage.spawned)
        .bind(&ev.lineage.parent_session)
        .bind(ev.lineage.trigger.map(crate::orchestration::trigger_str))
        .bind(&ev.lineage.trigger_name)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Stamp a session trigger on an already-stored event. The transcript pass
    /// that finds it runs after the hook's event was appended (DIRASH-0046).
    /// Only fills empty columns, so a trigger is never rewritten.
    pub async fn set_event_trigger(
        &self,
        event_id: &str,
        trigger: dira_contract::SessionTrigger,
        trigger_name: Option<&str>,
    ) -> Result<(), Error> {
        sqlx::query(
            "UPDATE events SET trigger = COALESCE(trigger, ?2), \
             trigger_name = COALESCE(trigger_name, ?3) WHERE id = ?1",
        )
        .bind(event_id)
        .bind(crate::orchestration::trigger_str(trigger))
        .bind(trigger_name)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The session whose event spawned the child host id `host` (an
    /// orchestrator's `start_session` call), if one has been recorded.
    pub async fn session_that_spawned(&self, host: &str) -> Result<Option<String>, Error> {
        let row = sqlx::query(
            "SELECT session_id FROM events WHERE spawned = ?1 AND session_id NOT LIKE ?2 \
             ORDER BY at ASC LIMIT 1",
        )
        .bind(host)
        .bind(PROBE_LIKE_PATTERN)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| r.get("session_id")))
    }

    /// Load events with `at >= since`, ordered by time. `None` loads all.
    pub async fn events_since(
        &self,
        since: Option<OffsetDateTime>,
    ) -> Result<Vec<RawEvent>, Error> {
        let rows = match since {
            Some(ts) => {
                sqlx::query(
                    "SELECT * FROM events WHERE at >= ?1 AND session_id NOT LIKE ?2 \
                     ORDER BY at ASC",
                )
                .bind(StoredAt(ts))
                .bind(PROBE_LIKE_PATTERN)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query("SELECT * FROM events WHERE session_id NOT LIKE ?1 ORDER BY at ASC")
                    .bind(PROBE_LIKE_PATTERN)
                    .fetch_all(&self.pool)
                    .await?
            }
        };
        rows.iter().map(row_to_event).collect()
    }

    /// Load events whose id is strictly greater than `since` and ≤ `until`,
    /// ordered by id. Both bounds are event ids (ULIDs, lexicographically
    /// monotonic), so this is the sync window `(cursor, until]`. `since = None`
    /// means "from the beginning".
    ///
    /// Ordering by `id` (not `at`) makes the window a clean cursor range: the
    /// cursor is the last id ingested, so re-running with the same bounds yields
    /// the same rows regardless of clock skew on `at`.
    pub async fn events_between(
        &self,
        since: Option<&str>,
        until: &str,
    ) -> Result<Vec<RawEvent>, Error> {
        let rows = match since {
            Some(cursor) => {
                sqlx::query(
                    "SELECT * FROM events WHERE id > ?1 AND id <= ?2 \
                     AND session_id NOT LIKE ?3 ORDER BY id ASC",
                )
                .bind(cursor)
                .bind(until)
                .bind(PROBE_LIKE_PATTERN)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    "SELECT * FROM events WHERE id <= ?1 AND session_id NOT LIKE ?2 \
                     ORDER BY id ASC",
                )
                .bind(until)
                .bind(PROBE_LIKE_PATTERN)
                .fetch_all(&self.pool)
                .await?
            }
        };
        rows.iter().map(row_to_event).collect()
    }

    /// Every stored event whose `at` lies in `[from, to)`, oldest first. The
    /// by-time read a restatement needs (`windows`): unlike a flush's
    /// event-id slice, it sees events a spool replay inserted later with past
    /// `at` values, so the window it restates is complete.
    pub async fn events_in_at_range(
        &self,
        from: OffsetDateTime,
        to: OffsetDateTime,
    ) -> Result<Vec<RawEvent>, Error> {
        let rows = sqlx::query(
            "SELECT * FROM events WHERE at >= ?1 AND at < ?2 AND session_id NOT LIKE ?3 \
             ORDER BY at ASC, id ASC",
        )
        .bind(StoredAt(from))
        .bind(StoredAt(to))
        .bind(PROBE_LIKE_PATTERN)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_event).collect()
    }

    /// The identity on the latest event before `before` that carries one: the
    /// fallback for a meeting slice with no event around it. Bounded by time so
    /// a retry of a settled restatement picks the same one.
    pub async fn latest_identity_email(
        &self,
        before: OffsetDateTime,
    ) -> Result<Option<String>, Error> {
        Ok(sqlx::query(
            "SELECT identity_email FROM events WHERE at < ?1 AND identity_email IS NOT NULL \
             AND identity_email != '' AND session_id NOT LIKE ?2 ORDER BY at DESC, id DESC LIMIT 1",
        )
        .bind(StoredAt(before))
        .bind(PROBE_LIKE_PATTERN)
        .fetch_optional(&self.pool)
        .await?
        .map(|r| r.get("identity_email")))
    }

    /// All retained events for `session_ids` with `id <= until`, per session ordered
    /// by `at`. Used by the daemon to rebuild an *ended* session's rollup from its
    /// full retained history rather than the current sync window (issue #40): the
    /// sync cursor consumes early events window-by-window, but the rows stay on disk
    /// until compaction, so a just-ended multi-window session can be re-aggregated
    /// completely. Best-effort by design — events already compacted (synced AND
    /// older than retention) are gone, so a session outliving retention yields a
    /// partial (but still superset-of-tail) history.
    ///
    /// Queried per session id (not a single `IN (...)`) so each lookup rides the
    /// `idx_events_session_at (session_id, at)` index; results are concatenated with
    /// no ordering guarantee across different sessions.
    pub async fn events_for_sessions(
        &self,
        session_ids: &[String],
        until: &str,
    ) -> Result<Vec<RawEvent>, Error> {
        let mut out = Vec::new();
        for session_id in session_ids {
            let rows = sqlx::query(
                "SELECT * FROM events WHERE session_id = ?1 AND id <= ?2 \
                 AND session_id NOT LIKE ?3 ORDER BY at ASC",
            )
            .bind(session_id)
            .bind(until)
            .bind(PROBE_LIKE_PATTERN)
            .fetch_all(&self.pool)
            .await?;
            for row in &rows {
                out.push(row_to_event(row)?);
            }
        }
        Ok(out)
    }

    /// Ids of sessions whose LATEST event is a `session_end` at or after
    /// `since`, i.e. sessions that are definitely over. Feeds the one-shot
    /// lineage re-send (DIRASH-0045): a session with any event after its end
    /// (a compaction `SessionEnd` on a live session) is excluded, because a
    /// partial for it would reopen the cloud row (cloud#253). Sorted by id.
    /// Reserved probe sessions are filtered like every other read (DIRASH-0023).
    pub async fn ended_sessions_since(&self, since: OffsetDateTime) -> Result<Vec<String>, Error> {
        let rows = sqlx::query(
            "SELECT e.session_id AS session_id FROM events e \
             WHERE e.kind = 'session_end' AND e.at >= ?1 AND e.session_id NOT LIKE ?2 \
             AND NOT EXISTS (SELECT 1 FROM events n WHERE n.session_id = e.session_id \
                 AND (n.at > e.at OR (n.at = e.at AND n.id > e.id))) \
             ORDER BY e.session_id ASC",
        )
        .bind(StoredAt(since))
        .bind(PROBE_LIKE_PATTERN)
        .fetch_all(&self.pool)
        .await?;
        let mut ids: Vec<String> = rows.iter().map(|r| r.get("session_id")).collect();
        ids.dedup();
        Ok(ids)
    }

    /// Human-signal "seed" for a sync flush: the already-synced human signals (id ≤
    /// `cursor`) whose `at` falls in `[at_lo, at_hi]`, ordered by `at` ascending.
    ///
    /// These are gap ANCHORS for the next flush window — they let the interval build
    /// count a counted gap that straddles the flush boundary, which the per-window
    /// build otherwise drops (issue #21). They are read-only context, never re-emitted
    /// as events and never advance the cursor. `cursor = None` ⇒ empty.
    ///
    /// The caller passes the window's human-signal `at`-span padded by one `idle` on
    /// each side (`[min_window_at - idle, max_window_at + idle]`): a pre-cursor signal
    /// can only bound a counted (≤ idle) gap with a window signal if it lies within
    /// that band. Bounding by `at` (NOT id) is essential — the window is an id-range
    /// but a gap is an `at`-relation, and `dira log` backdates `at` below the cursor,
    /// so a relevant anchor can be a higher-id row an id-window would miss.
    pub async fn human_signal_seed(
        &self,
        cursor: Option<&str>,
        at_lo: OffsetDateTime,
        at_hi: OffsetDateTime,
    ) -> Result<Vec<RawEvent>, Error> {
        let Some(cursor) = cursor else {
            return Ok(Vec::new());
        };
        let rows = sqlx::query(concat!(
            "SELECT * FROM events WHERE id <= ?1 AND kind IN ",
            human_signal_kinds!(),
            " AND at >= ?2 AND at <= ?3 AND session_id NOT LIKE ?4 ORDER BY at ASC"
        ))
        .bind(cursor)
        .bind(StoredAt(at_lo))
        .bind(StoredAt(at_hi))
        .bind(PROBE_LIKE_PATTERN)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_event).collect()
    }

    /// The largest event id in the log, or `None` when the log is empty. This is
    /// the snapshot upper bound for a sync window (`until`).
    ///
    /// Deliberately **not** filtered for capture-probe rows, unlike every other
    /// read here. It is only an upper bound, and excluding a probe id would
    /// stall the cursor behind a row that is about to be deleted rather than
    /// letting the window close past it.
    pub async fn max_event_id(&self) -> Result<Option<String>, Error> {
        let row = sqlx::query("SELECT MAX(id) AS m FROM events")
            .fetch_one(&self.pool)
            .await?;
        Ok(row.get::<Option<String>, _>("m"))
    }

    /// Count events with id strictly greater than `cursor` (the un-synced
    /// backlog). `cursor = None` counts the whole log.
    pub async fn count_events_after(&self, cursor: Option<&str>) -> Result<u64, Error> {
        let row = match cursor {
            Some(c) => {
                sqlx::query(
                    "SELECT COUNT(*) AS n FROM events WHERE id > ?1 AND session_id NOT LIKE ?2",
                )
                .bind(c)
                .bind(PROBE_LIKE_PATTERN)
                .fetch_one(&self.pool)
                .await?
            }
            None => {
                sqlx::query("SELECT COUNT(*) AS n FROM events WHERE session_id NOT LIKE ?1")
                    .bind(PROBE_LIKE_PATTERN)
                    .fetch_one(&self.pool)
                    .await?
            }
        };
        Ok(row.get::<i64, _>("n") as u64)
    }

    /// Distinct non-empty `cwd` values across the event log, most recently
    /// active first, capped at `limit`. "Most recently active" is the max
    /// `at` of any event recorded for that cwd — a repo touched once months
    /// ago but not since sorts behind one touched today. Used by `dira cloud
    /// refresh --after-update` (DIRASH-0038) to enumerate other repos this
    /// machine has worked in, so a stale `.dira/` pin elsewhere can be
    /// surfaced without scanning the filesystem.
    pub async fn distinct_event_cwds(&self, limit: u32) -> Result<Vec<String>, Error> {
        let rows = sqlx::query(
            "SELECT cwd FROM events WHERE cwd IS NOT NULL AND cwd != '' \
             GROUP BY cwd ORDER BY MAX(at) DESC LIMIT ?1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| r.get::<String, _>("cwd"))
            .collect())
    }

    /// Count token rows with rowid strictly greater than `cursor` (the un-synced
    /// compute backlog). `cursor = None` counts every row, which is what an
    /// install that has not yet advanced [`crate::sync::META_TOKEN_CURSOR`] sees.
    pub async fn count_token_usage_after(&self, cursor: Option<i64>) -> Result<u64, Error> {
        let row = match cursor {
            Some(c) => {
                sqlx::query("SELECT COUNT(*) AS n FROM token_usage WHERE rowid > ?1")
                    .bind(c)
                    .fetch_one(&self.pool)
                    .await?
            }
            None => {
                sqlx::query("SELECT COUNT(*) AS n FROM token_usage")
                    .fetch_one(&self.pool)
                    .await?
            }
        };
        Ok(row.get::<i64, _>("n") as u64)
    }

    /// Delete every stored event for one session, returning how many rows went.
    ///
    /// Used by the writer to prune a *degenerate* session — one whose entire life
    /// was a `SessionStart`/`SessionEnd` pair with no signal in between (issue #74).
    /// On one observed day 113 of 126 sessions were exactly this, so the log was
    /// ~90% noise.
    ///
    /// Deleting rows is not a new liberty here: [`Self::compact`] already deletes
    /// summarized events. The difference is scope — this removes a specific
    /// session's rows because they never carried information, rather than because
    /// they were compacted. Rows already below the sync cursor are safe to drop:
    /// [`Self::events_between`] only reads `(cursor, until]`, and a degenerate
    /// session is retained out of the batch by `assemble_batch` regardless, so
    /// nothing that ever reached the cloud is affected.
    pub async fn delete_session_events(&self, session_id: &str) -> Result<u64, Error> {
        let res = sqlx::query("DELETE FROM events WHERE session_id = ?1")
            .bind(session_id)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected())
    }

    /// Bind `session_id` to the spec slug it works under: stamp `spec` on every
    /// stored event of the session that has none. Idempotent, and never
    /// overwrites an existing value (an explicit `dira start --spec` wins over a
    /// capture-time resolution). Event ids and the sync cursors are untouched, so
    /// this never replays anything. Returns the number of rows stamped.
    pub async fn session_spec_set(&self, session_id: &str, spec: &str) -> Result<u64, Error> {
        let res = sqlx::query("UPDATE events SET spec = ?1 WHERE session_id = ?2 AND spec IS NULL")
            .bind(spec)
            .bind(session_id)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected())
    }

    /// How many stored events belong to `session_id`.
    ///
    /// The capture probe's landed/not-landed oracle, and the one read here that
    /// deliberately *can* see a probe session — every other read filters the
    /// reserved prefix out.
    pub async fn session_event_count(&self, session_id: &str) -> Result<u64, Error> {
        let row = sqlx::query("SELECT COUNT(*) AS n FROM events WHERE session_id = ?1")
            .bind(session_id)
            .fetch_one(&self.pool)
            .await?;
        Ok(row.get::<i64, _>("n") as u64)
    }

    /// Delete every leaked capture-probe row, returning how many went.
    ///
    /// Hygiene, not correctness. A probe row is already invisible to every read
    /// above, so it cannot be synced, counted or compacted however long it
    /// survives; this exists so the table does not accumulate rows left behind
    /// by a daemon that died between the append and the reap.
    pub async fn delete_probe_events(&self) -> Result<u64, Error> {
        let res = sqlx::query("DELETE FROM events WHERE session_id LIKE ?1")
            .bind(PROBE_LIKE_PATTERN)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected())
    }

    /// Read a meta value by key.
    pub async fn meta_get(&self, key: &str) -> Result<Option<String>, Error> {
        let row = sqlx::query("SELECT value FROM meta WHERE key = ?1")
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| r.get::<String, _>("value")))
    }

    /// Upsert a meta value.
    /// Several `meta` writes in one transaction: all land or none do.
    pub async fn meta_set_many(&self, pairs: &[(&str, &str)]) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        for (key, value) in pairs {
            sqlx::query(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .bind(key)
            .bind(value)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn meta_set(&self, key: &str, value: &str) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The token that hooks show the daemon over HTTP, made here if there is none.
    /// Whoever asks first makes it: the daemon, or `dira` wiring a harness before
    /// the daemon ever ran. Both then read the same one.
    pub async fn bearer(&self) -> Result<String, Error> {
        sqlx::query(
            "INSERT INTO meta (key, value) VALUES ('bearer', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value WHERE value = ''",
        )
        .bind(ulid::Ulid::generate().to_string())
        .execute(&self.pool)
        .await?;
        Ok(self.meta_get("bearer").await?.unwrap_or_default())
    }

    /// Delete every `meta` key that starts with `prefix`.
    pub async fn meta_delete_prefix(&self, prefix: &str) -> Result<u64, Error> {
        let res = sqlx::query("DELETE FROM meta WHERE substr(key, 1, length(?1)) = ?1")
            .bind(prefix)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected())
    }

    /// Read the per-repo zavet override: `Some(true)` = forced on, `Some(false)`
    /// = forced off, `None` = follow the global `modules.zavet` knob. Keyed in
    /// `meta` as `zavet_override:<canonical repo>`.
    pub async fn zavet_override_get(&self, repo: &str) -> Result<Option<bool>, Error> {
        Ok(self
            .meta_get(&format!("zavet_override:{repo}"))
            .await?
            .map(|v| v == "on"))
    }

    /// Set (`Some`) or clear (`None`) the per-repo zavet override.
    pub async fn zavet_override_set(&self, repo: &str, on: Option<bool>) -> Result<(), Error> {
        let key = format!("zavet_override:{repo}");
        match on {
            Some(v) => self.meta_set(&key, if v { "on" } else { "off" }).await,
            None => {
                sqlx::query("DELETE FROM meta WHERE key = ?1")
                    .bind(&key)
                    .execute(&self.pool)
                    .await?;
                Ok(())
            }
        }
    }

    /// Wipe all captured statistics — the whole event log and token usage — for a
    /// clean slate, returning `(events_deleted, tokens_deleted)`. Runs in a single
    /// transaction so the two tables are never left half-cleared.
    ///
    /// Device identity (`device_id`, `device_pubkey_b64`, `device_secret_b64`) and
    /// the `bearer` token in `meta` are deliberately **kept** — only stats are
    /// nuked, so the device stays linked. The sync cursor is reset (cleared) so
    /// the next sync run starts from an empty log rather than skipping the (now
    /// gone) backlog.
    pub async fn nuke(&self) -> Result<(u64, u64), Error> {
        let mut tx = self.pool.begin().await?;
        let events = sqlx::query("DELETE FROM events")
            .execute(&mut *tx)
            .await?
            .rows_affected();
        let tokens = sqlx::query("DELETE FROM token_usage")
            .execute(&mut *tx)
            .await?
            .rows_affected();
        // Captured commits + their per-repo watermarks are stats too — wipe them so
        // a clean slate re-backfills from the current HEAD rather than re-shipping.
        sqlx::query("DELETE FROM artifacts")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM repo_baseline")
            .execute(&mut *tx)
            .await?;
        // Everything else derived from capture goes too, compacted history
        // included, so a nuked slate reports from an empty history.
        // Local sync state: per-session facts and what was sent
        // per day. A wipe starts the chain over (see below), so the day
        // rollups start over with it.
        for sql in [
            "DELETE FROM analytics_queue",
            "DELETE FROM human_signals",
            "DELETE FROM session_history",
            "DELETE FROM otel_api_requests",
            "DELETE FROM otel_tool_calls",
            "DELETE FROM otel_metric_points",
            "DELETE FROM session_facts",
            "DELETE FROM session_paths",
            "DELETE FROM day_intervals",
            "DELETE FROM day_sessions",
            "DELETE FROM day_tokens",
            "DELETE FROM day_commits",
            "DELETE FROM day_rollup_state",
            // Meetings: detected spans are local state too, and the
            // meeting sync cursor starts over with them. The change sequence's
            // high-water mark (`meeting_seq`) is kept, so a new change is
            // always past anything sync saw before.
            "DELETE FROM meetings",
            "DELETE FROM meta WHERE key = 'meeting_cursor'",
        ] {
            sqlx::query(sql).execute(&mut *tx).await?;
        }
        // Per-session token offsets (Phase 1c capture watermarks, meta keys
        // `token_offset:<session_id>`) are stats too — clear them so a nuked
        // slate re-captures token usage from the start of each session's
        // transcript rather than skipping past the (now gone) baseline.
        sqlx::query("DELETE FROM meta WHERE key LIKE 'token_offset:%'")
            .execute(&mut *tx)
            .await?;
        // The prologue fingerprints are those offsets' siblings — they identify
        // WHICH file each offset belonged to. A fingerprint outliving its offset
        // is harmless (an absent offset already means "read from the top"), but
        // leaving them behind is drift, and `nuke` means a clean slate.
        sqlx::query("DELETE FROM meta WHERE key LIKE 'token_fp:%'")
            .execute(&mut *tx)
            .await?;
        // Reset the sync cursors in the same transaction so they can't point past
        // the wiped tables. We blank them rather than delete the keys to keep reads
        // simple.
        //
        // For the two rowid cursors this is load-bearing, not tidiness: emptying a
        // table lets SQLite hand out rowid 1 again to the next insert, so a cursor
        // left at the old high-water mark would silently skip every re-captured row.
        // For `token_usage` that would re-create the exact defect
        // `META_TOKEN_CURSOR` exists to fix, since `nuke` also clears the
        // `token_offset:%` watermarks above and thus guarantees a full re-import.
        // A wipe starts a new batch-chain epoch at seq 0 (DIRASH-0052): the
        // cloud keys a chain by (device, epoch), and restarting seq 0 in the
        // old epoch would collide with batches it already holds.
        sqlx::query(
            "INSERT INTO meta (key, value) VALUES (?1, '1')
             ON CONFLICT(key) DO UPDATE SET value = CAST(COALESCE(NULLIF(value, ''), '0') AS INTEGER) + 1",
        )
        .bind(crate::sync::META_CHAIN_EPOCH)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM meta WHERE key = ?1")
            .bind(history::META_COMPACTED_BEFORE)
            .execute(&mut *tx)
            .await?;
        for key in [
            crate::sync::META_BATCH_SEQ,
            crate::sync::META_BATCH_PREV_HASH,
            crate::sync::META_SYNC_CURSOR,
            crate::sync::META_ARTIFACTS_CURSOR,
            crate::sync::META_TOKEN_CURSOR,
            crate::sync::META_LAST_EPOCH,
            crate::sync::META_CLOUD_WATERMARK,
            crate::sync::gaps::META_SYNC_GAPS,
            crate::sync::knowledge::META_KNOWLEDGE_DECISION_CURSOR,
            crate::sync::knowledge::META_KNOWLEDGE_SPEC_CURSOR,
            crate::sync::knowledge::META_KNOWLEDGE_TRAILER_CURSOR,
            crate::sync::knowledge::META_KNOWLEDGE_GUARD_CURSOR,
        ] {
            sqlx::query(
                "INSERT INTO meta (key, value) VALUES (?1, '')
                 ON CONFLICT(key) DO UPDATE SET value = ''",
            )
            .bind(key)
            .execute(&mut *tx)
            .await?;
        }
        // Acknowledged loop lints (DIRASH-0070) are per-repo cursors too.
        sqlx::query("DELETE FROM meta WHERE substr(key, 1, length(?1)) = ?1")
            .bind(crate::sync::knowledge::META_KNOWLEDGE_LOOP_LINT_PREFIX)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok((events, tokens))
    }

    /// Upsert one API request's token usage. Idempotent, so re-parsing a
    /// transcript on every turn-boundary hook never double-counts.
    ///
    /// The key is the request, not the transcript line (DIRASH-0084): a request
    /// split across two reads, or copied into a resumed session's transcript,
    /// is still one row, owned by whoever recorded it first. If a later line
    /// reports more tokens (usage grows while a response streams), the row
    /// takes them and moves to the end of the rowid order, so a sync that
    /// already passed it sends it again under the same id (D-0018).
    pub async fn upsert_token_usage(
        &self,
        turn: &TokenTurn,
        session_id: &str,
        project: Option<&str>,
    ) -> Result<(), Error> {
        // No transaction: the daemon's writer is the only one to touch this table.
        let inserted = sqlx::query(
            "INSERT INTO token_usage
                (id, request_id, at, session_id, project, model, input, output, cache_read, cache_create, cache_create_1h, est_cost)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT DO NOTHING",
        )
        .bind(&turn.id)
        .bind(&turn.request_id)
        .bind(RawAt(&turn.at))
        .bind(session_id)
        .bind(project)
        .bind(&turn.model)
        .bind(turn.input as i64)
        .bind(turn.output as i64)
        .bind(turn.cache_read as i64)
        .bind(turn.cache_create as i64)
        .bind(turn.cache_create_1h as i64)
        .bind(turn.est_cost_usd())
        .execute(&self.pool)
        .await?
        .rows_affected();
        if let (0, Some(request_id)) = (inserted, &turn.request_id) {
            let row = sqlx::query(
                "SELECT rowid, input, output, cache_read, cache_create, cache_create_1h \
                 FROM token_usage WHERE request_id = ?1",
            )
            .bind(request_id)
            .fetch_optional(&self.pool)
            .await?;
            if let Some(row) = row {
                let n = |c: &str| row.get::<i64, _>(c) as u64;
                let stored = TokenTurn {
                    input: n("input"),
                    output: n("output"),
                    cache_read: n("cache_read"),
                    cache_create: n("cache_create"),
                    cache_create_1h: n("cache_create_1h"),
                    ..turn.clone()
                };
                let mut merged = stored.clone();
                merged.absorb(turn);
                if merged != stored {
                    sqlx::query(
                        "UPDATE token_usage SET input = ?1, output = ?2, cache_read = ?3, \
                         cache_create = ?4, cache_create_1h = ?5, est_cost = ?6, \
                         rowid = (SELECT MAX(rowid) + 1 FROM token_usage) WHERE rowid = ?7",
                    )
                    .bind(merged.input as i64)
                    .bind(merged.output as i64)
                    .bind(merged.cache_read as i64)
                    .bind(merged.cache_create as i64)
                    .bind(merged.cache_create_1h as i64)
                    .bind(merged.est_cost_usd())
                    .bind(row.get::<i64, _>("rowid"))
                    .execute(&self.pool)
                    .await?;
                }
            }
        }
        Ok(())
    }

    /// Record one captured commit. Idempotent by `sha`, so re-walking `git log`
    /// (overlapping ranges, restarts) never duplicates a commit. Returns whether a
    /// new row was inserted.
    ///
    /// `signals` are the session-level squash-resilient anchoring signals (computed
    /// once over the *cumulative* diff for the whole capture poll, so every commit
    /// recorded in that poll shares them). The `Vec` fields are stored as JSON text
    /// — metadata only (hashes and paths), never a diff or file content. `None`
    /// signals (merge HEAD, detached HEAD, no upstream, git failure) store NULL.
    pub async fn record_commit(
        &self,
        commit: &CapturedCommit,
        repo: Option<&str>,
        git_ref: Option<&str>,
        source_session: Option<&str>,
        signals: Option<&crate::project::SessionSignals>,
    ) -> Result<bool, Error> {
        // Encode the cumulative path/blob sets as JSON text for single-column
        // storage; the batch builder decodes them back to the wire shape.
        let touched_json = signals
            .and_then(|s| s.touched_paths.as_ref())
            .and_then(|p| {
                serde_json::to_string(p)
                    .map_err(|e| tracing::warn!("encode touched_paths failed: {e}"))
                    .ok()
            });
        let blobs_json = signals.and_then(|s| s.blobs.as_ref()).and_then(|b| {
            // Store the wire shape ({path, blob}) so reads map straight to BlobRef.
            let refs: Vec<dira_contract::BlobRef> = b
                .iter()
                .map(|tb| dira_contract::BlobRef {
                    path: tb.path.clone(),
                    blob: tb.blob.clone(),
                })
                .collect();
            serde_json::to_string(&refs)
                .map_err(|e| tracing::warn!("encode blobs failed: {e}"))
                .ok()
        });
        let session_change_id = signals.and_then(|s| s.change_id.as_deref());

        let res = sqlx::query(
            "INSERT INTO artifacts
                (sha, repo, git_ref, kind, authored_at, author_email, author_name, source_session, message, additions, deletions, patch_id, session_change_id, touched_paths, blobs)
             VALUES (?1, ?2, ?3, 'commit', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(sha) DO NOTHING",
        )
        .bind(&commit.sha)
        .bind(repo)
        .bind(git_ref)
        .bind(commit.authored_at.as_deref().map(RawAt))
        .bind(&commit.author_email)
        .bind(&commit.author_name)
        .bind(source_session)
        .bind(&commit.message)
        .bind(commit.additions as i64)
        .bind(commit.deletions as i64)
        .bind(&commit.patch_id)
        .bind(session_change_id)
        .bind(touched_json)
        .bind(blobs_json)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    /// Read a repo's captured HEAD watermark, or `None` if never seen.
    pub async fn repo_baseline_get(&self, repo: &str) -> Result<Option<String>, Error> {
        let row = sqlx::query("SELECT head_sha FROM repo_baseline WHERE repo = ?1")
            .bind(repo)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| r.get::<String, _>("head_sha")))
    }

    /// Upsert a repo's HEAD watermark to `head_sha`.
    pub async fn repo_baseline_set(&self, repo: &str, head_sha: &str) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO repo_baseline (repo, head_sha) VALUES (?1, ?2)
             ON CONFLICT(repo) DO UPDATE SET head_sha = excluded.head_sha",
        )
        .bind(repo)
        .bind(head_sha)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Load artifact rows in the rowid window `(cursor, until]`, ordered by
    /// `rowid` — the un-synced artifact backlog for a flush. `cursor = None` means
    /// "from the beginning". Bounding by a snapshot `until` (taken with
    /// [`Self::max_artifact_rowid`]) makes the window a clean cursor range, so a
    /// commit recorded mid-flush ships in the *next* window rather than being
    /// skipped past when the cursor advances.
    pub async fn unsynced_artifacts(
        &self,
        cursor: Option<i64>,
        until: i64,
    ) -> Result<Vec<ArtifactRow>, Error> {
        let rows = match cursor {
            Some(c) => {
                sqlx::query(
                    "SELECT rowid, sha, repo, git_ref, kind, authored_at, author_email, author_name, source_session, patch_id, session_change_id, touched_paths, blobs \
                     FROM artifacts \
                     WHERE rowid > ?1 AND rowid <= ?2 ORDER BY rowid ASC",
                )
                .bind(c)
                .bind(until)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    "SELECT rowid, sha, repo, git_ref, kind, authored_at, author_email, author_name, source_session, patch_id, session_change_id, touched_paths, blobs \
                     FROM artifacts \
                     WHERE rowid <= ?1 ORDER BY rowid ASC",
                )
                .bind(until)
                .fetch_all(&self.pool)
                .await?
            }
        };
        Ok(rows.iter().map(row_to_artifact_row).collect())
    }

    /// The largest `artifacts.rowid`, or `None` when no commits are captured. The
    /// upper bound for advancing the artifacts sync cursor after a 2xx.
    pub async fn max_artifact_rowid(&self) -> Result<Option<i64>, Error> {
        let row = sqlx::query("SELECT MAX(rowid) AS m FROM artifacts")
            .fetch_one(&self.pool)
            .await?;
        Ok(row.get::<Option<i64>, _>("m"))
    }

    /// Load token rows in the rowid window `(cursor, until]`, ordered by `rowid` —
    /// the un-synced token backlog for a flush. `cursor = None` means "from the
    /// beginning".
    ///
    /// Bounding by a snapshot `until` (taken with [`Self::max_token_usage_rowid`])
    /// makes the window a clean cursor range, so a turn captured mid-flush ships in
    /// the *next* window rather than being skipped past when the cursor advances.
    pub async fn unsynced_token_usage(
        &self,
        cursor: Option<i64>,
        until: i64,
    ) -> Result<Vec<TokenRow>, Error> {
        let rows = match cursor {
            Some(c) => {
                sqlx::query(
                    "SELECT rowid, id, request_id, session_id, project, model, input, output, \
                     cache_read, cache_create, cache_create_1h, est_cost, at \
                     FROM token_usage \
                     WHERE rowid > ?1 AND rowid <= ?2 ORDER BY rowid ASC",
                )
                .bind(c)
                .bind(until)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    "SELECT rowid, id, request_id, session_id, project, model, input, output, \
                     cache_read, cache_create, cache_create_1h, est_cost, at \
                     FROM token_usage \
                     WHERE rowid <= ?1 ORDER BY rowid ASC",
                )
                .bind(until)
                .fetch_all(&self.pool)
                .await?
            }
        };
        rows.iter().map(row_to_token_row).collect()
    }

    /// The largest `token_usage.rowid`, or `None` when no usage is captured. The
    /// upper bound for advancing the token sync cursor after a 2xx.
    pub async fn max_token_usage_rowid(&self) -> Result<Option<i64>, Error> {
        let row = sqlx::query("SELECT MAX(rowid) AS m FROM token_usage")
            .fetch_one(&self.pool)
            .await?;
        Ok(row.get::<Option<i64>, _>("m"))
    }

    /// Sum token usage with `at >= since` (or all when `None`) for reporting.
    pub async fn token_totals_since(
        &self,
        since: Option<OffsetDateTime>,
    ) -> Result<TokenTotals, Error> {
        let row = match since {
            Some(ts) => {
                sqlx::query(concat!(
                    "SELECT ",
                    token_sum_cols!(),
                    " FROM token_usage WHERE at >= ?1"
                ))
                .bind(StoredAt(ts))
                .fetch_one(&self.pool)
                .await?
            }
            None => {
                sqlx::query(concat!("SELECT ", token_sum_cols!(), " FROM token_usage"))
                    .fetch_one(&self.pool)
                    .await?
            }
        };
        Ok(TokenTotals::from_sum_row(&row))
    }

    /// [`Self::token_totals_since`] per session, for the session list. Rows
    /// with no session id are left out: they belong to no listed session.
    /// Reporting only — never a sync selector (D-0018).
    pub async fn token_totals_by_session_since(
        &self,
        since: OffsetDateTime,
    ) -> Result<std::collections::HashMap<String, TokenTotals>, Error> {
        let rows = sqlx::query(concat!(
            "SELECT session_id, ",
            token_sum_cols!(),
            " FROM token_usage \
             WHERE at >= ?1 AND session_id IS NOT NULL AND session_id NOT LIKE ?2 \
             GROUP BY session_id"
        ))
        .bind(StoredAt(since))
        .bind(PROBE_LIKE_PATTERN)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|row| (row.get("session_id"), TokenTotals::from_sum_row(row)))
            .collect())
    }

    /// The current sync cursor (last event id confirmed-synced), or `None` if
    /// nothing has been synced yet. Compaction is gated on this so un-synced rows
    /// are never pruned.
    pub async fn sync_cursor(&self) -> Result<Option<String>, Error> {
        Ok(self
            .meta_get(crate::sync::META_SYNC_CURSOR)
            .await?
            .filter(|s| !s.is_empty()))
    }

    /// Run `PRAGMA wal_checkpoint(TRUNCATE)` to fold the WAL back into the main
    /// file and reset it to zero length. Best-effort: a busy checkpoint is fine
    /// (the next one catches up). Called after compaction so deletes actually
    /// shrink the on-disk footprint rather than just growing the WAL.
    pub async fn wal_checkpoint_truncate(&self) -> Result<(), Error> {
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Reclaim free pages with `VACUUM`. Heavier than a checkpoint (rewrites the
    /// file), so the maintenance task runs it sparingly.
    pub async fn vacuum(&self) -> Result<(), Error> {
        sqlx::query("VACUUM").execute(&self.pool).await?;
        Ok(())
    }

    // ---- zavet knowledge module (all LOCAL-ONLY in M1) ----------------------

    /// Upsert a decision record captured from `commit_sha`. First-sight fields
    /// (`first_commit`, `created_at`, `source_session`) are preserved on
    /// conflict — provenance stays with the commit that INTRODUCED the record.
    /// Guards are replaced wholesale in the same transaction so a narrowed
    /// guard set actually narrows.
    pub async fn zavet_upsert_decision(
        &self,
        repo: &str,
        cap: &ZavetDecisionCapture,
        commit_sha: &str,
        authored_at: Option<&str>,
        source_session: Option<&str>,
    ) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO zavet_decisions
                (repo, id, slug, title, status, path, supersedes, body_md,
                 first_commit, last_commit, created_at, updated_at,
                 source_session, content_hash, origin, verified, corrected_by, links,
                 touched_seq)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                     (SELECT COALESCE(MAX(touched_seq), 0) + 1 FROM zavet_decisions))
             ON CONFLICT(repo, id) DO UPDATE SET
                slug = excluded.slug,
                title = excluded.title,
                status = excluded.status,
                path = excluded.path,
                supersedes = excluded.supersedes,
                body_md = excluded.body_md,
                last_commit = excluded.last_commit,
                updated_at = excluded.updated_at,
                content_hash = excluded.content_hash,
                origin = excluded.origin,
                verified = excluded.verified,
                corrected_by = excluded.corrected_by,
                links = excluded.links,
                touched_seq = (SELECT COALESCE(MAX(touched_seq), 0) + 1 FROM zavet_decisions)",
        )
        .bind(repo)
        .bind(&cap.id)
        .bind(&cap.slug)
        .bind(&cap.title)
        .bind(&cap.status)
        .bind(&cap.path)
        .bind(&cap.supersedes)
        .bind(&cap.body_md)
        .bind(commit_sha)
        .bind(authored_at)
        .bind(source_session)
        .bind(&cap.content_hash)
        .bind(&cap.origin)
        .bind(cap.verified)
        .bind(&cap.corrected_by)
        .bind(links_json(&cap.links))
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM zavet_guards WHERE repo = ?1 AND decision_id = ?2")
            .bind(repo)
            .bind(&cap.id)
            .execute(&mut *tx)
            .await?;
        for glob in &cap.guards {
            sqlx::query(
                "INSERT OR IGNORE INTO zavet_guards (repo, decision_id, glob) VALUES (?1, ?2, ?3)",
            )
            .bind(repo)
            .bind(&cap.id)
            .bind(glob)
            .execute(&mut *tx)
            .await?;
        }
        replace_checks(&mut tx, repo, "decision", &cap.id, &cap.checks).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Record a commit's parsed trailers, keyed `(sha, seq)` so re-walking a
    /// range (overlaps, restarts) never duplicates.
    pub async fn zavet_record_trailers(
        &self,
        repo: Option<&str>,
        sha: &str,
        trailers: &[ZavetTrailer],
    ) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        for (seq, t) in trailers.iter().enumerate() {
            sqlx::query(
                "INSERT OR IGNORE INTO zavet_trailers (sha, repo, key, value, decision_id, seq)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )
            .bind(sha)
            .bind(repo)
            .bind(&t.key)
            .bind(&t.value)
            .bind(&t.decision_id)
            .bind(seq as i64)
            .execute(&mut *tx)
            .await?;
            // `Spec:` is the one list-valued key: split it so a lookup is an
            // exact match on one slug (INSERT OR IGNORE keeps a re-walk a no-op).
            if t.key == "spec" {
                for slug in crate::zavet::spec_trailer_slugs(&t.value) {
                    sqlx::query(
                        "INSERT OR IGNORE INTO zavet_trailer_values (sha, repo, key, value)
                         VALUES (?1, ?2, ?3, ?4)",
                    )
                    .bind(sha)
                    .bind(repo)
                    .bind(&t.key)
                    .bind(slug)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// Store one guard event (already attributed by the caller), returning its id.
    pub async fn zavet_record_guard_event(
        &self,
        at: &str,
        repo: Option<&str>,
        decision_id: &str,
        kind: &str,
        file_path: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<String, Error> {
        let id = ulid::Ulid::generate().to_string();
        sqlx::query(
            "INSERT INTO zavet_guard_events (id, at, repo, decision_id, kind, file_path, session_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .bind(&id)
        .bind(at)
        .bind(repo)
        .bind(decision_id)
        .bind(kind)
        .bind(file_path)
        .bind(session_id)
        .execute(&self.pool)
        .await?;
        Ok(id)
    }

    /// One decision with its guards, or `None`.
    pub async fn zavet_decision_get(
        &self,
        repo: &str,
        id: &str,
    ) -> Result<Option<ZavetDecisionRow>, Error> {
        let row = sqlx::query(
            "SELECT repo, id, slug, title, status, path, supersedes, body_md,
                    first_commit, last_commit, created_at, updated_at,
                    source_session, content_hash, origin, verified, corrected_by, links
             FROM zavet_decisions WHERE repo = ?1 AND id = ?2",
        )
        .bind(repo)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let mut decision = row_to_zavet_decision(&row);
        decision.guards = self.zavet_guards_for(repo, id).await?;
        decision.checks = self.zavet_checks_for(repo, "decision", id).await?;
        Ok(Some(decision))
    }

    /// `(key, content_hash, path, first_commit, created_at)` for every captured
    /// decision and spec in `repo` — the identity a bulk re-ingest compares
    /// against, and nothing else. Read-only: no cursor, no stream, nothing to
    /// blank in `nuke`.
    ///
    /// Deliberately not `zavet_decisions_list` + `zavet_specs_list`: those load
    /// every `body_md` and run five further queries for guards, checks, spec
    /// paths and spec links, all of which a hash comparison discards. On this
    /// repo that is ~166 KB of record bodies read to produce ~4 KB of keys.
    ///
    /// The provenance half rides along because a reindex has to compare it too:
    /// a record whose content is unchanged can still be recorded against the
    /// wrong introducing commit, and skipping on content alone is what made
    /// that unrepairable (DIRASH-0032).
    pub async fn zavet_record_identities(
        &self,
        repo: &str,
    ) -> Result<(Vec<ZavetIdentity>, Vec<ZavetIdentity>), Error> {
        let decisions = self
            .zavet_identities(
                "SELECT id AS key, content_hash, path, first_commit, created_at
                 FROM zavet_decisions WHERE repo = ?1",
                repo,
            )
            .await?;
        let specs = self
            .zavet_identities(
                "SELECT slug AS key, content_hash, path, first_commit, created_at
                 FROM zavet_specs WHERE repo = ?1",
                repo,
            )
            .await?;
        Ok((decisions, specs))
    }

    async fn zavet_identities(
        &self,
        sql: &'static str,
        repo: &str,
    ) -> Result<Vec<ZavetIdentity>, Error> {
        let rows = sqlx::query(sql).bind(repo).fetch_all(&self.pool).await?;
        Ok(rows
            .iter()
            .map(|r| ZavetIdentity {
                key: r.get::<String, _>("key"),
                content_hash: r.get::<Option<String>, _>("content_hash"),
                path: r.get::<String, _>("path"),
                first_commit: r.get::<Option<String>, _>("first_commit"),
                created_at: r.get::<Option<String>, _>("created_at"),
            })
            .collect())
    }

    /// Repair a record's first-sight triple: `first_commit`, `created_at` and
    /// the `source_session` that goes with them.
    ///
    /// `kind` selects the table (`"decision"` or `"spec"`); `key` is the
    /// decision id or spec slug. Returns whether a row was actually updated.
    ///
    /// # Why this exists
    ///
    /// `zavet_upsert_*` preserves first-sight fields on conflict, which is right
    /// for the ambient path: a live capture must not overwrite the introducing
    /// commit with whatever edit it just saw. But it also means a record the
    /// ambient poll first met on an *edit* commit keeps that edit as its
    /// recorded "decided at" forever, and no later upsert can lower it. Since
    /// `zavet_sessions_for_decision` and `zavet_commits_for_decision` both join
    /// `artifacts` on `first_commit`, a wrong value there does not merely
    /// misdate the record — it bills `dira zavet why`'s cost to the wrong
    /// session.
    ///
    /// # Why attribution is resolved here rather than passed in
    ///
    /// `source_session` is read from the `artifacts` row for the *new*
    /// `first_commit`, inside the same statement. Repairing the commit while
    /// leaving attribution pointing at a different one would produce a row that
    /// contradicts itself — and that row ships to the cloud over the knowledge
    /// channel, where nothing re-derives it. Sourcing it here is what makes
    /// "`source_session` tracks `first_commit`" structural instead of a
    /// convention a caller can forget.
    ///
    /// This is NOT the ambient-session stamping DIRASH-0028 rejects: that would
    /// invent provenance from whatever session happens to be open during the
    /// reindex. This reads a recorded fact keyed by the commit itself — the same
    /// join the local read path already trusts.
    ///
    /// It writes NULL when `artifacts` has no session for that sha. That does
    /// not contradict DIRASH-0025's "never write NULL when a fallback exists":
    /// the only candidate fallback is a value that provably belongs to a
    /// different commit, which is not a fallback but a lie.
    ///
    /// `touched_seq` is bumped so the correction reaches the cloud.
    pub async fn zavet_repair_provenance(
        &self,
        repo: &str,
        kind: ZavetKind,
        key: &str,
        first_commit: &str,
        created_at: Option<&str>,
    ) -> Result<bool, Error> {
        // Two whole statements rather than one interpolated on a table name —
        // the table and key column differ, and spelling both out keeps the SQL
        // greppable. An exhaustive `match` on [`ZavetKind`] rather than a
        // string with a default arm: a third record kind must not be able to
        // silently update `zavet_decisions`.
        const DECISION: &str = "UPDATE zavet_decisions SET
                first_commit = ?3,
                created_at = ?4,
                source_session = (SELECT a.source_session FROM artifacts a WHERE a.sha = ?3),
                touched_seq = (SELECT COALESCE(MAX(touched_seq), 0) + 1 FROM zavet_decisions)
             WHERE repo = ?1 AND id = ?2";
        const SPEC: &str = "UPDATE zavet_specs SET
                first_commit = ?3,
                created_at = ?4,
                source_session = (SELECT a.source_session FROM artifacts a WHERE a.sha = ?3),
                touched_seq = (SELECT COALESCE(MAX(touched_seq), 0) + 1 FROM zavet_specs)
             WHERE repo = ?1 AND slug = ?2";
        let sql = match kind {
            ZavetKind::Decision => DECISION,
            ZavetKind::Spec => SPEC,
        };
        let res = sqlx::query(sql)
            .bind(repo)
            .bind(key)
            .bind(first_commit)
            .bind(created_at)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    /// All decisions for a repo (with guards), ordered by id. Guards come from
    /// one bulk query grouped in memory, not a per-decision lookup.
    pub async fn zavet_decisions_list(&self, repo: &str) -> Result<Vec<ZavetDecisionRow>, Error> {
        let rows = sqlx::query(
            "SELECT repo, id, slug, title, status, path, supersedes, body_md,
                    first_commit, last_commit, created_at, updated_at,
                    source_session, content_hash, origin, verified, corrected_by, links
             FROM zavet_decisions WHERE repo = ?1 ORDER BY id ASC",
        )
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        let guard_rows = sqlx::query(
            "SELECT decision_id, glob FROM zavet_guards WHERE repo = ?1
             ORDER BY decision_id, glob",
        )
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        let mut guards: HashMap<String, Vec<String>> = HashMap::new();
        for r in &guard_rows {
            guards
                .entry(r.get("decision_id"))
                .or_default()
                .push(r.get("glob"));
        }
        let check_rows = sqlx::query(
            "SELECT subject_key, label, command FROM zavet_checks
             WHERE repo = ?1 AND subject_kind = 'decision' ORDER BY subject_key, seq",
        )
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        let mut checks: HashMap<String, Vec<ZavetCheck>> = HashMap::new();
        for r in &check_rows {
            checks
                .entry(r.get("subject_key"))
                .or_default()
                .push(ZavetCheck {
                    label: r.get("label"),
                    command: r.get("command"),
                });
        }
        Ok(rows
            .iter()
            .map(|row| {
                let mut d = row_to_zavet_decision(row);
                if let Some(g) = guards.remove(&d.id) {
                    d.guards = g;
                }
                if let Some(c) = checks.remove(&d.id) {
                    d.checks = c;
                }
                d
            })
            .collect())
    }

    // ---- knowledge sync selection (M2) — "changed since cursor" windows ----

    /// Decisions touched after `seq`, oldest-touch first, with guards bulk-
    /// joined; each row carries its own `touched_seq` so the caller can
    /// advance the cursor to the window's high-water only after a 2xx.
    pub async fn zavet_decisions_since(
        &self,
        seq: i64,
        limit: i64,
    ) -> Result<Vec<(i64, ZavetDecisionRow)>, Error> {
        let rows = sqlx::query(
            "SELECT repo, id, slug, title, status, path, supersedes, body_md,
                    first_commit, last_commit, created_at, updated_at,
                    source_session, content_hash, origin, verified, corrected_by, links,
                    touched_seq
             FROM zavet_decisions WHERE touched_seq > ?1
             ORDER BY touched_seq ASC LIMIT ?2",
        )
        .bind(seq)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        // Guards for exactly this window, one bulk query grouped in memory
        // (the window spans repos, so the key is (repo, id)).
        let guard_rows = sqlx::query(
            "SELECT g.repo, g.decision_id, g.glob
             FROM zavet_guards g
             JOIN (SELECT repo, id FROM zavet_decisions
                   WHERE touched_seq > ?1 ORDER BY touched_seq ASC LIMIT ?2) w
               ON w.repo = g.repo AND w.id = g.decision_id
             ORDER BY g.repo, g.decision_id, g.glob",
        )
        .bind(seq)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        let mut guards: HashMap<(String, String), Vec<String>> = HashMap::new();
        for r in &guard_rows {
            guards
                .entry((r.get("repo"), r.get("decision_id")))
                .or_default()
                .push(r.get("glob"));
        }
        let check_rows = sqlx::query(
            "SELECT c.repo, c.subject_key, c.label, c.command
             FROM zavet_checks c
             JOIN (SELECT repo, id FROM zavet_decisions
                   WHERE touched_seq > ?1 ORDER BY touched_seq ASC LIMIT ?2) w
               ON w.repo = c.repo AND w.id = c.subject_key
             WHERE c.subject_kind = 'decision'
             ORDER BY c.repo, c.subject_key, c.seq",
        )
        .bind(seq)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        let mut checks: HashMap<(String, String), Vec<ZavetCheck>> = HashMap::new();
        for r in &check_rows {
            checks
                .entry((r.get("repo"), r.get("subject_key")))
                .or_default()
                .push(ZavetCheck {
                    label: r.get("label"),
                    command: r.get("command"),
                });
        }
        Ok(rows
            .iter()
            .map(|row| {
                let mut d = row_to_zavet_decision(row);
                if let Some(g) = guards.remove(&(d.repo.clone(), d.id.clone())) {
                    d.guards = g;
                }
                if let Some(c) = checks.remove(&(d.repo.clone(), d.id.clone())) {
                    d.checks = c;
                }
                (row.get::<i64, _>("touched_seq"), d)
            })
            .collect())
    }

    /// Specs touched after `seq`, oldest-touch first, with paths + decision
    /// links bulk-joined (two child queries for the whole window, grouped in
    /// memory — the window spans repos, so the key is (repo, slug)).
    pub async fn zavet_specs_since(
        &self,
        seq: i64,
        limit: i64,
    ) -> Result<Vec<(i64, ZavetSpecRow)>, Error> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ZAVET_SPEC_COLS}, touched_seq
             FROM zavet_specs WHERE touched_seq > ?1
             ORDER BY touched_seq ASC LIMIT ?2"
        )))
        .bind(seq)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        let path_rows = sqlx::query(
            "SELECT p.repo, p.slug, p.glob
             FROM zavet_spec_paths p
             JOIN (SELECT repo, slug FROM zavet_specs
                   WHERE touched_seq > ?1 ORDER BY touched_seq ASC LIMIT ?2) w
               ON w.repo = p.repo AND w.slug = p.slug
             ORDER BY p.repo, p.slug, p.glob",
        )
        .bind(seq)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        let mut paths: HashMap<(String, String), Vec<String>> = HashMap::new();
        for r in &path_rows {
            paths
                .entry((r.get("repo"), r.get("slug")))
                .or_default()
                .push(r.get("glob"));
        }
        let link_rows = sqlx::query(
            "SELECT d.repo, d.slug, d.decision_id
             FROM zavet_spec_decisions d
             JOIN (SELECT repo, slug FROM zavet_specs
                   WHERE touched_seq > ?1 ORDER BY touched_seq ASC LIMIT ?2) w
               ON w.repo = d.repo AND w.slug = d.slug
             ORDER BY d.repo, d.slug, d.decision_id",
        )
        .bind(seq)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        let mut links: HashMap<(String, String), Vec<String>> = HashMap::new();
        for r in &link_rows {
            links
                .entry((r.get("repo"), r.get("slug")))
                .or_default()
                .push(r.get("decision_id"));
        }
        let check_rows = sqlx::query(
            "SELECT c.repo, c.subject_key, c.label, c.command
             FROM zavet_checks c
             JOIN (SELECT repo, slug FROM zavet_specs
                   WHERE touched_seq > ?1 ORDER BY touched_seq ASC LIMIT ?2) w
               ON w.repo = c.repo AND w.slug = c.subject_key
             WHERE c.subject_kind = 'spec'
             ORDER BY c.repo, c.subject_key, c.seq",
        )
        .bind(seq)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        let mut checks: HashMap<(String, String), Vec<ZavetCheck>> = HashMap::new();
        for r in &check_rows {
            checks
                .entry((r.get("repo"), r.get("subject_key")))
                .or_default()
                .push(ZavetCheck {
                    label: r.get("label"),
                    command: r.get("command"),
                });
        }
        Ok(rows
            .iter()
            .map(|row| {
                let mut s = row_to_zavet_spec(row);
                let key = (s.repo.clone(), s.slug.clone());
                if let Some(p) = paths.remove(&key) {
                    s.paths = p;
                }
                if let Some(d) = links.remove(&key) {
                    s.decisions = d;
                }
                if let Some(c) = checks.remove(&key) {
                    s.checks = c;
                }
                (row.get::<i64, _>("touched_seq"), s)
            })
            .collect())
    }

    /// Trailer rows inserted after `rowid` (the table is insert-only, keyed
    /// `(sha, seq)` — rowid is a valid monotonic cursor), oldest first.
    pub async fn zavet_trailers_since(
        &self,
        rowid: i64,
        limit: i64,
    ) -> Result<Vec<ZavetTrailerSyncRow>, Error> {
        let rows = sqlx::query(
            "SELECT rowid, sha, repo, key, value, decision_id, seq
             FROM zavet_trailers WHERE rowid > ?1
             ORDER BY rowid ASC LIMIT ?2",
        )
        .bind(rowid)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| ZavetTrailerSyncRow {
                rowid: r.get("rowid"),
                sha: r.get("sha"),
                repo: r.get("repo"),
                key: r.get("key"),
                value: r.get("value"),
                decision_id: r.get("decision_id"),
                seq: r.get("seq"),
            })
            .collect())
    }

    /// Guard events after `id` (ULIDs sort lexicographically by time), oldest
    /// first.
    pub async fn zavet_guard_events_since(
        &self,
        id: &str,
        limit: i64,
    ) -> Result<Vec<ZavetGuardEventSyncRow>, Error> {
        let rows = sqlx::query(
            "SELECT id, at, repo, decision_id, kind, file_path, session_id
             FROM zavet_guard_events WHERE id > ?1
             ORDER BY id ASC LIMIT ?2",
        )
        .bind(id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| ZavetGuardEventSyncRow {
                id: r.get("id"),
                at: r.get("at"),
                repo: r.get("repo"),
                decision_id: r.get("decision_id"),
                kind: r.get("kind"),
                file_path: r.get("file_path"),
                session_id: r.get("session_id"),
            })
            .collect())
    }

    /// Distinct commit shas carrying at least one captured trailer for `repo`
    /// — the numerator input of the knowledge capture-ratio stat.
    pub async fn zavet_trailer_shas(&self, repo: &str) -> Result<Vec<String>, Error> {
        let rows = sqlx::query("SELECT DISTINCT sha FROM zavet_trailers WHERE repo = ?1")
            .bind(repo)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.iter().map(|r| r.get("sha")).collect())
    }

    /// Every `(sha, slug)` pair of `Spec:` trailer values recorded for `repo`
    /// (one row per comma-separated item — see `zavet_trailer_values`). The
    /// caller intersects it with the captured spec slugs: only an exact match
    /// counts as a spec citation.
    pub async fn zavet_spec_trailer_values(
        &self,
        repo: &str,
    ) -> Result<Vec<(String, String)>, Error> {
        let rows = sqlx::query(
            "SELECT sha, value FROM zavet_trailer_values WHERE repo = ?1 AND key = 'spec'",
        )
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| (r.get("sha"), r.get("value")))
            .collect())
    }

    /// Every decision in `repo` as [`crate::zavet::lineage`] wants it, ordered
    /// by id. No bodies, guards or checks: the walk needs none of them.
    pub async fn zavet_lineage_nodes(&self, repo: &str) -> Result<Vec<LineageNode>, Error> {
        let rows = sqlx::query(
            "SELECT id, title, status, links FROM zavet_decisions WHERE repo = ?1 ORDER BY id",
        )
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| LineageNode {
                id: r.get("id"),
                title: r.get("title"),
                status: r.get("status"),
                links: links_from_json(r.get("links")),
            })
            .collect())
    }

    /// Checks bound to one decision or spec, in declaration order.
    async fn zavet_checks_for(
        &self,
        repo: &str,
        kind: &str,
        key: &str,
    ) -> Result<Vec<ZavetCheck>, Error> {
        let rows = sqlx::query(
            "SELECT label, command FROM zavet_checks
             WHERE repo = ?1 AND subject_kind = ?2 AND subject_key = ?3 ORDER BY seq",
        )
        .bind(repo)
        .bind(kind)
        .bind(key)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| ZavetCheck {
                label: r.get("label"),
                command: r.get("command"),
            })
            .collect())
    }

    async fn zavet_guards_for(&self, repo: &str, decision_id: &str) -> Result<Vec<String>, Error> {
        let rows = sqlx::query(
            "SELECT glob FROM zavet_guards WHERE repo = ?1 AND decision_id = ?2 ORDER BY glob",
        )
        .bind(repo)
        .bind(decision_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(|r| r.get::<String, _>("glob")).collect())
    }

    /// The distinct session ids evidencing a decision: attributed guard events,
    /// plus the source sessions of commits that reference it via trailers or
    /// that introduced/last-touched the record itself. This is the session set
    /// `zavet why` prices.
    pub async fn zavet_sessions_for_decision(
        &self,
        repo: &str,
        id: &str,
    ) -> Result<Vec<String>, Error> {
        let rows = sqlx::query(
            "SELECT DISTINCT s FROM (
                SELECT session_id AS s FROM zavet_guard_events
                    WHERE repo = ?1 AND decision_id = ?2 AND session_id IS NOT NULL
                UNION
                SELECT a.source_session AS s FROM artifacts a
                    JOIN zavet_trailers t ON t.sha = a.sha
                    WHERE t.repo = ?1 AND t.decision_id = ?2
                      AND a.source_session IS NOT NULL
                UNION
                SELECT a.source_session AS s FROM artifacts a
                    WHERE a.source_session IS NOT NULL AND a.sha IN (
                        SELECT first_commit FROM zavet_decisions
                            WHERE repo = ?1 AND id = ?2 AND first_commit IS NOT NULL
                        UNION
                        SELECT last_commit FROM zavet_decisions
                            WHERE repo = ?1 AND id = ?2 AND last_commit IS NOT NULL
                    )
             ) ORDER BY s",
        )
        .bind(repo)
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(|r| r.get::<String, _>("s")).collect())
    }

    /// Commits linked to a decision (trailer refs plus the record's own
    /// first/last commits), newest first. Commits never captured into
    /// `artifacts` still appear, with only their sha.
    pub async fn zavet_commits_for_decision(
        &self,
        repo: &str,
        id: &str,
    ) -> Result<Vec<ZavetCommitRef>, Error> {
        let rows = sqlx::query(
            "SELECT shas.sha AS sha, a.message AS message, a.authored_at AS authored_at,
                    a.source_session AS source_session
             FROM (
                SELECT DISTINCT sha FROM zavet_trailers
                    WHERE repo = ?1 AND decision_id = ?2
                UNION
                SELECT first_commit AS sha FROM zavet_decisions
                    WHERE repo = ?1 AND id = ?2 AND first_commit IS NOT NULL
                UNION
                SELECT last_commit AS sha FROM zavet_decisions
                    WHERE repo = ?1 AND id = ?2 AND last_commit IS NOT NULL
             ) shas
             LEFT JOIN artifacts a ON a.sha = shas.sha
             ORDER BY a.authored_at DESC, shas.sha",
        )
        .bind(repo)
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(row_to_zavet_commit_ref).collect())
    }

    /// Every trailer of a repo — `(sha, key, value, decision_id)` — for search:
    /// trailers referencing a decision boost that record, and orphan trailers
    /// (the pure micro-decisions) are searchable hits of their own.
    #[allow(clippy::type_complexity)]
    pub async fn zavet_all_trailers(
        &self,
        repo: &str,
    ) -> Result<Vec<(String, String, String, Option<String>)>, Error> {
        let rows =
            sqlx::query("SELECT sha, key, value, decision_id FROM zavet_trailers WHERE repo = ?1")
                .bind(repo)
                .fetch_all(&self.pool)
                .await?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get("sha"),
                    r.get("key"),
                    r.get("value"),
                    r.get("decision_id"),
                )
            })
            .collect())
    }

    /// The most recent trailers for a repo (rowid-descending), for the wiki's
    /// "recent knowledge" chronicle.
    pub async fn zavet_recent_trailers(
        &self,
        repo: &str,
        limit: u32,
    ) -> Result<Vec<(String, String, String)>, Error> {
        let rows = sqlx::query(
            "SELECT sha, key, value FROM zavet_trailers WHERE repo = ?1
             ORDER BY rowid DESC LIMIT ?2",
        )
        .bind(repo)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| (r.get("sha"), r.get("key"), r.get("value")))
            .collect())
    }

    /// Guard-event tallies for a repo (optionally one decision): per kind,
    /// `(total, unattributed)`.
    pub async fn zavet_guard_event_stats(
        &self,
        repo: &str,
        decision_id: Option<&str>,
    ) -> Result<Vec<ZavetGuardStat>, Error> {
        let rows = match decision_id {
            Some(d) => {
                sqlx::query(
                    "SELECT kind, COUNT(*) AS total,
                            SUM(CASE WHEN session_id IS NULL THEN 1 ELSE 0 END) AS unattributed
                     FROM zavet_guard_events WHERE repo = ?1 AND decision_id = ?2
                     GROUP BY kind ORDER BY kind",
                )
                .bind(repo)
                .bind(d)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    "SELECT kind, COUNT(*) AS total,
                            SUM(CASE WHEN session_id IS NULL THEN 1 ELSE 0 END) AS unattributed
                     FROM zavet_guard_events WHERE repo = ?1
                     GROUP BY kind ORDER BY kind",
                )
                .bind(repo)
                .fetch_all(&self.pool)
                .await?
            }
        };
        Ok(rows
            .iter()
            .map(|r| ZavetGuardStat {
                kind: r.get("kind"),
                total: r.get::<i64, _>("total") as u64,
                unattributed: r.get::<i64, _>("unattributed") as u64,
            })
            .collect())
    }

    /// Guard-event tallies for every decision in a repo at once, keyed by
    /// decision id.
    ///
    /// The list views need activity for N decisions; calling
    /// [`Store::zavet_guard_event_stats`] per row would be N queries for what
    /// one `GROUP BY` answers. Covered by `idx_zavet_guard_events_decision`.
    /// Decisions with no events are absent from the map — the caller renders
    /// nothing, which is the honest reading of "no guard has fired here".
    pub async fn zavet_guard_event_stats_by_decision(
        &self,
        repo: &str,
    ) -> Result<HashMap<String, Vec<ZavetGuardStat>>, Error> {
        let rows = sqlx::query(
            "SELECT decision_id, kind, COUNT(*) AS total,
                    SUM(CASE WHEN session_id IS NULL THEN 1 ELSE 0 END) AS unattributed
             FROM zavet_guard_events WHERE repo = ?1
             GROUP BY decision_id, kind ORDER BY decision_id, kind",
        )
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        let mut out: HashMap<String, Vec<ZavetGuardStat>> = HashMap::new();
        for r in &rows {
            out.entry(r.get("decision_id"))
                .or_default()
                .push(ZavetGuardStat {
                    kind: r.get("kind"),
                    total: r.get::<i64, _>("total") as u64,
                    unattributed: r.get::<i64, _>("unattributed") as u64,
                });
        }
        Ok(out)
    }

    /// One session's token totals. `token_usage` rows are never compacted, so
    /// this is the whole of it.
    pub async fn token_totals_for_session(&self, session_id: &str) -> Result<TokenTotals, Error> {
        let row = sqlx::query(concat!(
            "SELECT ",
            token_sum_cols!(),
            " FROM token_usage WHERE session_id = ?1"
        ))
        .bind(session_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(TokenTotals::from_sum_row(&row))
    }

    /// Upsert a living spec captured from `commit_sha`. First-sight fields
    /// (`first_commit`, `created_at`, `source_session`) are preserved on
    /// conflict — provenance stays with the commit that INTRODUCED the spec.
    /// Path globs and decision links are replaced wholesale in the same
    /// transaction (both are derived from the living document).
    pub async fn zavet_upsert_spec(
        &self,
        repo: &str,
        cap: &ZavetSpecCapture,
        commit_sha: &str,
        authored_at: Option<&str>,
        source_session: Option<&str>,
    ) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        Self::upsert_spec_in(&mut tx, repo, cap, commit_sha, authored_at, source_session).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Write a fresh, successful rule-source resolve for `repo` in ONE
    /// transaction (DIRASH-0040). A row whose metadata already matches — and
    /// that is not marked removed — writes nothing. A row that comes back after
    /// a removal has `removed_at` cleared. With `allow_removals`, every stored
    /// row the resolve no longer lists gets `removed_at`; rows are never
    /// deleted. Metadata only: [`RuleSource`](crate::zavet_specs::RuleSource)
    /// carries no text, so none can land here.
    pub async fn zavet_upsert_rule_sources(
        &self,
        repo: &str,
        rules: &[crate::zavet_specs::RuleSource],
        allow_removals: bool,
    ) -> Result<SourcesWritten, Error> {
        let now = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(Error::time)?;
        let mut tx = self.pool.begin().await?;
        let stored = Self::rule_sources_in(&mut tx, repo).await?;
        let by_key: HashMap<(&str, &str), &ZavetRuleSourceRow> = stored
            .iter()
            .map(|r| ((r.kind.as_str(), r.path.as_str()), r))
            .collect();
        let mut out = SourcesWritten::default();
        for r in rules {
            let kind = r.kind.as_str();
            if let Some(prev) = by_key.get(&(kind, r.path.as_str())) {
                if prev.removed_at.is_none() && prev.same_metadata(r) {
                    continue;
                }
            }
            sqlx::query(
                "INSERT INTO zavet_rule_sources
                    (repo, kind, path, oid, version, ratified, last_amended, rule_count,
                     state, reason, overridden, first_seen_at, updated_at, removed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12, NULL)
                 ON CONFLICT(repo, kind, path) DO UPDATE SET
                    oid = excluded.oid,
                    version = excluded.version,
                    ratified = excluded.ratified,
                    last_amended = excluded.last_amended,
                    rule_count = excluded.rule_count,
                    state = excluded.state,
                    reason = excluded.reason,
                    overridden = excluded.overridden,
                    updated_at = excluded.updated_at,
                    removed_at = NULL",
            )
            .bind(repo)
            .bind(kind)
            .bind(&r.path)
            .bind(&r.oid)
            .bind(&r.version)
            .bind(&r.ratified)
            .bind(&r.last_amended)
            .bind(r.rule_count.map(i64::from))
            .bind(r.state.as_str())
            .bind(&r.reason)
            .bind(r.overridden)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
            out.upserted += 1;
        }
        if allow_removals {
            let live: std::collections::HashSet<(&str, &str)> = rules
                .iter()
                .map(|r| (r.kind.as_str(), r.path.as_str()))
                .collect();
            for row in stored.iter().filter(|r| r.removed_at.is_none()) {
                if live.contains(&(row.kind.as_str(), row.path.as_str())) {
                    continue;
                }
                sqlx::query(
                    "UPDATE zavet_rule_sources SET removed_at = ?4
                      WHERE repo = ?1 AND kind = ?2 AND path = ?3",
                )
                .bind(repo)
                .bind(&row.kind)
                .bind(&row.path)
                .bind(&now)
                .execute(&mut *tx)
                .await?;
                out.removed += 1;
            }
        }
        tx.commit().await?;
        Ok(out)
    }

    /// Every rule-source row stored for `repo`, removed ones included, ordered
    /// by `(kind, path)`.
    pub async fn zavet_rule_sources_list(
        &self,
        repo: &str,
    ) -> Result<Vec<ZavetRuleSourceRow>, Error> {
        let mut conn = self.pool.acquire().await?;
        Self::rule_sources_in(&mut conn, repo).await
    }

    /// The paths of `repo`'s rule sources that are still listed — what a sweep
    /// watches beyond the default paths (an override path, once resolved).
    pub async fn zavet_rule_source_paths(&self, repo: &str) -> Result<Vec<String>, Error> {
        let rows = sqlx::query(
            "SELECT DISTINCT path FROM zavet_rule_sources
              WHERE repo = ?1 AND removed_at IS NULL ORDER BY path",
        )
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(|r| r.get("path")).collect())
    }

    async fn rule_sources_in(
        conn: &mut sqlx::SqliteConnection,
        repo: &str,
    ) -> Result<Vec<ZavetRuleSourceRow>, Error> {
        let rows = sqlx::query(
            "SELECT kind, path, oid, version, ratified, last_amended, rule_count, state,
                    reason, overridden, first_seen_at, updated_at, removed_at
               FROM zavet_rule_sources WHERE repo = ?1 ORDER BY kind, path",
        )
        .bind(repo)
        .fetch_all(&mut *conn)
        .await?;
        Ok(rows
            .iter()
            .map(|r| ZavetRuleSourceRow {
                kind: r.get("kind"),
                path: r.get("path"),
                oid: r.get("oid"),
                version: r.get("version"),
                ratified: r.get("ratified"),
                last_amended: r.get("last_amended"),
                rule_count: r
                    .get::<Option<i64>, _>("rule_count")
                    .and_then(|n| u32::try_from(n).ok()),
                state: r.get("state"),
                reason: r.get("reason"),
                overridden: r.get("overridden"),
                first_seen_at: r.get("first_seen_at"),
                updated_at: r.get("updated_at"),
                removed_at: r.get("removed_at"),
            })
            .collect())
    }

    /// [`Store::zavet_upsert_spec`] for many captures in ONE transaction: one
    /// commit (one fsync) for a whole source-unit sweep instead of one per
    /// unit, and a sweep that is all-or-nothing. Writes apply in order, so a
    /// slug may appear twice (first sight, then latest sighting).
    pub async fn zavet_upsert_specs(
        &self,
        repo: &str,
        source_session: Option<&str>,
        writes: &[ZavetSpecWrite<'_>],
    ) -> Result<(), Error> {
        if writes.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        for w in writes {
            Self::upsert_spec_in(
                &mut tx,
                repo,
                w.cap,
                w.commit_sha,
                w.authored_at,
                source_session,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn upsert_spec_in(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        repo: &str,
        cap: &ZavetSpecCapture,
        commit_sha: &str,
        authored_at: Option<&str>,
        source_session: Option<&str>,
    ) -> Result<(), Error> {
        let src = cap.source.as_ref();
        let observed_at = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(Error::time)?;
        // Text never lands locally: strip the full-tier fields before
        // serializing (the text is re-read from the repo at full-tier sync).
        let source_json = src
            .map(|x| serde_json::to_string(&strip_source_text(x)))
            .transpose()
            .map_err(|e| Error::Decode(e.to_string()))?;
        sqlx::query(
            "INSERT INTO zavet_specs
                (repo, slug, title, version, origin, verified, confidence, date,
                 path, body_md, content_hash,
                 first_commit, last_commit, created_at, updated_at, source_session,
                 source_kind, source_state, state_changed_at, source_json,
                 touched_seq)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                     NULLIF(?12, ''), NULLIF(?12, ''), ?13, ?13,
                     CASE WHEN NULLIF(?12, '') IS NULL THEN NULL ELSE ?14 END,
                     ?15, ?16, ?17, ?18,
                     (SELECT COALESCE(MAX(touched_seq), 0) + 1 FROM zavet_specs))
             ON CONFLICT(repo, slug) DO UPDATE SET
                title = excluded.title,
                version = excluded.version,
                origin = excluded.origin,
                verified = excluded.verified,
                confidence = excluded.confidence,
                date = excluded.date,
                path = excluded.path,
                body_md = excluded.body_md,
                content_hash = excluded.content_hash,
                -- A sighting with no commit (a source unit whose resolver
                -- reported none) never blanks a commit already on record.
                last_commit = COALESCE(excluded.last_commit, zavet_specs.last_commit),
                -- First sight is preserved, EXCEPT a row that has none (NULL or
                -- the legacy empty string): the first real commit fills the
                -- whole first-sight triple together, with attribution read from
                -- the `artifacts` row for that commit and never from the
                -- ambient session (DIRASH-0032).
                first_commit = CASE
                    WHEN excluded.first_commit IS NOT NULL
                         AND COALESCE(zavet_specs.first_commit, '') = ''
                        THEN excluded.first_commit
                    ELSE zavet_specs.first_commit END,
                created_at = CASE
                    WHEN excluded.first_commit IS NOT NULL
                         AND COALESCE(zavet_specs.first_commit, '') = ''
                        THEN excluded.created_at
                    ELSE zavet_specs.created_at END,
                source_session = CASE
                    WHEN excluded.first_commit IS NOT NULL
                         AND COALESCE(zavet_specs.first_commit, '') = ''
                        THEN (SELECT a.source_session FROM artifacts a
                              WHERE a.sha = excluded.first_commit)
                    ELSE zavet_specs.source_session END,
                updated_at = excluded.updated_at,
                source_kind = excluded.source_kind,
                source_json = excluded.source_json,
                -- Stamp the observation instant only when the normalised state
                -- actually changed (or first appears); an unchanged re-capture
                -- keeps the original stamp.
                state_changed_at = CASE
                    WHEN zavet_specs.source_state IS NOT excluded.source_state
                        THEN excluded.state_changed_at
                    ELSE zavet_specs.state_changed_at END,
                source_state = excluded.source_state,
                touched_seq = (SELECT COALESCE(MAX(touched_seq), 0) + 1 FROM zavet_specs)",
        )
        .bind(repo)
        .bind(&cap.slug)
        .bind(&cap.title)
        .bind(cap.version)
        .bind(&cap.origin)
        .bind(cap.verified)
        .bind(&cap.confidence)
        .bind(&cap.date)
        .bind(&cap.path)
        .bind(&cap.body_md)
        .bind(&cap.content_hash)
        .bind(commit_sha)
        .bind(authored_at)
        .bind(source_session)
        .bind(src.map(|x| x.kind.as_str()))
        .bind(src.map(|x| x.state.as_str()))
        .bind(src.map(|_| observed_at))
        .bind(source_json)
        .execute(&mut **tx)
        .await?;
        sqlx::query("DELETE FROM zavet_spec_paths WHERE repo = ?1 AND slug = ?2")
            .bind(repo)
            .bind(&cap.slug)
            .execute(&mut **tx)
            .await?;
        for glob in &cap.paths {
            sqlx::query(
                "INSERT OR IGNORE INTO zavet_spec_paths (repo, slug, glob) VALUES (?1, ?2, ?3)",
            )
            .bind(repo)
            .bind(&cap.slug)
            .bind(glob)
            .execute(&mut **tx)
            .await?;
        }
        sqlx::query("DELETE FROM zavet_spec_decisions WHERE repo = ?1 AND slug = ?2")
            .bind(repo)
            .bind(&cap.slug)
            .execute(&mut **tx)
            .await?;
        for id in &cap.decisions {
            sqlx::query(
                "INSERT OR IGNORE INTO zavet_spec_decisions (repo, slug, decision_id)
                 VALUES (?1, ?2, ?3)",
            )
            .bind(repo)
            .bind(&cap.slug)
            .bind(id)
            .execute(&mut **tx)
            .await?;
        }
        replace_checks(tx, repo, "spec", &cap.slug, &cap.checks).await?;
        Ok(())
    }

    /// Every spec slug in `repo` with its source state (`None` for a native
    /// spec). The cheap read for callers that only need identity: no bodies,
    /// no child tables.
    pub async fn zavet_spec_slugs(
        &self,
        repo: &str,
    ) -> Result<Vec<(String, Option<String>)>, Error> {
        let rows = sqlx::query("SELECT slug, source_state FROM zavet_specs WHERE repo = ?1")
            .bind(repo)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .iter()
            .map(|r| (r.get("slug"), r.get("source_state")))
            .collect())
    }

    /// Source-backed units in `repo` counted per `(kind, declared root, state)`
    /// — the census `dira zavet status` and `dira doctor` print, without
    /// loading a single row body.
    pub async fn zavet_source_counts(&self, repo: &str) -> Result<Vec<ZavetSourceCount>, Error> {
        let rows = sqlx::query(
            "SELECT source_kind AS kind,
                    COALESCE(json_extract(source_json, '$.root'), '') AS root,
                    source_state AS state,
                    COUNT(*) AS units
             FROM zavet_specs
             WHERE repo = ?1 AND source_kind IS NOT NULL
             GROUP BY source_kind, root, source_state",
        )
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| ZavetSourceCount {
                kind: r.get("kind"),
                root: r.get("root"),
                state: r.get::<Option<String>, _>("state").unwrap_or_default(),
                units: r.get::<i64, _>("units") as u64,
            })
            .collect())
    }

    /// One spec with its paths and decision links, or `None`.
    pub async fn zavet_spec_get(
        &self,
        repo: &str,
        slug: &str,
    ) -> Result<Option<ZavetSpecRow>, Error> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ZAVET_SPEC_COLS} FROM zavet_specs WHERE repo = ?1 AND slug = ?2"
        )))
        .bind(repo)
        .bind(slug)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let mut spec = row_to_zavet_spec(&row);
        let paths = sqlx::query(
            "SELECT glob FROM zavet_spec_paths WHERE repo = ?1 AND slug = ?2 ORDER BY glob",
        )
        .bind(repo)
        .bind(slug)
        .fetch_all(&self.pool)
        .await?;
        spec.paths = paths.iter().map(|r| r.get::<String, _>("glob")).collect();
        let links = sqlx::query(
            "SELECT decision_id FROM zavet_spec_decisions
             WHERE repo = ?1 AND slug = ?2 ORDER BY decision_id",
        )
        .bind(repo)
        .bind(slug)
        .fetch_all(&self.pool)
        .await?;
        spec.decisions = links
            .iter()
            .map(|r| r.get::<String, _>("decision_id"))
            .collect();
        spec.checks = self.zavet_checks_for(repo, "spec", slug).await?;
        Ok(Some(spec))
    }

    /// All specs for a repo (with paths and decision links), ordered by slug.
    /// Children come from two bulk queries grouped in memory, not per-spec
    /// lookups.
    pub async fn zavet_specs_list(&self, repo: &str) -> Result<Vec<ZavetSpecRow>, Error> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ZAVET_SPEC_COLS} FROM zavet_specs WHERE repo = ?1 ORDER BY slug ASC"
        )))
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        let path_rows = sqlx::query(
            "SELECT slug, glob FROM zavet_spec_paths WHERE repo = ?1 ORDER BY slug, glob",
        )
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        let mut paths: HashMap<String, Vec<String>> = HashMap::new();
        for r in &path_rows {
            paths.entry(r.get("slug")).or_default().push(r.get("glob"));
        }
        let link_rows = sqlx::query(
            "SELECT slug, decision_id FROM zavet_spec_decisions WHERE repo = ?1
             ORDER BY slug, decision_id",
        )
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        let mut links: HashMap<String, Vec<String>> = HashMap::new();
        for r in &link_rows {
            links
                .entry(r.get("slug"))
                .or_default()
                .push(r.get("decision_id"));
        }
        let check_rows = sqlx::query(
            "SELECT subject_key, label, command FROM zavet_checks
             WHERE repo = ?1 AND subject_kind = 'spec' ORDER BY subject_key, seq",
        )
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        let mut checks: HashMap<String, Vec<ZavetCheck>> = HashMap::new();
        for r in &check_rows {
            checks
                .entry(r.get("subject_key"))
                .or_default()
                .push(ZavetCheck {
                    label: r.get("label"),
                    command: r.get("command"),
                });
        }
        Ok(rows
            .iter()
            .map(|row| {
                let mut s = row_to_zavet_spec(row);
                if let Some(p) = paths.remove(&s.slug) {
                    s.paths = p;
                }
                if let Some(d) = links.remove(&s.slug) {
                    s.decisions = d;
                }
                if let Some(c) = checks.remove(&s.slug) {
                    s.checks = c;
                }
                s
            })
            .collect())
    }

    /// The specs that link a decision — the reverse direction, for
    /// `zavet why D-NNNN`. `(slug, title)` pairs, ordered by slug.
    pub async fn zavet_specs_for_decision(
        &self,
        repo: &str,
        decision_id: &str,
    ) -> Result<Vec<(String, Option<String>)>, Error> {
        let rows = sqlx::query(
            "SELECT s.slug AS slug, s.title AS title
             FROM zavet_spec_decisions d
             JOIN zavet_specs s ON s.repo = d.repo AND s.slug = d.slug
             WHERE d.repo = ?1 AND d.decision_id = ?2
             ORDER BY s.slug",
        )
        .bind(repo)
        .bind(decision_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| (r.get("slug"), r.get("title")))
            .collect())
    }

    /// Commits linked to a spec: `Spec: <slug>` trailer commits plus the
    /// spec's own first/last commits, newest first. Commits never captured
    /// into `artifacts` still appear, with only their sha.
    pub async fn zavet_commits_for_spec(
        &self,
        repo: &str,
        slug: &str,
    ) -> Result<Vec<ZavetCommitRef>, Error> {
        let rows = sqlx::query(
            "SELECT shas.sha AS sha, a.message AS message, a.authored_at AS authored_at,
                    a.source_session AS source_session
             FROM (
                SELECT DISTINCT sha FROM zavet_trailer_values
                    WHERE repo = ?1 AND key = 'spec' AND value = ?2
                UNION
                SELECT first_commit AS sha FROM zavet_specs
                    WHERE repo = ?1 AND slug = ?2 AND first_commit IS NOT NULL
                UNION
                SELECT last_commit AS sha FROM zavet_specs
                    WHERE repo = ?1 AND slug = ?2 AND last_commit IS NOT NULL
             ) shas
             LEFT JOIN artifacts a ON a.sha = shas.sha
             ORDER BY a.authored_at DESC, shas.sha",
        )
        .bind(repo)
        .bind(slug)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(row_to_zavet_commit_ref).collect())
    }

    /// The distinct session ids evidencing a spec: source sessions of its
    /// `Spec:`-trailer commits and of the commits that introduced/last touched
    /// the file. The session set `zavet why` prices for a spec.
    pub async fn zavet_sessions_for_spec(
        &self,
        repo: &str,
        slug: &str,
    ) -> Result<Vec<String>, Error> {
        let rows = sqlx::query(
            "SELECT DISTINCT s FROM (
                SELECT a.source_session AS s FROM artifacts a
                    JOIN zavet_trailer_values t ON t.sha = a.sha
                    WHERE t.repo = ?1 AND t.key = 'spec' AND t.value = ?2
                      AND a.source_session IS NOT NULL
                UNION
                SELECT a.source_session AS s FROM artifacts a
                    WHERE a.source_session IS NOT NULL AND a.sha IN (
                        SELECT first_commit FROM zavet_specs
                            WHERE repo = ?1 AND slug = ?2 AND first_commit IS NOT NULL
                        UNION
                        SELECT last_commit FROM zavet_specs
                            WHERE repo = ?1 AND slug = ?2 AND last_commit IS NOT NULL
                    )
             ) ORDER BY s",
        )
        .bind(repo)
        .bind(slug)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(|r| r.get::<String, _>("s")).collect())
    }

    /// Capture-health counters for `dira zavet status`.
    pub async fn zavet_counts(&self, repo: &str) -> Result<ZavetCounts, Error> {
        let d = sqlx::query(
            "SELECT COUNT(*) AS total,
                    SUM(CASE WHEN status = 'active' THEN 1 ELSE 0 END) AS active
             FROM zavet_decisions WHERE repo = ?1",
        )
        .bind(repo)
        .fetch_one(&self.pool)
        .await?;
        let t = sqlx::query("SELECT COUNT(*) AS n FROM zavet_trailers WHERE repo = ?1")
            .bind(repo)
            .fetch_one(&self.pool)
            .await?;
        let g = sqlx::query("SELECT COUNT(*) AS n FROM zavet_guard_events WHERE repo = ?1")
            .bind(repo)
            .fetch_one(&self.pool)
            .await?;
        let s = sqlx::query("SELECT COUNT(*) AS n FROM zavet_specs WHERE repo = ?1")
            .bind(repo)
            .fetch_one(&self.pool)
            .await?;
        Ok(ZavetCounts {
            decisions_total: d.get::<i64, _>("total") as u64,
            decisions_active: d.get::<Option<i64>, _>("active").unwrap_or(0) as u64,
            trailers: t.get::<i64, _>("n") as u64,
            guard_events: g.get::<i64, _>("n") as u64,
            specs_total: s.get::<i64, _>("n") as u64,
        })
    }
}

/// Tighten `path` (and its SQLite `-wal`/`-shm` sidecars) to owner-only `0600`
/// on unix. Best-effort: a missing file or a chmod failure is ignored — this is a
/// hardening step, not a correctness gate. No-op on non-unix targets.
///
/// Windows posture (deliberate, v1): no ACL tightening. The db lives under the
/// per-user data dir (`%APPDATA%\...`), whose default DACL already denies other
/// non-admin users — the same protection profile the peer AI CLIs give their
/// credential files. The db can hold the keychain-fallback device secret, so if
/// the threat model ever tightens, the follow-up is an explicit owner-only
/// security descriptor here (icacls or a Win32 SetSecurityInfo call), not a
/// umask analogue — Windows has none.
#[cfg(unix)]
fn restrict_to_owner_0600(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let perms = std::fs::Permissions::from_mode(0o600);
    for p in [
        path.to_path_buf(),
        with_suffix(path, "-wal"),
        with_suffix(path, "-shm"),
    ] {
        let _ = std::fs::set_permissions(&p, perms.clone());
    }
}

/// Append a suffix to a path's file name (e.g. `dira.db` → `dira.db-wal`).
fn with_suffix(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    std::path::PathBuf::from(s)
}

/// Aggregate token totals over a window (for `dira report`).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TokenTotals {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_create: u64,
    pub est_cost_usd: f64,
}

/// The select list every token-sum query shares, read back by
/// [`TokenTotals::from_sum_row`]. A macro so the queries stay `&'static str`
/// (sqlx refuses SQL built at run time).
macro_rules! token_sum_cols {
    () => {
        "COALESCE(SUM(input),0) i, COALESCE(SUM(output),0) o, \
         COALESCE(SUM(cache_read),0) cr, COALESCE(SUM(cache_create),0) cc, \
         COALESCE(SUM(est_cost),0.0) cost"
    };
}
use token_sum_cols;

impl TokenTotals {
    /// Every token through the pipe: input, output and both cache counts —
    /// what the status compute row and a session's `tokens.total` show.
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_create
    }

    fn from_sum_row(row: &sqlx::sqlite::SqliteRow) -> Self {
        TokenTotals {
            input: row.get::<i64, _>("i") as u64,
            output: row.get::<i64, _>("o") as u64,
            cache_read: row.get::<i64, _>("cr") as u64,
            cache_create: row.get::<i64, _>("cc") as u64,
            est_cost_usd: row.get::<f64, _>("cost"),
        }
    }
}

/// A decision record as parsed from a `.zavet/decisions/*.md` blob at capture
/// time — the input to [`Store::zavet_upsert_decision`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZavetDecisionCapture {
    pub id: String,
    pub slug: Option<String>,
    pub title: Option<String>,
    pub status: Option<String>,
    /// Repo-relative file path.
    pub path: String,
    pub supersedes: Option<String>,
    /// Full record body — local by default; crosses the wire only at the
    /// knowledge channel's consent-gated full tier (M2, `[sync] knowledge =
    /// "full"` + workspace opt-in).
    pub body_md: Option<String>,
    pub guards: Vec<String>,
    /// Git blob sha of the file at the capturing commit.
    pub content_hash: Option<String>,
    /// `recorded` | `reverse-engineered` (frontmatter `origin`).
    pub origin: Option<String>,
    /// Frontmatter `verified`; reverse-engineered records start `false`.
    pub verified: Option<bool>,
    /// Frontmatter `checks:` — how this record's invariants are verified.
    pub checks: Vec<ZavetCheck>,
    /// Frontmatter `corrected-by`: a later decision that corrects one claim in
    /// this one. Unlike `supersedes` (which replaces a record wholesale) the
    /// record stays `active` and keeps its body — recall paths just lead with
    /// the correction. Canonical `D-NNNN`, possibly dangling.
    pub corrected_by: Option<String>,
    /// Every lineage pointer, in declaration order. This is what syncs;
    /// `supersedes` and `corrected_by` hold one each, for local display.
    pub links: Vec<ZavetLink>,
}

/// A pointer from one decision to another.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ZavetLink {
    /// `supersedes` | `superseded-by` | `corrected-by` | `amends`.
    pub kind: String,
    /// Canonical decision id, possibly dangling.
    pub to: String,
}

/// One verification binding: a human label and the command that proves it.
///
/// The command is opaque and framework-agnostic by construction — dira never
/// parses, infers or special-cases a runner, and never executes it. Running
/// checks is `zavet verify`'s job, deliberately: a command read out of a repo
/// must only ever run when a human explicitly asks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZavetCheck {
    /// Human-readable name; falls back to the command when unlabeled.
    pub label: String,
    /// Shell command. Exit 0 is pass — no output format is implied.
    pub command: String,
}

/// A living spec as parsed from a `.zavet/specs/*.md` blob at capture time —
/// the input to [`Store::zavet_upsert_spec`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZavetSpecCapture {
    /// Filename stem — the spec's identity.
    pub slug: String,
    pub title: Option<String>,
    /// Frontmatter `version` (bumped on regeneration); parse defaults to 1.
    pub version: i64,
    /// `designed` | `session` | `reverse-engineered`; parse defaults to the
    /// most skeptical (`reverse-engineered`).
    pub origin: String,
    /// `true` only after a human confirms the spec matches the code.
    pub verified: Option<bool>,
    /// `low` | `med` | `high`; parse defaults to `low`.
    pub confidence: String,
    /// Frontmatter `date` (spec's own last-touched claim), verbatim.
    pub date: Option<String>,
    /// Git pathspecs the spec covers — the staleness domain.
    pub paths: Vec<String>,
    /// Linked decision ids: frontmatter `decisions:` ∪ body D-refs, canonical.
    pub decisions: Vec<String>,
    /// Frontmatter `checks:` — feature-level scenarios proving this spec's
    /// behavior still holds.
    pub checks: Vec<ZavetCheck>,
    /// Repo-relative file path.
    pub path: String,
    /// Full spec body — local by default; never rides `AttestationBatch`
    /// (D-0001) and crosses only the knowledge channel's consent-gated full
    /// tier (M2).
    pub body_md: Option<String>,
    /// Git blob sha of the file at the capturing commit.
    pub content_hash: Option<String>,
    /// Framework provenance for a source-backed unit (slug `<kind>:<id>`);
    /// `None` for native specs. Only the metadata part is ever stored — the
    /// upsert strips requirement/task text, summary and tracker refs.
    pub source: Option<SpecSource>,
}

/// A stored decision row plus its guard globs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZavetDecisionRow {
    pub repo: String,
    pub id: String,
    pub slug: Option<String>,
    pub title: Option<String>,
    pub status: Option<String>,
    pub path: String,
    pub supersedes: Option<String>,
    pub body_md: Option<String>,
    pub first_commit: Option<String>,
    pub last_commit: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub source_session: Option<String>,
    pub content_hash: Option<String>,
    pub origin: Option<String>,
    pub verified: Option<bool>,
    pub corrected_by: Option<String>,
    pub links: Vec<ZavetLink>,
    pub guards: Vec<String>,
    pub checks: Vec<ZavetCheck>,
}

/// One parsed commit trailer (`key` normalized to lowercase; `decision_id` is
/// the first `D-NNNN` referenced in the value, if any).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZavetTrailer {
    pub key: String,
    pub value: String,
    pub decision_id: Option<String>,
}

/// A stored trailer row with its rowid cursor, as selected for knowledge sync.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZavetTrailerSyncRow {
    pub rowid: i64,
    pub sha: String,
    pub repo: Option<String>,
    pub key: String,
    pub value: Option<String>,
    pub decision_id: Option<String>,
    pub seq: i64,
}

/// A stored guard event as selected for knowledge sync (id is the cursor).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZavetGuardEventSyncRow {
    pub id: String,
    pub at: String,
    pub repo: Option<String>,
    pub decision_id: String,
    pub kind: String,
    pub file_path: Option<String>,
    pub session_id: Option<String>,
}

/// A commit linked to a decision (trailer ref or the record's own commits).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZavetCommitRef {
    pub sha: String,
    pub message: Option<String>,
    pub authored_at: Option<String>,
    pub source_session: Option<String>,
}

/// Per-kind guard-event tallies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZavetGuardStat {
    pub kind: String,
    pub total: u64,
    pub unattributed: u64,
}

/// Which zavet record table an operation addresses.
///
/// An enum rather than a `&str` because it selects a *table*: a typo in a
/// stringly-typed version updates the wrong one silently, where this fails to
/// compile. (Distinct from the `kind: &str` parameters elsewhere in this file,
/// where the string is stored *as data* in a `subject_kind` column.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZavetKind {
    Decision,
    Spec,
}

impl std::fmt::Display for ZavetKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ZavetKind::Decision => "decision",
            ZavetKind::Spec => "spec",
        })
    }
}

/// A captured record's identity: what it is, what it held, and where it lived.
///
/// Both halves are load-bearing for a re-ingest's skip check. The hash alone
/// misses a rename — `git mv` keeps the blob oid while `path` (and a spec's
/// `slug`, which is its filename stem) goes stale.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZavetIdentity {
    /// `zavet_decisions.id` or `zavet_specs.slug`.
    pub key: String,
    pub content_hash: Option<String>,
    pub path: String,
    /// The commit currently recorded as having introduced this record, and its
    /// author date. Carried so a reindex can tell a record whose *content* is
    /// current from one whose *provenance* is — they are different questions,
    /// and only comparing the first is what let a wrong introducing commit
    /// survive every subsequent reindex (DIRASH-0032).
    pub first_commit: Option<String>,
    pub created_at: Option<String>,
}

/// Capture-health counters for a repo.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ZavetCounts {
    pub decisions_total: u64,
    pub decisions_active: u64,
    pub trailers: u64,
    pub guard_events: u64,
    pub specs_total: u64,
}

/// One bucket of [`Store::zavet_source_counts`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZavetSourceCount {
    pub kind: String,
    /// The unit's declared source root, repo-relative.
    pub root: String,
    pub state: String,
    pub units: u64,
}

/// One write in a [`Store::zavet_upsert_specs`] batch.
#[derive(Debug, Clone, Copy)]
pub struct ZavetSpecWrite<'a> {
    pub cap: &'a ZavetSpecCapture,
    pub commit_sha: &'a str,
    pub authored_at: Option<&'a str>,
}

/// What one source-refresh pass changed — a [`Store::zavet_upsert_rule_sources`]
/// call, or the daemon's source-unit persist (spec rows). Both follow the same
/// "upsert what was seen, mark the rest removed, never delete" shape.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SourcesWritten {
    /// Rows inserted, updated, or brought back from `removed`.
    pub upserted: usize,
    /// Previously listed rows newly marked removed.
    pub removed: usize,
}

impl SourcesWritten {
    pub fn changed(&self) -> bool {
        self.upserted + self.removed > 0
    }
}

/// A stored framework rule source (`zavet_rule_sources`). Metadata only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZavetRuleSourceRow {
    /// A `RuleSourceKind` word (`other` for one dira does not know).
    pub kind: String,
    pub path: String,
    pub oid: Option<String>,
    pub version: Option<String>,
    pub ratified: Option<String>,
    pub last_amended: Option<String>,
    pub rule_count: Option<u32>,
    /// A `RuleSourceState` word.
    pub state: String,
    pub reason: Option<String>,
    pub overridden: bool,
    pub first_seen_at: String,
    pub updated_at: String,
    pub removed_at: Option<String>,
}

impl ZavetRuleSourceRow {
    /// Whether the row already records everything `r` says.
    fn same_metadata(&self, r: &crate::zavet_specs::RuleSource) -> bool {
        self.oid == r.oid
            && self.version == r.version
            && self.ratified == r.ratified
            && self.last_amended == r.last_amended
            && self.rule_count == r.rule_count
            && self.state == r.state.as_str()
            && self.reason == r.reason
            && self.overridden == r.overridden
    }
}

/// A stored spec row plus its path globs and decision links.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZavetSpecRow {
    pub repo: String,
    pub slug: String,
    pub title: Option<String>,
    pub version: i64,
    pub origin: Option<String>,
    pub verified: Option<bool>,
    pub confidence: Option<String>,
    pub date: Option<String>,
    pub path: String,
    pub body_md: Option<String>,
    pub content_hash: Option<String>,
    pub first_commit: Option<String>,
    pub last_commit: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub source_session: Option<String>,
    pub paths: Vec<String>,
    pub decisions: Vec<String>,
    pub checks: Vec<ZavetCheck>,
    /// Framework provenance and shape for a source-backed unit, rebuilt from
    /// `source_json` with the dedicated columns overlaid (they are the
    /// authoritative `kind` / `state` / `state_changed_at`). Never
    /// carries text — only the metadata tier is stored locally.
    pub source: Option<SpecSource>,
}

/// The `zavet_specs` columns every spec read selects (the row mapper
/// [`row_to_zavet_spec`] reads exactly these).
const ZAVET_SPEC_COLS: &str = "repo, slug, title, version, origin, verified, confidence, date, \
     path, body_md, content_hash, first_commit, last_commit, created_at, updated_at, \
     source_session, source_kind, source_state, state_changed_at, source_json";

/// A copy of `src` with every full-tier (consent-gated) field cleared — what
/// the local store may persist.
fn strip_source_text(src: &SpecSource) -> SpecSource {
    let mut s = src.clone();
    s.requirement_bodies.clear();
    s.task_bodies.clear();
    s.summary_md = None;
    s.tracker_refs.clear();
    s
}

/// Rebuild the stored [`SpecSource`] from a `zavet_specs` row, or `None` for a
/// native spec. A corrupt `source_json` degrades to the bare columns rather
/// than failing the read.
fn row_source(row: &sqlx::sqlite::SqliteRow) -> Option<SpecSource> {
    let kind: Option<String> = row.get("source_kind");
    let kind = kind?;
    let json: Option<String> = row.get("source_json");
    let mut src = json
        .and_then(|j| serde_json::from_str::<SpecSource>(&j).ok())
        .unwrap_or_default();
    if src.id.is_empty() {
        // A corrupt `source_json` still yields the unit id: the slug is
        // `<kind>:<id>`.
        let slug: String = row.get("slug");
        src.id = slug
            .strip_prefix(&format!("{kind}:"))
            .unwrap_or(&slug)
            .to_string();
    }
    src.kind = kind;
    if let Some(state) = row.get::<Option<String>, _>("source_state") {
        src.state = state;
    }
    src.state_changed_at = row.get("state_changed_at");
    Some(src)
}

fn row_to_zavet_spec(row: &sqlx::sqlite::SqliteRow) -> ZavetSpecRow {
    ZavetSpecRow {
        repo: row.get("repo"),
        slug: row.get("slug"),
        title: row.get("title"),
        version: row.get("version"),
        origin: row.get("origin"),
        verified: row.get("verified"),
        confidence: row.get("confidence"),
        date: row.get("date"),
        path: row.get("path"),
        body_md: row.get("body_md"),
        content_hash: row.get("content_hash"),
        first_commit: row.get("first_commit"),
        last_commit: row.get("last_commit"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        source_session: row.get("source_session"),
        paths: Vec::new(),
        decisions: Vec::new(),
        checks: Vec::new(),
        source: row_source(row),
    }
}

/// Replace a record's checks wholesale, mirroring how guards and spec paths
/// are handled: the frontmatter is the sole source of truth, so a removed
/// check must disappear rather than linger. `seq` is the declaration order —
/// the only ordering the author actually expressed.
async fn replace_checks(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    repo: &str,
    kind: &str,
    key: &str,
    checks: &[ZavetCheck],
) -> Result<(), Error> {
    sqlx::query(
        "DELETE FROM zavet_checks WHERE repo = ?1 AND subject_kind = ?2 AND subject_key = ?3",
    )
    .bind(repo)
    .bind(kind)
    .bind(key)
    .execute(&mut **tx)
    .await?;
    for (seq, check) in checks.iter().enumerate() {
        sqlx::query(
            "INSERT OR IGNORE INTO zavet_checks
                (repo, subject_kind, subject_key, seq, label, command)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(repo)
        .bind(kind)
        .bind(key)
        .bind(seq as i64)
        .bind(&check.label)
        .bind(&check.command)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

fn row_to_zavet_commit_ref(row: &sqlx::sqlite::SqliteRow) -> ZavetCommitRef {
    ZavetCommitRef {
        sha: row.get("sha"),
        message: row.get("message"),
        authored_at: row.get::<Option<String>, _>("authored_at").map(display_at),
        source_session: row.get("source_session"),
    }
}

fn links_json(links: &[ZavetLink]) -> String {
    serde_json::to_string(links).unwrap_or_else(|_| "[]".into())
}

fn links_from_json(json: String) -> Vec<ZavetLink> {
    serde_json::from_str(&json).unwrap_or_default()
}

fn row_to_zavet_decision(row: &sqlx::sqlite::SqliteRow) -> ZavetDecisionRow {
    ZavetDecisionRow {
        repo: row.get("repo"),
        id: row.get("id"),
        slug: row.get("slug"),
        title: row.get("title"),
        status: row.get("status"),
        path: row.get("path"),
        supersedes: row.get("supersedes"),
        body_md: row.get("body_md"),
        first_commit: row.get("first_commit"),
        last_commit: row.get("last_commit"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        source_session: row.get("source_session"),
        content_hash: row.get("content_hash"),
        origin: row.get("origin"),
        verified: row.get("verified"),
        corrected_by: row.get("corrected_by"),
        links: links_from_json(row.get("links")),
        guards: Vec::new(),
        checks: Vec::new(),
    }
}

/// Serialize a unit enum to its snake_case wire string for storage.
fn enum_str<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|val| val.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn parse_enum<T: serde::de::DeserializeOwned>(s: &str) -> Result<T, Error> {
    serde_json::from_value(serde_json::Value::String(s.to_string()))
        .map_err(|e| Error::Decode(e.to_string()))
}

/// Map a row from `unsynced_artifacts` to an [`ArtifactRow`], decoding the JSON
/// text columns (`touched_paths`, `blobs`) back to their typed shape. A malformed
/// or NULL JSON column decodes to `None` (best-effort: a decode failure drops just
/// that signal, never the whole row).
fn row_to_artifact_row(row: &sqlx::sqlite::SqliteRow) -> ArtifactRow {
    let touched_paths = row
        .get::<Option<String>, _>("touched_paths")
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok());
    let blobs = row
        .get::<Option<String>, _>("blobs")
        .and_then(|s| serde_json::from_str::<Vec<dira_contract::BlobRef>>(&s).ok());
    ArtifactRow {
        rowid: row.get("rowid"),
        sha: row.get("sha"),
        repo: row.get("repo"),
        git_ref: row.get("git_ref"),
        kind: row.get("kind"),
        authored_at: row.get::<Option<String>, _>("authored_at").map(display_at),
        author_email: row.get("author_email"),
        author_name: row.get("author_name"),
        source_session: row.get("source_session"),
        patch_id: row.get("patch_id"),
        session_change_id: row.get("session_change_id"),
        touched_paths,
        blobs,
    }
}

fn row_to_token_row(row: &sqlx::sqlite::SqliteRow) -> Result<TokenRow, Error> {
    Ok(TokenRow {
        rowid: row.get("rowid"),
        id: row.get("id"),
        request_id: row.get("request_id"),
        session_id: row.get("session_id"),
        project: row.get("project"),
        model: row.get("model"),
        input: row.get::<i64, _>("input") as u64,
        output: row.get::<i64, _>("output") as u64,
        cache_read: row.get::<i64, _>("cache_read") as u64,
        cache_create: row.get::<i64, _>("cache_create") as u64,
        cache_create_1h: row.get::<i64, _>("cache_create_1h") as u64,
        est_cost_usd: row.get::<Option<f64>, _>("est_cost"),
        at: display_at(row.get("at")),
    })
}

/// Session facts the event log does not carry (DIRASH-0052).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionFacts {
    pub lines_added: u32,
    pub lines_removed: u32,
    pub compactions: u32,
    pub files_touched: u32,
}

/// What a hook said about a context compaction. A harness can announce one
/// compaction twice, when it ends and when the session resumes from it, so the
/// two are counted apart and [`SessionFacts::compactions`] is the larger one
/// (DIRASH-0083).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Compaction {
    #[default]
    None,
    /// The compaction finished (Claude Code's `PostCompact`).
    Ended,
    /// The session started again from the compacted context
    /// (`SessionStart` with `source = compact`).
    Resumed,
}

/// The first `YYYY-MM-DD` of an RFC 3339 UTC timestamp, or `None`.
fn utc_day(ts: &str) -> Option<&str> {
    let d = ts.get(..10)?;
    (d.len() == 10 && d.as_bytes()[4] == b'-' && d.as_bytes()[7] == b'-').then_some(d)
}

impl Store {
    /// Record what one hook said about its session, at capture time: lines its
    /// edit/write tool added and removed, a compaction, a touched file (as a
    /// hash of its path). A no-op when there is nothing to record.
    pub async fn record_hook_facts(
        &self,
        session_id: &str,
        lines_added: u32,
        lines_removed: u32,
        compaction: Compaction,
        path_hash: Option<&str>,
    ) -> Result<(), Error> {
        if lines_added > 0 || lines_removed > 0 || compaction != Compaction::None {
            sqlx::query(
                "INSERT INTO session_facts
                   (session_id, lines_added, lines_removed, compactions_ended, compactions_resumed)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(session_id) DO UPDATE SET
                   lines_added = lines_added + excluded.lines_added,
                   lines_removed = lines_removed + excluded.lines_removed,
                   compactions_ended = compactions_ended + excluded.compactions_ended,
                   compactions_resumed = compactions_resumed + excluded.compactions_resumed",
            )
            .bind(session_id)
            .bind(i64::from(lines_added))
            .bind(i64::from(lines_removed))
            .bind(i64::from(compaction == Compaction::Ended))
            .bind(i64::from(compaction == Compaction::Resumed))
            .execute(&self.pool)
            .await?;
        }
        if let Some(h) = path_hash {
            sqlx::query(
                "INSERT OR IGNORE INTO session_paths (session_id, path_hash) VALUES (?1, ?2)",
            )
            .bind(session_id)
            .bind(h)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    /// The facts recorded for a session, `None` when nothing was recorded.
    pub async fn session_facts(&self, session_id: &str) -> Result<Option<SessionFacts>, Error> {
        let row = sqlx::query(
            "SELECT
               (SELECT lines_added FROM session_facts WHERE session_id = ?1) AS la,
               (SELECT lines_removed FROM session_facts WHERE session_id = ?1) AS lr,
               (SELECT MAX(compactions_ended, compactions_resumed) FROM session_facts WHERE session_id = ?1) AS cp,
               (SELECT COUNT(*) FROM session_paths WHERE session_id = ?1) AS ft",
        )
        .bind(session_id)
        .fetch_one(&self.pool)
        .await?;
        let la: Option<i64> = row.get("la");
        let ft: i64 = row.get("ft");
        if la.is_none() && ft == 0 {
            return Ok(None);
        }
        let n = |v: Option<i64>| v.unwrap_or(0).clamp(0, i64::from(u32::MAX)) as u32;
        Ok(Some(SessionFacts {
            lines_added: n(la),
            lines_removed: n(row.get("lr")),
            compactions: n(row.get("cp")),
            files_touched: n(Some(ft)),
        }))
    }

    /// [`Self::session_facts`] for many sessions in one query. Sessions with
    /// nothing recorded are absent from the map.
    pub async fn session_facts_many(
        &self,
        session_ids: &[&str],
    ) -> Result<std::collections::HashMap<String, SessionFacts>, Error> {
        let ids = serde_json::to_string(session_ids).unwrap_or_else(|_| "[]".into());
        let rows = sqlx::query(
            "WITH ids(session_id) AS (SELECT value FROM json_each(?1)) \
             SELECT ids.session_id AS sid, f.lines_added AS la, f.lines_removed AS lr, \
                    MAX(f.compactions_ended, f.compactions_resumed) AS cp, \
                    (SELECT COUNT(*) FROM session_paths p WHERE p.session_id = ids.session_id) AS ft \
             FROM ids LEFT JOIN session_facts f ON f.session_id = ids.session_id",
        )
        .bind(ids)
        .fetch_all(&self.pool)
        .await?;
        let n = |v: Option<i64>| v.unwrap_or(0).clamp(0, i64::from(u32::MAX)) as u32;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let la: Option<i64> = r.get("la");
                let ft: i64 = r.get("ft");
                (la.is_some() || ft > 0).then(|| {
                    (
                        r.get::<String, _>("sid"),
                        SessionFacts {
                            lines_added: n(la),
                            lines_removed: n(r.get("lr")),
                            compactions: n(r.get("cp")),
                            files_touched: n(Some(ft)),
                        },
                    )
                })
            })
            .collect())
    }

    /// Record what an acknowledged batch carried, per UTC day and repo, and
    /// mark those days as changed so their `DayRollup` is (re-)sent. Keyed by
    /// the wire ids, so a re-sent row replaces itself. Old days are pruned by
    /// [`Self::prune_day_rollups`].
    pub async fn record_acked_batch(
        &self,
        batch: &dira_contract::AttestationBatch,
    ) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        let mut days: std::collections::BTreeSet<(String, String)> = Default::default();
        // A batch that restates windows (a meeting re-decompose)
        // replaces this device's intervals inside its region (the windows plus
        // its intervals' spans), possibly under new ids. Exactly as the cloud
        // clips the device's claims (cloud D-0087): every stored row
        // overlapping the region is dropped and its parts outside the region
        // put back, prorated and renamed by `clip_outside`, and their days
        // marked dirty. Clipping the same way keeps the day rollup equal to the
        // cloud's claims; a whole-row delete would sign less than the cloud
        // holds. Candidates are found as instants (RFC 3339 text with fractional
        // seconds does not sort as time), then tested in unix ms like the cloud.
        let region = crate::sync::meetings::restated_region(batch);
        if let (Some(first), Some(last)) = (region.first(), region.last()) {
            let rfc = |ms: i64| {
                OffsetDateTime::from_unix_timestamp_nanos(ms as i128 * 1_000_000)
                    .ok()
                    .and_then(|t| t.format(&Rfc3339).ok())
            };
            let (Some(lo), Some(hi)) = (rfc(first.0), rfc(last.1)) else {
                return Err(Error::Time("restated region out of range".into()));
            };
            let candidates = sqlx::query(
                "SELECT id, day, repo, human_seconds, session_id, started_at, ended_at \
                 FROM day_intervals \
                 WHERE julianday(started_at) < julianday(?1) \
                 AND julianday(ended_at) > julianday(?2)",
            )
            .bind(&hi)
            .bind(&lo)
            .fetch_all(&mut *tx)
            .await?;
            let ms = |t: &str| {
                OffsetDateTime::parse(t, &Rfc3339)
                    .ok()
                    .map(crate::sync::meetings::unix_ms)
            };
            for r in candidates {
                let (id, started_at, ended_at): (String, String, String) =
                    (r.get("id"), r.get("started_at"), r.get("ended_at"));
                let (Some(s), Some(e)) = (ms(&started_at), ms(&ended_at)) else {
                    continue;
                };
                if !region.iter().any(|&(a, b)| s < b && e > a) {
                    continue;
                }
                let (day, repo, session): (String, String, String) =
                    (r.get("day"), r.get("repo"), r.get("session_id"));
                let human: i64 = r.get("human_seconds");
                sqlx::query("DELETE FROM day_intervals WHERE id = ?1")
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
                days.insert((day, repo.clone()));
                for (pid, x, y, secs) in
                    crate::sync::meetings::clip_outside(&id, s, e, human.max(0) as u64, &region)
                {
                    let keep = |at_ms: i64, orig: &str, orig_ms: i64| {
                        if at_ms == orig_ms {
                            Some(orig.to_string())
                        } else {
                            rfc(at_ms)
                        }
                    };
                    let (Some(ps), Some(pe)) = (keep(x, &started_at, s), keep(y, &ended_at, e))
                    else {
                        continue;
                    };
                    let Some(pday) = utc_day(&ps).map(str::to_string) else {
                        continue;
                    };
                    sqlx::query(
                        "INSERT OR REPLACE INTO day_intervals \
                         (id, day, repo, human_seconds, session_id, started_at, ended_at) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    )
                    .bind(&pid)
                    .bind(&pday)
                    .bind(&repo)
                    .bind(secs as i64)
                    .bind(&session)
                    .bind(&ps)
                    .bind(&pe)
                    .execute(&mut *tx)
                    .await?;
                    days.insert((pday, repo.clone()));
                }
            }
        }
        for i in &batch.intervals {
            let Some(day) = utc_day(&i.started_at) else {
                continue;
            };
            let repo = i.repo_canonical.clone().unwrap_or_default();
            // A late hook can split an interval this device already sent into
            // two new ones. The stale wider row would otherwise be summed with
            // them, so this session's stored intervals that overlap the new one
            // are replaced, and their days re-sent.
            let replaced = sqlx::query(
                "DELETE FROM day_intervals WHERE id != ?1 \
                 AND julianday(started_at) < julianday(?2) \
                 AND julianday(ended_at) > julianday(?3) RETURNING day, repo",
            )
            .bind(&i.id)
            .bind(&i.ended_at)
            .bind(&i.started_at)
            .fetch_all(&mut *tx)
            .await?;
            for r in replaced {
                days.insert((r.get("day"), r.get("repo")));
            }
            sqlx::query(
                "INSERT OR REPLACE INTO day_intervals \
                 (id, day, repo, human_seconds, session_id, started_at, ended_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .bind(&i.id)
            .bind(day)
            .bind(&repo)
            .bind(i.human_seconds as i64)
            .bind(&i.source_session)
            .bind(&i.started_at)
            .bind(&i.ended_at)
            .execute(&mut *tx)
            .await?;
            days.insert((day.to_string(), repo));
        }
        for s in &batch.sessions {
            let Some(day) = utc_day(&s.started_at) else {
                continue;
            };
            let repo = s.repo_canonical.clone().unwrap_or_default();
            // A re-sent rollup can move its session to another day or repo (a
            // partial without a repo, then a final with one). The day it leaves
            // changes too.
            if let Some(old) =
                sqlx::query("SELECT day, repo FROM day_sessions WHERE session_id = ?1")
                    .bind(&s.session_id)
                    .fetch_optional(&mut *tx)
                    .await?
            {
                days.insert((old.get("day"), old.get("repo")));
            }
            sqlx::query(
                "INSERT OR REPLACE INTO day_sessions (session_id, day, repo, agent_wall_seconds, prompts)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .bind(&s.session_id)
            .bind(day)
            .bind(&repo)
            .bind(s.agent_wall_seconds as i64)
            .bind(s.prompts.unwrap_or(0) as i64)
            .execute(&mut *tx)
            .await?;
            days.insert((day.to_string(), repo));
        }
        for t in &batch.token_usage {
            let Some(day) = utc_day(&t.at) else {
                continue;
            };
            let repo = t.repo_canonical.clone().unwrap_or_default();
            sqlx::query(
                "INSERT OR REPLACE INTO day_tokens
                   (id, day, repo, model, input, output, cache_read, cache_create, est_cost_usd)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .bind(&t.id)
            .bind(day)
            .bind(&repo)
            .bind(&t.model)
            .bind(t.input as i64)
            .bind(t.output as i64)
            .bind(t.cache_read as i64)
            .bind(t.cache_create as i64)
            .bind(t.est_cost_usd)
            .execute(&mut *tx)
            .await?;
            days.insert((day.to_string(), repo));
        }
        for a in &batch.artifacts {
            if a.kind != dira_contract::ArtifactKind::Commit {
                continue;
            }
            let Some(day) = a.authored_at.as_deref().and_then(utc_day) else {
                continue;
            };
            let repo = a.repo_canonical.clone().unwrap_or_default();
            sqlx::query("INSERT OR IGNORE INTO day_commits (sha, repo, day) VALUES (?1, ?2, ?3)")
                .bind(&a.sha)
                .bind(&repo)
                .bind(day)
                .execute(&mut *tx)
                .await?;
            days.insert((day.to_string(), repo));
        }
        for (day, repo) in &days {
            sqlx::query(
                "INSERT INTO day_rollup_state (day, repo, revision, dirty) VALUES (?1, ?2, 0, 1)
                 ON CONFLICT(day, repo) DO UPDATE SET dirty = 1",
            )
            .bind(day)
            .bind(repo)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Drop day-rollup state older than 40 days. Run from the hourly
    /// maintenance sweep, not per acknowledged batch.
    pub async fn prune_day_rollups(&self) -> Result<u64, Error> {
        let mut tx = self.pool.begin().await?;
        let mut removed = 0;
        for sql in [
            "DELETE FROM day_intervals WHERE day < date('now', '-40 days')",
            "DELETE FROM day_sessions WHERE day < date('now', '-40 days')",
            "DELETE FROM day_tokens WHERE day < date('now', '-40 days')",
            "DELETE FROM day_commits WHERE day < date('now', '-40 days')",
            "DELETE FROM day_rollup_state WHERE day < date('now', '-40 days')",
        ] {
            removed += sqlx::query(sql).execute(&mut *tx).await?.rows_affected();
        }
        tx.commit().await?;
        Ok(removed)
    }

    /// Whether any day's rollup changed since it was last sent.
    pub async fn has_pending_day_rollups(&self) -> Result<bool, Error> {
        let (n,): (i64,) =
            sqlx::query_as("SELECT EXISTS(SELECT 1 FROM day_rollup_state WHERE dirty = 1)")
                .fetch_one(&self.pool)
                .await?;
        Ok(n != 0)
    }

    /// The `DayRollup`s of days that changed since they were last sent, oldest
    /// first, at most `limit`. Four grouped reads over the same set of dirty
    /// days, in one read transaction, whatever the number of days.
    pub async fn pending_day_rollups(
        &self,
        limit: u32,
    ) -> Result<Vec<dira_contract::DayRollup>, Error> {
        use sha2::{Digest, Sha256};
        use std::collections::BTreeMap;
        type Key = (String, String);

        #[derive(Default)]
        struct Acc {
            revision: i64,
            ids: Vec<String>,
            human: i64,
            sessions: i64,
            agent: i64,
            prompts: i64,
            commits: i64,
            tokens: Vec<dira_contract::DayTokens>,
            cost: Option<f64>,
        }

        // The dirty days this call reports: every read below starts with the
        // same `k` CTE, so all four see the same set of days.
        let limit = i64::from(limit);
        let mut tx = self.pool.begin().await?;
        let mut days: BTreeMap<Key, Acc> = BTreeMap::new();

        for r in sqlx::query("WITH k AS (SELECT day, repo, revision FROM day_rollup_state WHERE dirty = 1 ORDER BY day, repo LIMIT ?1) SELECT day, repo, revision FROM k")
            .bind(limit)
            .fetch_all(&mut *tx)
            .await?
        {
            days.entry((r.get("day"), r.get("repo"))).or_default().revision = r.get("revision");
        }
        if days.is_empty() {
            tx.commit().await?;
            return Ok(Vec::new());
        }
        for r in sqlx::query("WITH k AS (SELECT day, repo, revision FROM day_rollup_state WHERE dirty = 1 ORDER BY day, repo LIMIT ?1) SELECT i.day, i.repo, i.id, i.human_seconds FROM day_intervals i \
             JOIN k ON k.day = i.day AND k.repo = i.repo ORDER BY i.day, i.repo, i.id")
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?
        {
            if let Some(a) = days.get_mut(&(r.get("day"), r.get("repo"))) {
                a.ids.push(r.get("id"));
                a.human += r.get::<i64, _>("human_seconds").max(0);
            }
        }
        for r in sqlx::query("WITH k AS (SELECT day, repo, revision FROM day_rollup_state WHERE dirty = 1 ORDER BY day, repo LIMIT ?1) SELECT s.day, s.repo, COUNT(*) AS n, SUM(s.agent_wall_seconds) AS agent, \
             SUM(s.prompts) AS prompts FROM day_sessions s \
             JOIN k ON k.day = s.day AND k.repo = s.repo GROUP BY s.day, s.repo")
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?
        {
            if let Some(a) = days.get_mut(&(r.get("day"), r.get("repo"))) {
                a.sessions = r.get("n");
                a.agent = r.get::<Option<i64>, _>("agent").unwrap_or(0);
                a.prompts = r.get::<Option<i64>, _>("prompts").unwrap_or(0);
            }
        }
        for r in sqlx::query("WITH k AS (SELECT day, repo, revision FROM day_rollup_state WHERE dirty = 1 ORDER BY day, repo LIMIT ?1) SELECT c.day, c.repo, COUNT(*) AS n FROM day_commits c \
             JOIN k ON k.day = c.day AND k.repo = c.repo GROUP BY c.day, c.repo")
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?
        {
            if let Some(a) = days.get_mut(&(r.get("day"), r.get("repo"))) {
                a.commits = r.get("n");
            }
        }
        for r in sqlx::query("WITH k AS (SELECT day, repo, revision FROM day_rollup_state WHERE dirty = 1 ORDER BY day, repo LIMIT ?1) SELECT t.day, t.repo, t.model, SUM(t.input) AS i, SUM(t.output) AS o, \
             SUM(t.cache_read) AS cr, SUM(t.cache_create) AS cc, SUM(t.est_cost_usd) AS cost \
             FROM day_tokens t JOIN k ON k.day = t.day AND k.repo = t.repo \
             GROUP BY t.day, t.repo, t.model ORDER BY t.day, t.repo, t.model")
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?
        {
            if let Some(a) = days.get_mut(&(r.get("day"), r.get("repo"))) {
                if let Some(c) = r.get::<Option<f64>, _>("cost") {
                    *a.cost.get_or_insert(0.0) += c;
                }
                a.tokens.push(dira_contract::DayTokens {
                    model: r.get("model"),
                    input: r.get::<i64, _>("i").max(0) as u64,
                    output: r.get::<i64, _>("o").max(0) as u64,
                    cache_read: r.get::<i64, _>("cr").max(0) as u64,
                    cache_create: r.get::<i64, _>("cc").max(0) as u64,
                });
            }
        }
        tx.commit().await?;

        Ok(days
            .into_iter()
            .map(|((day, repo), a)| {
                let digest = Sha256::digest(a.ids.join("\n").as_bytes());
                dira_contract::DayRollup {
                    day,
                    repo_canonical: (!repo.is_empty()).then_some(repo),
                    workspace_hint: None,
                    human_seconds: a.human as u64,
                    agent_wall_seconds: a.agent.max(0) as u64,
                    sessions: a.sessions.max(0) as u32,
                    prompts: a.prompts.max(0) as u64,
                    commits: a.commits.max(0) as u32,
                    tokens: a.tokens,
                    est_cost_usd: a.cost,
                    interval_count: a.ids.len() as u32,
                    interval_digest: hex::encode(digest),
                    revision: a.revision.max(0) as u32,
                }
            })
            .collect())
    }

    /// Record that these days' rollups were acknowledged: clear the change
    /// mark and advance the revision the next send of each will carry.
    pub async fn mark_day_rollups_sent(
        &self,
        keys: &[(String, Option<String>)],
    ) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        for (day, repo) in keys {
            sqlx::query(
                "UPDATE day_rollup_state SET dirty = 0, revision = revision + 1 WHERE day = ?1 AND repo = ?2",
            )
            .bind(day)
            .bind(repo.clone().unwrap_or_default())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

fn row_to_event(row: &sqlx::sqlite::SqliteRow) -> Result<RawEvent, Error> {
    let harness: String = row.get("harness");
    let kind: String = row.get("kind");
    Ok(RawEvent {
        id: row.get("id"),
        at: row.try_get::<StoredAt, _>("at")?.0,
        session_id: row.get("session_id"),
        harness: parse_enum::<Harness>(&harness)?,
        kind: parse_enum::<EventKind>(&kind)?,
        cwd: row.get("cwd"),
        project: row.get("project"),
        identity_email: row.get("identity_email"),
        branch: row.get("branch"),
        tool: row.get("tool"),
        label: row.get("label"),
        activity: row.get("activity"),
        note: row.get("note"),
        spec: row.get("spec"),
        lineage: crate::model::Lineage {
            host_session: row.get("host_session"),
            workspace: row.get("workspace"),
            spawned: row.get("spawned"),
            parent_session: row.get("parent_session"),
            trigger: row
                .get::<Option<String>, _>("trigger")
                .as_deref()
                .and_then(crate::orchestration::parse_trigger),
            trigger_name: row.get("trigger_name"),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::EventKind;

    fn ev(id: &str, kind: EventKind) -> RawEvent {
        RawEvent {
            id: id.to_string(),
            at: OffsetDateTime::UNIX_EPOCH,
            session_id: "s1".to_string(),
            harness: Harness::ClaudeCode,
            kind,
            cwd: None,
            project: Some("github.com/acme/api".to_string()),
            identity_email: Some("dev@example.com".to_string()),
            branch: None,
            tool: None,
            label: None,
            activity: None,
            note: None,
            spec: None,
            lineage: Default::default(),
        }
    }

    fn dir_snapshot(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }

    /// `open_readonly` must never write, on a WAL-mode database that already
    /// exists: no `-wal`/`-shm` sidecars, no journal/synchronous pragma
    /// writes — a real `--print` snapshot comparison would fail on any of
    /// those. It still has to be able to read what's there.
    #[tokio::test]
    async fn open_readonly_leaves_no_trace_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "dira-open-readonly-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.db");

        // A real migrated WAL-mode store, exactly as the daemon leaves one.
        // Force a checkpoint before dropping it: `open_readonly`'s
        // `immutable(true)` tells SQLite the file will never change, which
        // per SQLite's own docs means it never looks at a WAL — so unless
        // the write is checkpointed into the *main* file first, an
        // immutable read sees a stale (possibly schema-less) snapshot. A
        // clean pool close eventually checkpoints too, but asynchronously
        // and on no promised schedule, which would make this a flaky race
        // rather than a deterministic check.
        let store = Store::open(&path).await.unwrap();
        store.meta_set("k", "v").await.unwrap();
        store.wal_checkpoint_truncate().await.unwrap();
        drop(store);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let before = dir_snapshot(&dir);

        let ro = Store::open_readonly(&path).await.unwrap();
        let got = ro.meta_get("k").await.unwrap();
        assert_eq!(got.as_deref(), Some("v"));
        drop(ro);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let after = dir_snapshot(&dir);
        assert_eq!(
            before, after,
            "open_readonly must not create any sidecar file"
        );
    }

    /// A database last written by a NEWER binary records a migration this one
    /// has never heard of. `Store::open` must refuse — strict validation is
    /// deliberate (DIRASH-0035) — but with an error that names the recovery
    /// path, not sqlx's bare `VersionMissing(<number>)`.
    #[tokio::test]
    async fn opening_a_newer_schema_refuses_with_an_actionable_error() {
        let dir = std::env::temp_dir().join(format!(
            "dira-newer-schema-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.db");

        // Migrate a real store, then stamp a future migration version into
        // `_sqlx_migrations` the way a newer binary would have.
        let store = Store::open(&path).await.unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations \
             (version, description, installed_on, success, checksum, execution_time) \
             VALUES (99999999999999, 'from the future', CURRENT_TIMESTAMP, 1, x'00', 0)",
        )
        .execute(&store.pool)
        .await
        .unwrap();
        store.wal_checkpoint_truncate().await.unwrap();
        drop(store);

        let err = match Store::open(&path).await {
            Ok(_) => panic!("must refuse to open a newer schema"),
            Err(e) => e,
        };
        match &err {
            Error::SchemaNewer { version, db } => {
                assert_eq!(*version, 99_999_999_999_999);
                assert!(db.contains("test.db"));
            }
            other => panic!("expected SchemaNewer, got {other:?}"),
        }
        let msg = err.to_string();
        assert!(msg.contains("newer dira"), "names the cause: {msg}");
        assert!(msg.contains("dira update"), "names the recovery: {msg}");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A missing file must fail, not be created — `open` creates on demand,
    /// `open_readonly` is exclusively for probing something that may or may
    /// not already exist.
    #[tokio::test]
    async fn open_readonly_does_not_create_a_missing_file() {
        let dir = std::env::temp_dir().join(format!(
            "dira-open-readonly-missing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("never-created.db");

        assert!(Store::open_readonly(&path).await.is_err());
        assert!(!path.exists(), "open_readonly must not create the file");
    }

    #[tokio::test]
    async fn append_and_read_roundtrips() {
        let store = Store::open_in_memory().await.unwrap();
        store
            .append(&ev("01A", EventKind::SessionStart))
            .await
            .unwrap();
        store
            .append(&ev("01B", EventKind::UserPrompt))
            .await
            .unwrap();
        let all = store.events_since(None).await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].kind, EventKind::SessionStart);
        assert_eq!(all[1].project.as_deref(), Some("github.com/acme/api"));
    }

    #[tokio::test]
    async fn a_trigger_roundtrips_and_is_stamped_on_a_stored_event_once() {
        use dira_contract::SessionTrigger;
        let store = Store::open_in_memory().await.unwrap();
        let plain = ev("e1", EventKind::Stop);
        let mut born = ev("e2", EventKind::SessionStart);
        born.lineage.trigger = Some(SessionTrigger::Scheduled);
        born.lineage.trigger_name = Some("nightly".into());
        store.append(&plain).await.unwrap();
        store.append(&born).await.unwrap();

        // The transcript pass runs after the append: stamp the stored row.
        store
            .set_event_trigger("e1", SessionTrigger::Scheduled, Some("first"))
            .await
            .unwrap();
        // Never rewritten once set.
        store
            .set_event_trigger("e1", SessionTrigger::Scheduled, Some("second"))
            .await
            .unwrap();

        let all = store.events_since(None).await.unwrap();
        assert_eq!(all[0].lineage.trigger, Some(SessionTrigger::Scheduled));
        assert_eq!(all[0].lineage.trigger_name.as_deref(), Some("first"));
        assert_eq!(all[1].lineage, born.lineage);
    }

    #[tokio::test]
    async fn lineage_roundtrips_and_resolves_the_spawning_session() {
        let store = Store::open_in_memory().await.unwrap();
        let mut spawn = ev("01A", EventKind::PostTool);
        spawn.session_id = "orch".into();
        spawn.lineage.workspace = Some("0123456789abcdef".into());
        spawn.lineage.spawned = Some("local_child".into());
        store.append(&spawn).await.unwrap();
        let mut child = ev("01B", EventKind::SessionStart);
        child.session_id = "kid".into();
        child.lineage.host_session = Some("local_child".into());
        child.lineage.parent_session = Some("orch".into());
        store.append(&child).await.unwrap();

        let all = store.events_since(None).await.unwrap();
        assert_eq!(all[0].lineage, spawn.lineage);
        assert_eq!(all[1].lineage, child.lineage);
        assert_eq!(
            store
                .session_that_spawned("local_child")
                .await
                .unwrap()
                .as_deref(),
            Some("orch")
        );
        assert_eq!(
            store.session_that_spawned("local_other").await.unwrap(),
            None
        );
    }

    /// The containment invariant for `dira doctor --probe`, asserted at the one
    /// boundary every read crosses.
    ///
    /// A probe row must be invisible to the sync batch, the backlog count, the
    /// hydrate replay, the gap-anchor seed and compaction — so it cannot reach
    /// the cloud, skew a count, anchor a counted gap, or be immortalised into a
    /// rollup no prefix filter can reach. Only `session_event_count` (the
    /// probe's own oracle) and the deletes may see it.
    #[tokio::test]
    async fn a_capture_probe_row_is_invisible_to_every_read() {
        let store = Store::open_in_memory().await.unwrap();
        let probe_id = format!("{}01PROBE", crate::model::PROBE_SESSION_PREFIX);

        // Two prompts a counted gap apart, so the session actually accrues time
        // and would be rolled up by `compact` — otherwise the rollup assertion
        // below passes vacuously.
        for (id, secs) in [("01A", 10), ("01C", 70)] {
            let mut real = ev(id, EventKind::UserPrompt);
            real.at = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(secs);
            store.append(&real).await.unwrap();
        }
        // The same shape in every respect — `user_prompt` is exactly what
        // `human_signal_seed` selects — differing only in the session id.
        for (id, secs) in [("01B", 11), ("01D", 71)] {
            let mut probe = ev(id, EventKind::UserPrompt);
            probe.session_id = probe_id.clone();
            probe.at = OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(secs);
            store.append(&probe).await.unwrap();
        }

        let only_real = |evs: Vec<RawEvent>| {
            assert!(
                !evs.iter()
                    .any(|e| crate::model::is_probe_session(&e.session_id)),
                "probe row leaked: {evs:?}"
            );
            assert_eq!(evs.len(), 2, "expected both real rows: {evs:?}");
        };
        only_real(store.events_since(None).await.unwrap());
        only_real(
            store
                .events_since(Some(OffsetDateTime::UNIX_EPOCH))
                .await
                .unwrap(),
        );
        only_real(store.events_between(None, "01Z").await.unwrap());
        only_real(store.events_between(Some("019"), "01Z").await.unwrap());
        only_real(
            store
                .events_for_sessions(&["s1".into(), probe_id.clone()], "01Z")
                .await
                .unwrap(),
        );
        only_real(
            store
                .human_signal_seed(
                    Some("01Z"),
                    OffsetDateTime::UNIX_EPOCH,
                    OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(120),
                )
                .await
                .unwrap(),
        );

        assert_eq!(store.count_events_after(None).await.unwrap(), 2);
        assert_eq!(store.count_events_after(Some("019")).await.unwrap(), 2);

        // The upper bound is deliberately unfiltered, so the cursor can move
        // past a probe id instead of stalling behind a ghost.
        assert_eq!(store.max_event_id().await.unwrap().as_deref(), Some("01D"));

        // The probe's own oracle DOES see it — that is how `verify` decides
        // whether the row landed.
        assert_eq!(store.session_event_count(&probe_id).await.unwrap(), 2);
        assert_eq!(store.session_event_count("s1").await.unwrap(), 2);

        // A rollup outlives the events it summarises and no prefix filter can
        // reach it, so compaction is the one place a leak would be permanent.
        // Both sessions are identical apart from the id and both accrue counted
        // time, so a missing filter here would roll up two sessions, not one.
        store
            .compact(
                Some("01Z"),
                OffsetDateTime::UNIX_EPOCH + time::Duration::days(1),
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(store.timeline().await.unwrap().1.sessions.len(), 1);
    }

    /// `delete_probe_events` clears leaked probe rows and nothing else.
    #[tokio::test]
    async fn delete_probe_events_removes_only_probe_rows() {
        let store = Store::open_in_memory().await.unwrap();
        let probe_id = format!("{}01PROBE", crate::model::PROBE_SESSION_PREFIX);

        store
            .append(&ev("01A", EventKind::UserPrompt))
            .await
            .unwrap();
        let mut probe = ev("01B", EventKind::UserPrompt);
        probe.session_id = probe_id.clone();
        store.append(&probe).await.unwrap();

        assert_eq!(store.delete_probe_events().await.unwrap(), 1);
        assert_eq!(store.session_event_count(&probe_id).await.unwrap(), 0);
        assert_eq!(store.session_event_count("s1").await.unwrap(), 1);
        // Idempotent: a sweep with nothing to sweep is a no-op.
        assert_eq!(store.delete_probe_events().await.unwrap(), 0);
    }

    /// The `LIKE` pattern is a const for the query path; this is what keeps it
    /// honest against the prefix it is supposed to match.
    #[test]
    fn the_probe_like_pattern_matches_the_prefix() {
        use crate::model::{PROBE_LIKE_PATTERN, PROBE_SESSION_PREFIX};
        assert_eq!(PROBE_LIKE_PATTERN, format!("{PROBE_SESSION_PREFIX}%"));
    }

    #[tokio::test]
    async fn probe_session_ids_need_a_suffix() {
        use crate::model::{is_probe_session, PROBE_SESSION_PREFIX};
        assert!(is_probe_session(&format!("{PROBE_SESSION_PREFIX}01JQ")));
        // The bare prefix is not a probe id, so it can never be admitted.
        assert!(!is_probe_session(PROBE_SESSION_PREFIX));
        assert!(!is_probe_session("dira-probe"));
        assert!(!is_probe_session("01JQABCDEF"));
        assert!(!is_probe_session(""));
    }

    #[tokio::test]
    async fn human_signal_seed_selects_by_at_within_idle() {
        let store = Store::open_in_memory().await.unwrap();
        let mk = |id: &str, secs: i64, kind: EventKind| RawEvent {
            id: id.to_string(),
            at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(secs),
            session_id: "s1".to_string(),
            harness: Harness::ClaudeCode,
            kind,
            cwd: None,
            project: Some("p".to_string()),
            identity_email: Some("d@example.com".to_string()),
            branch: None,
            tool: None,
            label: None,
            activity: None,
            note: None,
            spec: None,
            lineage: Default::default(),
        };
        // id-order != at-order: 01C has a HIGHER id but an OLDER `at` than 01B.
        store
            .append(&mk("01A", 0, EventKind::UserPrompt))
            .await
            .unwrap();
        store
            .append(&mk("01B", 1250, EventKind::UserPrompt))
            .await
            .unwrap(); // newest at
        store
            .append(&mk("01C", 1000, EventKind::UserPrompt))
            .await
            .unwrap(); // higher id, older at
        store
            .append(&mk("01D", 1240, EventKind::PreTool))
            .await
            .unwrap(); // non-human → ignored

        let at = |secs: i64| OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(secs);
        let seed = store
            .human_signal_seed(Some("01D"), at(900), at(1300))
            .await
            .unwrap();

        // Human signals with id ≤ 01D and at ∈ [900,1300]: 01C@1000 and 01B@1250;
        // 01A@0 is out of band, PreTool 01D is non-human. Returned at-ASC — so the
        // HIGHER-id 01C@1000 sorts before the LOWER-id 01B@1250 (at, not id, decides).
        let ids: Vec<&str> = seed.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["01C", "01B"]);

        // A far-backdated anchor (01A@0) is reachable when the band reaches it — this
        // is the `dira log` case where the relevant pre-cursor signal is > idle from
        // the cursor's newest signal but ≤ idle from a backdated window signal.
        let far = store
            .human_signal_seed(Some("01D"), at(-100), at(1300))
            .await
            .unwrap();
        assert_eq!(
            far.first().unwrap().id,
            "01A",
            "far anchor included when in band"
        );

        // No cursor ⇒ no seed.
        assert!(store
            .human_signal_seed(None, at(0), at(9999))
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn events_for_sessions_filters_ids_and_bounds_by_until() {
        let store = Store::open_in_memory().await.unwrap();
        let mk = |id: &str, session: &str, secs: i64| RawEvent {
            id: id.to_string(),
            at: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(secs),
            session_id: session.to_string(),
            harness: Harness::ClaudeCode,
            kind: EventKind::UserPrompt,
            cwd: None,
            project: Some("p".to_string()),
            identity_email: Some("d@example.com".to_string()),
            branch: None,
            tool: None,
            label: None,
            activity: None,
            note: None,
            spec: None,
            lineage: Default::default(),
        };
        // Session s1 spans multiple ids; s2 is a different session entirely.
        store.append(&mk("01A", "s1", 0)).await.unwrap();
        store.append(&mk("01C", "s1", 200)).await.unwrap(); // out of at-order vs 01B
        store.append(&mk("01B", "s1", 100)).await.unwrap();
        store.append(&mk("01D", "s1", 300)).await.unwrap(); // above `until` — excluded
        store.append(&mk("01X", "s2", 50)).await.unwrap(); // other session — excluded

        let got = store
            .events_for_sessions(&["s1".to_string()], "01C")
            .await
            .unwrap();

        // Only s1's events with id <= "01C" come back, ordered by `at` ascending.
        let ids: Vec<&str> = got.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["01A", "01B", "01C"]);
        assert!(got.iter().all(|e| e.session_id == "s1"));
    }

    #[tokio::test]
    async fn meta_roundtrips() {
        let store = Store::open_in_memory().await.unwrap();
        assert_eq!(store.meta_get("device_id").await.unwrap(), None);
        store.meta_set("device_id", "01DEVICE").await.unwrap();
        assert_eq!(
            store.meta_get("device_id").await.unwrap().as_deref(),
            Some("01DEVICE")
        );
        store.meta_set("device_id", "01OTHER").await.unwrap();
        assert_eq!(
            store.meta_get("device_id").await.unwrap().as_deref(),
            Some("01OTHER")
        );
    }

    /// A row the daemon has not checkpointed yet is seen, and a store nobody has
    /// open gets no new files.
    #[tokio::test]
    async fn a_read_only_open_sees_what_a_running_daemon_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dira.db");
        let writer = Store::open(&path).await.unwrap();
        writer.meta_set("device_id", "D1").await.unwrap();
        let reader = Store::open_readonly(&path).await.unwrap();
        assert_eq!(
            reader.meta_get("device_id").await.unwrap().as_deref(),
            Some("D1")
        );
        assert!(reader.meta_set("x", "y").await.is_err(), "still read-only");
        drop(reader);

        writer.wal_checkpoint_truncate().await.unwrap();
        writer.pool.close().await;
        for f in ["dira.db-wal", "dira.db-shm"] {
            let _ = std::fs::remove_file(dir.path().join(f));
        }
        let reader = Store::open_readonly(&path).await.unwrap();
        assert!(reader.meta_get("device_id").await.unwrap().is_some());
        reader.pool.close().await;
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn nuke_wipes_stats_but_keeps_identity() {
        let store = Store::open_in_memory().await.unwrap();
        // Two events + one token row.
        store
            .append(&ev("01A", EventKind::SessionStart))
            .await
            .unwrap();
        store
            .append(&ev("01B", EventKind::UserPrompt))
            .await
            .unwrap();
        let turn = TokenTurn {
            request_id: None,
            id: "tok1".to_string(),
            at: "2026-06-27T10:00:00Z".to_string(),
            model: "claude-opus-4-8".to_string(),
            input: 10,
            output: 20,
            cache_read: 0,
            cache_create: 0,
            cache_create_1h: 0,
            cwd: None,
        };
        store
            .upsert_token_usage(&turn, "s1", Some("github.com/acme/api"))
            .await
            .unwrap();

        // Identity + a stale sync cursor that should be reset.
        store.meta_set("device_id", "01DEVICE").await.unwrap();
        store
            .meta_set(crate::sync::META_SYNC_CURSOR, "01B")
            .await
            .unwrap();

        let (events, tokens) = store.nuke().await.unwrap();
        assert_eq!(events, 2);
        assert_eq!(tokens, 1);

        // Both stats tables are empty.
        assert!(store.events_since(None).await.unwrap().is_empty());
        assert_eq!(store.max_token_usage_rowid().await.unwrap(), None);
        assert_eq!(store.count_token_usage_after(None).await.unwrap(), 0);
        assert_eq!(store.max_event_id().await.unwrap(), None);

        // Identity is preserved; the sync cursor is cleared.
        assert_eq!(
            store.meta_get("device_id").await.unwrap().as_deref(),
            Some("01DEVICE")
        );
        assert_eq!(
            store
                .meta_get(crate::sync::META_SYNC_CURSOR)
                .await
                .unwrap()
                .as_deref(),
            Some("")
        );
    }

    #[tokio::test]
    async fn artifacts_capture_is_idempotent_and_windowed() {
        let store = Store::open_in_memory().await.unwrap();
        let repo = "github.com/acme/api";
        let c1 = CapturedCommit {
            sha: "aaa".into(),
            authored_at: Some("2026-06-27T10:00:00Z".into()),
            author_email: Some("dev@example.com".into()),
            author_name: Some("Dev One".into()),
            message: "feat: one".into(),
            additions: 5,
            deletions: 1,
            patch_id: Some("p1".into()),
        };
        // Session-level squash-resilient signals shared across the capture poll.
        let signals = crate::project::SessionSignals {
            change_id: Some("scid-cumulative".into()),
            touched_paths: Some(vec!["src/a.rs".into(), "src/b.rs".into()]),
            blobs: Some(vec![
                crate::project::TouchedBlob {
                    path: "src/a.rs".into(),
                    blob: "blob-a".into(),
                },
                crate::project::TouchedBlob {
                    path: "src/b.rs".into(),
                    blob: "blob-b".into(),
                },
            ]),
        };
        // First insert records; a re-insert of the same sha is a no-op.
        assert!(store
            .record_commit(
                &c1,
                Some(repo),
                Some("main"),
                Some("sess-1"),
                Some(&signals)
            )
            .await
            .unwrap());
        assert!(!store
            .record_commit(
                &c1,
                Some(repo),
                Some("main"),
                Some("sess-1"),
                Some(&signals)
            )
            .await
            .unwrap());

        let until = store.max_artifact_rowid().await.unwrap().unwrap();
        let rows = store.unsynced_artifacts(None, until).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].sha, "aaa");
        assert_eq!(rows[0].repo.as_deref(), Some(repo));
        assert_eq!(rows[0].git_ref.as_deref(), Some("main"));
        assert_eq!(rows[0].kind, "commit");
        // Author + observed session round-trip through the artifacts table.
        assert_eq!(rows[0].authored_at.as_deref(), Some("2026-06-27T10:00:00Z"));
        assert_eq!(rows[0].author_email.as_deref(), Some("dev@example.com"));
        assert_eq!(rows[0].author_name.as_deref(), Some("Dev One"));
        assert_eq!(rows[0].source_session.as_deref(), Some("sess-1"));
        // Squash-resilient signals round-trip through the JSON columns.
        assert_eq!(
            rows[0].session_change_id.as_deref(),
            Some("scid-cumulative")
        );
        assert_eq!(
            rows[0].touched_paths.as_deref(),
            Some(["src/a.rs".to_string(), "src/b.rs".to_string()].as_slice())
        );
        let blobs = rows[0].blobs.as_ref().expect("blobs decoded");
        assert_eq!(blobs.len(), 2);
        assert_eq!(blobs[0].path, "src/a.rs");
        assert_eq!(blobs[0].blob, "blob-a");
        assert_eq!(blobs[1].path, "src/b.rs");

        // After advancing the cursor to `until`, the window is empty until a new
        // commit lands; then only the new one is in `(until, until2]`.
        assert!(store
            .unsynced_artifacts(Some(until), until)
            .await
            .unwrap()
            .is_empty());
        let c2 = CapturedCommit {
            sha: "bbb".into(),
            authored_at: None,
            author_email: None,
            author_name: None,
            message: "fix: two".into(),
            additions: 0,
            deletions: 0,
            patch_id: None,
        };
        // A commit with no resolvable signals stores NULLs that decode to None.
        assert!(store
            .record_commit(&c2, Some(repo), None, None, None)
            .await
            .unwrap());
        let until2 = store.max_artifact_rowid().await.unwrap().unwrap();
        let fresh = store.unsynced_artifacts(Some(until), until2).await.unwrap();
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].sha, "bbb");
        assert_eq!(fresh[0].session_change_id, None);
        assert_eq!(fresh[0].touched_paths, None);
        assert_eq!(fresh[0].blobs, None);
    }

    #[tokio::test]
    async fn repo_baseline_roundtrips() {
        let store = Store::open_in_memory().await.unwrap();
        assert_eq!(store.repo_baseline_get("r").await.unwrap(), None);
        store.repo_baseline_set("r", "head1").await.unwrap();
        assert_eq!(
            store.repo_baseline_get("r").await.unwrap().as_deref(),
            Some("head1")
        );
        store.repo_baseline_set("r", "head2").await.unwrap();
        assert_eq!(
            store.repo_baseline_get("r").await.unwrap().as_deref(),
            Some("head2")
        );
    }

    fn ev_at(id: &str, session: &str, at: OffsetDateTime, kind: EventKind) -> RawEvent {
        RawEvent {
            id: id.to_string(),
            at,
            session_id: session.to_string(),
            harness: Harness::ClaudeCode,
            kind,
            cwd: None,
            project: Some("github.com/acme/api".to_string()),
            identity_email: None,
            branch: None,
            tool: None,
            label: None,
            activity: None,
            note: None,
            spec: None,
            lineage: Default::default(),
        }
    }

    /// The lineage re-send (DIRASH-0045) may only touch sessions that are
    /// definitely over: latest event a `session_end`, inside the window, and
    /// never a reserved probe session.
    #[tokio::test]
    async fn ended_sessions_since_lists_only_sessions_whose_last_event_is_an_end() {
        let store = Store::open_in_memory().await.unwrap();
        let t = |secs: i64| OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(secs);
        let probe = format!("{}01PROBE", crate::model::PROBE_SESSION_PREFIX);
        for e in [
            // ended
            ev_at("01", "done", t(100), EventKind::UserPrompt),
            ev_at("02", "done", t(200), EventKind::SessionEnd),
            // a compaction end followed by more work: live
            ev_at("03", "live", t(100), EventKind::SessionEnd),
            ev_at("04", "live", t(300), EventKind::PreTool),
            // ended before the window
            ev_at("05", "old", t(10), EventKind::SessionEnd),
            // probe
            ev_at("06", &probe, t(200), EventKind::SessionEnd),
        ] {
            store.append(&e).await.unwrap();
        }
        assert_eq!(
            store.ended_sessions_since(t(50)).await.unwrap(),
            vec!["done".to_string()]
        );
        assert_eq!(
            store.ended_sessions_since(t(0)).await.unwrap(),
            vec!["done".to_string(), "old".to_string()]
        );
    }

    /// `distinct_event_cwds` returns the most-recently-active cwd first
    /// (by max `at` per cwd, not insertion order), dedupes repeats, ignores
    /// null/empty cwds, and honours `limit`.
    #[tokio::test]
    async fn distinct_event_cwds_is_most_recent_first_and_capped() {
        let store = Store::open_in_memory().await.unwrap();
        let now = OffsetDateTime::UNIX_EPOCH + time::Duration::days(30);

        let with_cwd = |id: &str, cwd: Option<&str>, at: OffsetDateTime| {
            let mut ev = ev_at(id, "s", at, EventKind::UserPrompt);
            ev.cwd = cwd.map(|c| c.to_string());
            ev
        };

        // /repo-a: touched twice, most recently at `now`.
        store
            .append(&with_cwd(
                "01A0",
                Some("/repo-a"),
                now - time::Duration::hours(5),
            ))
            .await
            .unwrap();
        store
            .append(&with_cwd("01A1", Some("/repo-a"), now))
            .await
            .unwrap();
        // /repo-b: touched once, earlier than /repo-a's latest.
        store
            .append(&with_cwd(
                "01B0",
                Some("/repo-b"),
                now - time::Duration::hours(1),
            ))
            .await
            .unwrap();
        // /repo-c: touched once, the oldest.
        store
            .append(&with_cwd(
                "01C0",
                Some("/repo-c"),
                now - time::Duration::hours(10),
            ))
            .await
            .unwrap();
        // null and empty cwds must never appear.
        store.append(&with_cwd("01D0", None, now)).await.unwrap();
        store
            .append(&with_cwd("01E0", Some(""), now))
            .await
            .unwrap();

        let all = store.distinct_event_cwds(10).await.unwrap();
        assert_eq!(all, vec!["/repo-a", "/repo-b", "/repo-c"]);

        let capped = store.distinct_event_cwds(2).await.unwrap();
        assert_eq!(capped, vec!["/repo-a", "/repo-b"]);
    }

    #[tokio::test]
    async fn events_for_sessions_after_compact_returns_remainder() {
        let store = Store::open_in_memory().await.unwrap();
        let now = OffsetDateTime::UNIX_EPOCH + time::Duration::days(30);
        // A single long-lived session with an old, synced+aged window (eligible for
        // compaction) and a recent window (too new to prune).
        let old_base = now - time::Duration::days(20);
        let mut old_events = Vec::new();
        for i in 0..4 {
            let at = old_base + time::Duration::seconds(60 * i);
            old_events.push(ev_at(&format!("01OLD{i}"), "s1", at, EventKind::UserPrompt));
        }
        for e in &old_events {
            store.append(e).await.unwrap();
        }
        let recent_a = ev_at("01REC0", "s1", now, EventKind::UserPrompt);
        let recent_b = ev_at(
            "01REC1",
            "s1",
            now + time::Duration::seconds(30),
            EventKind::UserPrompt,
        );
        store.append(&recent_a).await.unwrap();
        store.append(&recent_b).await.unwrap();

        // Cursor covers the old rows only; cutoff prunes the old window.
        let cutoff = now - time::Duration::days(14);
        let deleted = store
            .compact(Some("01OLD3"), cutoff, Default::default())
            .await
            .unwrap();
        assert_eq!(deleted, 4, "the 4 old+synced rows are pruned");

        // Best-effort semantics: the compacted rows are gone, so a rebuild over the
        // full retained history only sees the surviving (recent) tail — a partial
        // but still superset-of-tail history, not an error.
        let got = store
            .events_for_sessions(&["s1".to_string()], "01REC1")
            .await
            .unwrap();
        let ids: Vec<&str> = got.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["01REC0", "01REC1"]);
    }

    #[tokio::test]
    async fn nuke_clears_token_offsets_and_compacted_history() {
        let store = Store::open_in_memory().await.unwrap();
        store
            .append(&ev("01A", EventKind::UserPrompt))
            .await
            .unwrap();
        // A per-session token offset (Phase 1c) and a compacted signal.
        store.meta_set("token_offset:s1", "1234").await.unwrap();
        store
            .meta_set("knowledge_loop_lint:github.com/acme/api", "{}")
            .await
            .unwrap();
        store.meta_set("token_offset:s2", "5678").await.unwrap();
        store
            .compact(
                Some("01A"),
                OffsetDateTime::UNIX_EPOCH + time::Duration::days(1),
                Default::default(),
            )
            .await
            .unwrap();
        assert!(!store.timeline().await.unwrap().1.signals.is_empty());

        store.nuke().await.unwrap();

        // Both token offsets are cleared so a nuked slate re-captures tokens.
        assert_eq!(store.meta_get("token_offset:s1").await.unwrap(), None);
        assert_eq!(store.meta_get("token_offset:s2").await.unwrap(), None);
        // So is a loop lint's ack, or the fresh slate would never re-send it.
        assert_eq!(
            store
                .meta_get("knowledge_loop_lint:github.com/acme/api")
                .await
                .unwrap(),
            None
        );
        // Compacted history is wiped too, and nothing counts as compacted.
        let (events, kept) = store.timeline().await.unwrap();
        assert!(events.is_empty() && kept.signals.is_empty() && kept.sessions.is_empty());
        assert!(!store
            .compacted_since(OffsetDateTime::UNIX_EPOCH - time::Duration::days(1))
            .await
            .unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_creates_db_file_with_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dira-perm-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("dira.db");
        let _ = std::fs::remove_file(&db);

        let store = Store::open(&db).await.unwrap();
        // Force a write so the WAL sidecar exists too, then re-tighten via a fresh
        // open path is unnecessary — the file is already 0600 from `open`.
        store.meta_set("k", "v").await.unwrap();

        let mode = std::fs::metadata(&db).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "db file must be owner-only (rw-------)");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn decision(id: &str, guards: &[&str]) -> ZavetDecisionCapture {
        ZavetDecisionCapture {
            id: id.to_string(),
            slug: Some("poll".into()),
            title: Some("Poll git".into()),
            status: Some("active".into()),
            path: format!(".zavet/decisions/{id}-poll.md"),
            supersedes: None,
            body_md: Some("## Decision\npoll".into()),
            guards: guards.iter().map(|s| s.to_string()).collect(),
            content_hash: Some("blob1".into()),
            origin: Some("recorded".into()),
            verified: Some(true),
            checks: vec![ZavetCheck {
                label: "poll survives a rewritten branch".into(),
                command: "run-the-capture-suite".into(),
            }],
            corrected_by: None,
            links: Vec::new(),
        }
    }

    #[tokio::test]
    async fn zavet_upsert_preserves_first_sight_and_replaces_guards() {
        let store = Store::open_in_memory().await.unwrap();
        let repo = "github.com/o/r";
        store
            .zavet_upsert_decision(
                repo,
                &decision("D-0001", &["a/**", "b.rs"]),
                "sha1",
                Some("2026-01-01T00:00:00Z"),
                Some("s1"),
            )
            .await
            .unwrap();

        // Second capture from a later commit, different session, narrowed guards.
        let mut cap = decision("D-0001", &["a/**"]);
        cap.status = Some("superseded".into());
        cap.content_hash = Some("blob2".into());
        store
            .zavet_upsert_decision(repo, &cap, "sha2", Some("2026-02-01T00:00:00Z"), Some("s2"))
            .await
            .unwrap();

        let d = store
            .zavet_decision_get(repo, "D-0001")
            .await
            .unwrap()
            .unwrap();
        // First-sight provenance survives the update…
        assert_eq!(d.first_commit.as_deref(), Some("sha1"));
        assert_eq!(d.created_at.as_deref(), Some("2026-01-01T00:00:00Z"));
        assert_eq!(d.source_session.as_deref(), Some("s1"));
        // …while the living fields track the latest commit.
        assert_eq!(d.last_commit.as_deref(), Some("sha2"));
        assert_eq!(d.status.as_deref(), Some("superseded"));
        assert_eq!(d.content_hash.as_deref(), Some("blob2"));
        // Guards were replaced wholesale, not accumulated.
        assert_eq!(d.guards, vec!["a/**".to_string()]);
    }

    /// The repair the upsert above deliberately cannot do (DIRASH-0032).
    ///
    /// Preserving first-sight fields on conflict is right for the ambient path,
    /// but it also means a record first *seen* on an edit keeps that edit as its
    /// origin forever. An explicit reindex repairs all three fields together —
    /// and attribution is read from the introducing commit's own artifact row,
    /// never carried over, or the row would name a session belonging to a
    /// different commit.
    #[tokio::test]
    async fn repairing_provenance_moves_the_whole_first_sight_triple() {
        let store = Store::open_in_memory().await.unwrap();
        let repo = "github.com/o/r";

        // The introducing commit is on record, attributed to the session that
        // actually made it.
        store
            .record_commit(
                &crate::project::CapturedCommit {
                    sha: "intro".into(),
                    authored_at: Some("2026-01-01T00:00:00Z".into()),
                    author_email: None,
                    author_name: None,
                    message: "docs: record it".into(),
                    additions: 1,
                    deletions: 0,
                    patch_id: None,
                },
                Some(repo),
                None,
                Some("decided-it"),
                None,
            )
            .await
            .unwrap();

        // …but the record got bound to a later edit, by a later session.
        store
            .zavet_upsert_decision(
                repo,
                &decision("D-0001", &["a/**"]),
                "edit",
                Some("2026-06-01T00:00:00Z"),
                Some("merely-edited-it"),
            )
            .await
            .unwrap();
        let before = store.zavet_decision_get(repo, "D-0001").await.unwrap();
        let seq_before = before.unwrap();
        assert_eq!(seq_before.first_commit.as_deref(), Some("edit"));

        assert!(store
            .zavet_repair_provenance(
                repo,
                ZavetKind::Decision,
                "D-0001",
                "intro",
                Some("2026-01-01T00:00:00Z")
            )
            .await
            .unwrap());

        let d = store
            .zavet_decision_get(repo, "D-0001")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(d.first_commit.as_deref(), Some("intro"));
        assert_eq!(d.created_at.as_deref(), Some("2026-01-01T00:00:00Z"));
        assert_eq!(
            d.source_session.as_deref(),
            Some("decided-it"),
            "attribution is resolved from the artifacts row for the new origin"
        );
        // The living fields are untouched — this repairs provenance only.
        assert_eq!(d.last_commit.as_deref(), Some("edit"));
    }

    /// No artifact row for the introducing commit means no honest attribution,
    /// and NULL is the honest answer. Keeping the previous value would keep a
    /// session that provably belongs to a different commit — not a fallback,
    /// which is why this does not contradict DIRASH-0025.
    #[tokio::test]
    async fn repairing_to_an_uncaptured_commit_clears_stale_attribution() {
        let store = Store::open_in_memory().await.unwrap();
        let repo = "github.com/o/r";
        store
            .zavet_upsert_decision(
                repo,
                &decision("D-0001", &["a/**"]),
                "edit",
                Some("2026-06-01T00:00:00Z"),
                Some("merely-edited-it"),
            )
            .await
            .unwrap();

        store
            .zavet_repair_provenance(
                repo,
                ZavetKind::Decision,
                "D-0001",
                "never-captured",
                Some("2026-01-01T00:00:00Z"),
            )
            .await
            .unwrap();

        let d = store
            .zavet_decision_get(repo, "D-0001")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(d.first_commit.as_deref(), Some("never-captured"));
        assert_eq!(
            d.source_session, None,
            "a session belonging to a different commit is a lie, not a fallback"
        );
    }

    /// The correction has to reach the cloud, and `touched_seq` is the knowledge
    /// cursor that carries it (DIRASH-0028).
    #[tokio::test]
    async fn repairing_provenance_advances_the_knowledge_cursor() {
        let store = Store::open_in_memory().await.unwrap();
        let repo = "github.com/o/r";
        store
            .zavet_upsert_decision(
                repo,
                &decision("D-0001", &["a/**"]),
                "edit",
                Some("2026-06-01T00:00:00Z"),
                None,
            )
            .await
            .unwrap();
        let cursor = store.zavet_decisions_since(0, 100).await.unwrap();
        let seq = cursor.last().map(|(s, _)| *s).unwrap_or(0);

        store
            .zavet_repair_provenance(repo, ZavetKind::Decision, "D-0001", "intro", None)
            .await
            .unwrap();

        let after = store.zavet_decisions_since(seq, 100).await.unwrap();
        assert_eq!(
            after.len(),
            1,
            "a repaired record must re-enter the knowledge sync window"
        );
    }

    #[tokio::test]
    async fn knowledge_since_queries_follow_touched_seq() {
        let store = Store::open_in_memory().await.unwrap();
        let repo = "github.com/o/r";
        store
            .zavet_upsert_decision(repo, &decision("D-0001", &["a/**"]), "sha1", None, None)
            .await
            .unwrap();
        store
            .zavet_upsert_decision(repo, &decision("D-0002", &["b/**"]), "sha2", None, None)
            .await
            .unwrap();

        // Fresh cursor: both rows, oldest-touch first, guards joined.
        let win = store.zavet_decisions_since(0, 10).await.unwrap();
        assert_eq!(win.len(), 2);
        assert_eq!(win[0].1.id, "D-0001");
        assert_eq!(win[0].1.guards, vec!["a/**".to_string()]);
        let high = win.last().unwrap().0;

        // Cursor at high-water: empty window.
        assert!(store
            .zavet_decisions_since(high, 10)
            .await
            .unwrap()
            .is_empty());

        // Re-upserting an old row bumps it past the cursor — an edit after a
        // rebase/backfill can never be silently skipped.
        store
            .zavet_upsert_decision(repo, &decision("D-0001", &["a/**"]), "sha3", None, None)
            .await
            .unwrap();
        let win = store.zavet_decisions_since(high, 10).await.unwrap();
        assert_eq!(win.len(), 1);
        assert_eq!(win[0].1.id, "D-0001");
        assert!(win[0].0 > high);

        // Trailers ride a rowid cursor; guard events ride their ULID.
        store
            .zavet_record_trailers(
                Some(repo),
                "shaT",
                &[ZavetTrailer {
                    key: "refs".into(),
                    value: "D-0001".into(),
                    decision_id: Some("D-0001".into()),
                }],
            )
            .await
            .unwrap();
        let trailers = store.zavet_trailers_since(0, 10).await.unwrap();
        assert_eq!(trailers.len(), 1);
        assert_eq!(trailers[0].sha, "shaT");
        assert!(store
            .zavet_trailers_since(trailers[0].rowid, 10)
            .await
            .unwrap()
            .is_empty());

        let ev_id = store
            .zavet_record_guard_event(
                "2026-07-17T10:00:00Z",
                Some(repo),
                "D-0001",
                "guard_blocked",
                None,
                None,
            )
            .await
            .unwrap();
        let events = store.zavet_guard_events_since("", 10).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, ev_id);
        assert!(store
            .zavet_guard_events_since(&ev_id, 10)
            .await
            .unwrap()
            .is_empty());
    }

    fn spec(slug: &str, paths: &[&str], decisions: &[&str]) -> ZavetSpecCapture {
        ZavetSpecCapture {
            slug: slug.to_string(),
            title: Some("Capture pipeline".into()),
            version: 1,
            origin: "session".into(),
            verified: Some(false),
            confidence: "high".into(),
            date: Some("2026-07-16".into()),
            paths: paths.iter().map(|s| s.to_string()).collect(),
            decisions: decisions.iter().map(|s| s.to_string()).collect(),
            path: format!(".zavet/specs/{slug}.md"),
            body_md: Some("## Overview\nsweeps".into()),
            content_hash: Some("blobS1".into()),
            checks: vec![ZavetCheck {
                label: "sweep covers every route".into(),
                command: "run-the-sweep".into(),
            }],
            source: None,
        }
    }

    #[tokio::test]
    async fn an_empty_origin_is_stored_null_and_filled_as_a_unit_by_the_first_real_commit() {
        let store = Store::open_in_memory().await.unwrap();
        let repo = "github.com/o/r";
        let cap = spec("openspec:x", &[], &[]);
        // A sighting with no commit: NULL, never "", and no ambient attribution.
        store
            .zavet_upsert_spec(repo, &cap, "", None, Some("ambient"))
            .await
            .unwrap();
        let s = store
            .zavet_spec_get(repo, "openspec:x")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (s.first_commit.as_deref(), s.last_commit.as_deref()),
            (None, None)
        );
        assert_eq!(s.source_session, None);

        // The attributing artifact row for the commit that will fill the origin.
        sqlx::query(
            "INSERT INTO artifacts (sha, kind, source_session) VALUES ('c1', 'commit', 'real-session')",
        )
        .execute(&store.pool)
        .await
        .unwrap();

        // First real commit fills the triple together; attribution comes from
        // `artifacts`, never from the session passed in (DIRASH-0032).
        store
            .zavet_upsert_spec(
                repo,
                &cap,
                "c1",
                Some("2026-07-01T00:00:00Z"),
                Some("other"),
            )
            .await
            .unwrap();
        let s = store
            .zavet_spec_get(repo, "openspec:x")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.first_commit.as_deref(), Some("c1"));
        assert_eq!(s.created_at.as_deref(), Some("2026-07-01T00:00:00Z"));
        assert_eq!(s.source_session.as_deref(), Some("real-session"));

        // Once set, the origin is never moved by a later sighting, and a
        // commit-less sighting never blanks last_commit.
        store
            .zavet_upsert_spec(repo, &cap, "c2", Some("2026-08-01T00:00:00Z"), None)
            .await
            .unwrap();
        store
            .zavet_upsert_spec(repo, &cap, "", None, None)
            .await
            .unwrap();
        let s = store
            .zavet_spec_get(repo, "openspec:x")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.first_commit.as_deref(), Some("c1"));
        assert_eq!(s.last_commit.as_deref(), Some("c2"));
    }

    #[tokio::test]
    async fn zavet_spec_upsert_preserves_first_sight_and_replaces_children() {
        let store = Store::open_in_memory().await.unwrap();
        let repo = "github.com/o/r";
        store
            .zavet_upsert_spec(
                repo,
                &spec(
                    "capture-pipeline",
                    &["cli/dirad/**", "cli/core/src/zavet.rs"],
                    &["D-0001"],
                ),
                "shaS1",
                Some("2026-07-01T00:00:00Z"),
                Some("s1"),
            )
            .await
            .unwrap();

        // Second capture: later commit, other session, narrowed paths, relinked.
        let mut cap = spec("capture-pipeline", &["cli/dirad/**"], &["D-0002"]);
        cap.version = 2;
        cap.confidence = "med".into();
        cap.content_hash = Some("blobS2".into());
        store
            .zavet_upsert_spec(
                repo,
                &cap,
                "shaS2",
                Some("2026-07-16T00:00:00Z"),
                Some("s2"),
            )
            .await
            .unwrap();

        let s = store
            .zavet_spec_get(repo, "capture-pipeline")
            .await
            .unwrap()
            .unwrap();
        // First-sight provenance survives the update…
        assert_eq!(s.first_commit.as_deref(), Some("shaS1"));
        assert_eq!(s.created_at.as_deref(), Some("2026-07-01T00:00:00Z"));
        assert_eq!(s.source_session.as_deref(), Some("s1"));
        // …while the living fields track the latest commit.
        assert_eq!(s.last_commit.as_deref(), Some("shaS2"));
        assert_eq!(s.version, 2);
        assert_eq!(s.confidence.as_deref(), Some("med"));
        assert_eq!(s.content_hash.as_deref(), Some("blobS2"));
        // Paths and decision links were replaced wholesale, not accumulated.
        assert_eq!(s.paths, vec!["cli/dirad/**".to_string()]);
        assert_eq!(s.decisions, vec!["D-0002".to_string()]);

        // Upserting the same capture again is a no-op (idempotent).
        store
            .zavet_upsert_spec(
                repo,
                &cap,
                "shaS2",
                Some("2026-07-16T00:00:00Z"),
                Some("s2"),
            )
            .await
            .unwrap();
        let again = store
            .zavet_spec_get(repo, "capture-pipeline")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(again, s);

        let counts = store.zavet_counts(repo).await.unwrap();
        assert_eq!(counts.specs_total, 1);
    }

    #[tokio::test]
    async fn zavet_specs_list_bulk_loads_children_and_reverse_lookup_joins() {
        let store = Store::open_in_memory().await.unwrap();
        let repo = "github.com/o/r";
        store
            .zavet_upsert_spec(
                repo,
                &spec("auth-flow", &["src/auth/**"], &["D-0001"]),
                "sA",
                None,
                None,
            )
            .await
            .unwrap();
        store
            .zavet_upsert_spec(
                repo,
                &spec("capture-pipeline", &["cli/**"], &["D-0001", "D-0002"]),
                "sB",
                None,
                None,
            )
            .await
            .unwrap();

        let list = store.zavet_specs_list(repo).await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].slug, "auth-flow");
        assert_eq!(list[0].paths, vec!["src/auth/**".to_string()]);
        assert_eq!(list[0].decisions, vec!["D-0001".to_string()]);
        assert_eq!(list[1].slug, "capture-pipeline");
        assert_eq!(
            list[1].decisions,
            vec!["D-0001".to_string(), "D-0002".to_string()]
        );

        // Reverse: which specs cover D-0001 / D-0002?
        let covering = store
            .zavet_specs_for_decision(repo, "D-0001")
            .await
            .unwrap();
        assert_eq!(
            covering.iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>(),
            vec!["auth-flow", "capture-pipeline"]
        );
        let covering = store
            .zavet_specs_for_decision(repo, "D-0002")
            .await
            .unwrap();
        assert_eq!(covering.len(), 1);
        assert_eq!(covering[0].0, "capture-pipeline");
        assert_eq!(covering[0].1.as_deref(), Some("Capture pipeline"));
        // Another repo sees nothing.
        assert!(store
            .zavet_specs_for_decision("github.com/o/other", "D-0001")
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn zavet_trailers_are_idempotent_by_sha_and_seq() {
        let store = Store::open_in_memory().await.unwrap();
        let ts = vec![
            ZavetTrailer {
                key: "why".into(),
                value: "polling beats watching".into(),
                decision_id: None,
            },
            ZavetTrailer {
                key: "refs".into(),
                value: "D-0001".into(),
                decision_id: Some("D-0001".into()),
            },
        ];
        let repo = Some("github.com/o/r");
        store
            .zavet_record_trailers(repo, "shaX", &ts)
            .await
            .unwrap();
        // A re-walk of the same range records the same trailers again — no dupes.
        store
            .zavet_record_trailers(repo, "shaX", &ts)
            .await
            .unwrap();
        let counts = store.zavet_counts("github.com/o/r").await.unwrap();
        assert_eq!(counts.trailers, 2);
    }

    fn spec_trailer(value: &str) -> ZavetTrailer {
        ZavetTrailer {
            key: "spec".into(),
            value: value.into(),
            decision_id: None,
        }
    }

    #[tokio::test]
    async fn spec_trailer_lookup_matches_one_slug_in_a_comma_list_exactly() {
        let store = Store::open_in_memory().await.unwrap();
        let repo = "github.com/o/r";
        for (sha, session) in [("c1", "s1"), ("c2", "s2"), ("c3", "s3")] {
            let c = CapturedCommit {
                sha: sha.into(),
                authored_at: Some("2026-01-02T00:00:00Z".into()),
                author_email: None,
                author_name: None,
                message: "feat: x".into(),
                additions: 1,
                deletions: 0,
                patch_id: None,
            };
            store
                .record_commit(&c, Some(repo), None, Some(session), None)
                .await
                .unwrap();
        }
        // c1 cites two specs, with stray whitespace and an empty item; c2 cites
        // a longer slug that merely CONTAINS the first; c3 cites it plainly.
        store
            .zavet_record_trailers(
                Some(repo),
                "c1",
                &[spec_trailer("  openspec:add-csv , capture-pipeline,, ")],
            )
            .await
            .unwrap();
        store
            .zavet_record_trailers(Some(repo), "c2", &[spec_trailer("openspec:add-csv-v2")])
            .await
            .unwrap();
        store
            .zavet_record_trailers(Some(repo), "c3", &[spec_trailer("capture-pipeline")])
            .await
            .unwrap();
        // Re-walking is a no-op for the split table too.
        store
            .zavet_record_trailers(
                Some(repo),
                "c1",
                &[spec_trailer("  openspec:add-csv , capture-pipeline,, ")],
            )
            .await
            .unwrap();

        let shas = |refs: Vec<ZavetCommitRef>| {
            let mut v: Vec<String> = refs.into_iter().map(|r| r.sha).collect();
            v.sort();
            v
        };
        assert_eq!(
            shas(
                store
                    .zavet_commits_for_spec(repo, "openspec:add-csv")
                    .await
                    .unwrap()
            ),
            vec!["c1"],
            "exact match: the -v2 slug must not match, and the list item must"
        );
        assert_eq!(
            shas(
                store
                    .zavet_commits_for_spec(repo, "capture-pipeline")
                    .await
                    .unwrap()
            ),
            vec!["c1", "c3"]
        );
        assert_eq!(
            store
                .zavet_sessions_for_spec(repo, "capture-pipeline")
                .await
                .unwrap(),
            vec!["s1".to_string(), "s3".to_string()]
        );
        let n: i64 = sqlx::query("SELECT COUNT(*) AS n FROM zavet_trailer_values")
            .fetch_one(&store.pool)
            .await
            .unwrap()
            .get("n");
        assert_eq!(n, 4, "c1 x2, c2 x1, c3 x1 — no duplicates, no empties");
    }

    fn rule(kind: &str, path: &str, oid: &str, state: &str) -> crate::zavet_specs::RuleSource {
        use crate::zavet_specs::{RuleSource, RuleSourceKind, RuleSourceState};
        RuleSource {
            kind: RuleSourceKind::parse(kind),
            path: path.into(),
            overridden: false,
            oid: Some(oid.into()),
            version: Some("1.2.0".into()),
            ratified: Some("2026-06-01".into()),
            last_amended: Some("2026-09-10".into()),
            rule_count: Some(2),
            state: RuleSourceState::parse(state),
            reason: None,
        }
    }

    #[tokio::test]
    async fn rule_sources_upsert_skip_unchanged_and_are_marked_removed_never_deleted() {
        let store = Store::open_in_memory().await.unwrap();
        let c = rule(
            "speckit-constitution",
            ".specify/memory/constitution.md",
            "a1",
            "ok",
        );
        let o = rule("openspec-config", "openspec/config.yaml", "b1", "ok");
        let w = store
            .zavet_upsert_rule_sources("r", &[c.clone(), o.clone()], true)
            .await
            .unwrap();
        assert_eq!((w.upserted, w.removed), (2, 0));
        // Same answer again: nothing written.
        let w = store
            .zavet_upsert_rule_sources("r", &[c.clone(), o.clone()], true)
            .await
            .unwrap();
        assert!(!w.changed(), "{w:?}");
        // An edit (new oid) rewrites one row; first_seen_at is kept.
        let first = store.zavet_rule_sources_list("r").await.unwrap()[1]
            .first_seen_at
            .clone();
        let mut c2 = c.clone();
        c2.oid = Some("a2".into());
        let w = store
            .zavet_upsert_rule_sources("r", &[c2.clone(), o.clone()], true)
            .await
            .unwrap();
        assert_eq!((w.upserted, w.removed), (1, 0));
        let rows = store.zavet_rule_sources_list("r").await.unwrap();
        let sk = rows
            .iter()
            .find(|r| r.kind == "speckit-constitution")
            .unwrap();
        assert_eq!(sk.oid.as_deref(), Some("a2"));
        assert_eq!(sk.first_seen_at, first);
        // Without removal evidence a vanished row stays listed.
        let w = store
            .zavet_upsert_rule_sources("r", std::slice::from_ref(&c2), false)
            .await
            .unwrap();
        assert!(!w.changed());
        assert_eq!(store.zavet_rule_source_paths("r").await.unwrap().len(), 2);
        // With it, the row is marked removed — and still there.
        let w = store
            .zavet_upsert_rule_sources("r", std::slice::from_ref(&c2), true)
            .await
            .unwrap();
        assert_eq!((w.upserted, w.removed), (0, 1));
        let rows = store.zavet_rule_sources_list("r").await.unwrap();
        assert_eq!(rows.len(), 2, "never deleted");
        assert!(rows
            .iter()
            .any(|r| r.kind == "openspec-config" && r.removed_at.is_some()));
        assert_eq!(
            store.zavet_rule_source_paths("r").await.unwrap(),
            vec![".specify/memory/constitution.md".to_string()]
        );
        // A second removal pass changes nothing; a comeback clears removed_at.
        let w = store
            .zavet_upsert_rule_sources("r", std::slice::from_ref(&c2), true)
            .await
            .unwrap();
        assert!(!w.changed());
        let w = store
            .zavet_upsert_rule_sources("r", &[c2, o], true)
            .await
            .unwrap();
        assert_eq!((w.upserted, w.removed), (1, 0));
        assert!(store
            .zavet_rule_sources_list("r")
            .await
            .unwrap()
            .iter()
            .all(|r| r.removed_at.is_none()));
        // Other repos are untouched.
        assert!(store
            .zavet_rule_sources_list("other")
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn rule_sources_keep_no_text_column() {
        let store = Store::open_in_memory().await.unwrap();
        let cols: Vec<String> =
            sqlx::query("SELECT name FROM pragma_table_info('zavet_rule_sources')")
                .fetch_all(&store.pool)
                .await
                .unwrap()
                .iter()
                .map(|r| r.get("name"))
                .collect();
        assert!(cols.contains(&"oid".to_string()), "{cols:?}");
        for banned in ["text", "body", "body_md", "md", "content", "rules"] {
            assert!(!cols.iter().any(|c| c == banned), "{banned} in {cols:?}");
        }
    }

    /// Two events in the same second whose fractions differ in width: `.12`
    /// and `.123` used to be stored as `…05.12Z`/`…05.123Z`, and the text
    /// order put `.12` LAST. Every `at`-ordered and `at`-bounded read must
    /// return them in time order.
    #[tokio::test]
    async fn event_at_orders_by_time_across_fraction_widths() {
        let store = Store::open_in_memory().await.unwrap();
        let base = time::macros::datetime!(2026-10-16 12:00:05 UTC);
        let early = base + time::Duration::milliseconds(120);
        let late = base + time::Duration::milliseconds(123);
        // Insert the later one first, so id order cannot mask the bug.
        let mut b = ev("01B", EventKind::UserPrompt);
        b.at = late;
        let mut a = ev("01C", EventKind::UserPrompt);
        a.at = early;
        let mut whole = ev("01D", EventKind::UserPrompt);
        whole.at = base;
        for e in [&b, &a, &whole] {
            store.append(e).await.unwrap();
        }
        let want = vec![base, early, late];
        let ats = |v: Vec<RawEvent>| v.into_iter().map(|e| e.at).collect::<Vec<_>>();

        assert_eq!(ats(store.events_since(None).await.unwrap()), want);
        assert_eq!(ats(store.events_since(Some(base)).await.unwrap()), want);
        assert_eq!(
            ats(store.events_since(Some(early)).await.unwrap()),
            vec![early, late],
            "the `at >= since` bound must keep `.123` and drop the whole second"
        );
        assert_eq!(
            ats(store
                .events_for_sessions(&["s1".to_string()], "01Z")
                .await
                .unwrap()),
            want
        );
        assert_eq!(
            ats(store
                .human_signal_seed(Some("01Z"), early, late)
                .await
                .unwrap()),
            vec![early, late]
        );
        let stored: Vec<String> = sqlx::query("SELECT at FROM events ORDER BY at")
            .fetch_all(&store.pool)
            .await
            .unwrap()
            .iter()
            .map(|r| r.get("at"))
            .collect();
        assert_eq!(
            stored,
            [
                "2026-10-16T12:00:05.000000000Z",
                "2026-10-16T12:00:05.120000000Z",
                "2026-10-16T12:00:05.123000000Z",
            ]
        );
    }

    /// The per-session split sums each session's rows inside the window and
    /// leaves out rows before it and probe rows (DIRASH-0023).
    #[tokio::test]
    async fn token_totals_by_session_split_the_window_per_session() {
        let store = Store::open_in_memory().await.unwrap();
        let turn = |id: &str, at: &str, input: u64| TokenTurn {
            request_id: None,
            id: id.to_string(),
            at: at.to_string(),
            model: "m".to_string(),
            input,
            output: 1,
            cache_read: 0,
            cache_create: 0,
            cache_create_1h: 0,
            cwd: None,
        };
        for (id, at, input, session) in [
            ("t1", "2026-10-16T09:00:00Z", 100, "a"),
            ("t2", "2026-10-16T13:00:00Z", 10, "a"),
            ("t3", "2026-10-16T14:00:00Z", 5, "a"),
            ("t4", "2026-10-16T13:30:00Z", 7, "b"),
            ("t5", "2026-10-16T13:30:00Z", 9, "dira-probe-x"),
        ] {
            store
                .upsert_token_usage(&turn(id, at, input), session, None)
                .await
                .unwrap();
        }
        let since = time::macros::datetime!(2026-10-16 12:00 UTC);
        let by = store.token_totals_by_session_since(since).await.unwrap();
        assert_eq!(by.len(), 2, "probe rows never surface: {by:?}");
        assert_eq!((by["a"].input, by["a"].output), (15, 2));
        assert_eq!((by["b"].input, by["b"].output), (7, 1));
    }

    /// Token and commit timestamps a harness or git wrote are stored in the
    /// canonical form, so `token_totals_since` compares on the index, and
    /// they still read back as plain RFC 3339 for the wire. An empty
    /// transcript timestamp is kept, not dropped (D-0018).
    #[tokio::test]
    async fn token_and_commit_times_are_stored_canonical_and_read_back_rfc3339() {
        let store = Store::open_in_memory().await.unwrap();
        let turn = |id: &str, at: &str| TokenTurn {
            request_id: None,
            id: id.to_string(),
            at: at.to_string(),
            model: "m".to_string(),
            input: 1,
            output: 0,
            cache_read: 0,
            cache_create: 0,
            cache_create_1h: 0,
            cwd: None,
        };
        // As text, `…:05Z` sorts after a `…:05.1Z` bound (`Z` > `.`).
        store
            .upsert_token_usage(&turn("t1", "2026-10-16T12:00:05Z"), "s", None)
            .await
            .unwrap();
        store
            .upsert_token_usage(&turn("t2", "2026-10-16T14:00:05.12+02:00"), "s", None)
            .await
            .unwrap();
        store
            .upsert_token_usage(&turn("t3", ""), "s", None)
            .await
            .unwrap();
        let since = time::macros::datetime!(2026-10-16 12:00:05.1 UTC);
        let totals = store.token_totals_since(Some(since)).await.unwrap();
        assert_eq!(
            totals.input, 1,
            "only t2 (12:00:05.12 UTC) is at/after since"
        );

        let rows = store.unsynced_token_usage(None, i64::MAX).await.unwrap();
        let ats: Vec<&str> = rows.iter().map(|r| r.at.as_str()).collect();
        assert_eq!(ats, ["2026-10-16T12:00:05Z", "2026-10-16T12:00:05.12Z", ""]);

        let commit = CapturedCommit {
            sha: "c1".to_string(),
            authored_at: Some("2026-10-16T14:00:05+02:00".to_string()),
            author_email: None,
            author_name: None,
            message: "m".to_string(),
            additions: 0,
            deletions: 0,
            patch_id: None,
        };
        store
            .record_commit(&commit, None, None, None, None)
            .await
            .unwrap();
        let stored: String = sqlx::query("SELECT authored_at FROM artifacts WHERE sha = 'c1'")
            .fetch_one(&store.pool)
            .await
            .unwrap()
            .get("authored_at");
        assert_eq!(stored, "2026-10-16T12:00:05.000000000Z");
        let shipped = store.unsynced_artifacts(None, i64::MAX).await.unwrap();
        assert_eq!(
            shipped[0].authored_at.as_deref(),
            Some("2026-10-16T12:00:05Z")
        );
    }

    fn source_spec(state: &str) -> ZavetSpecCapture {
        let mut cap = spec("openspec:add-csv-import", &["src/import/**"], &[]);
        cap.origin = "external".into();
        cap.verified = Some(false);
        cap.body_md = None;
        cap.path = "openspec/changes/add-csv-import/proposal.md".into();
        cap.source = Some(SpecSource {
            kind: "openspec".into(),
            id: "add-csv-import".into(),
            root: "openspec".into(),
            state: state.into(),
            native_state: Some("in-progress".into()),
            requirement_refs: vec![dira_contract::RequirementRef {
                id: "R1".into(),
                state: "added".into(),
                scenarios: 2,
                capability: None,
            }],
            // Full-tier fields the caller must never see persisted.
            requirement_bodies: vec![dira_contract::BodyRef {
                id: "R1".into(),
                md: "SECRET requirement prose".into(),
            }],
            summary_md: Some("SECRET summary prose".into()),
            tracker_refs: vec!["GH#123".into()],
            ..Default::default()
        });
        cap
    }

    #[tokio::test]
    async fn source_backed_spec_round_trips_without_text_and_stamps_state_changes() {
        let store = Store::open_in_memory().await.unwrap();
        let repo = "github.com/o/r";
        let slug = "openspec:add-csv-import";
        store
            .zavet_upsert_spec(repo, &source_spec("active"), "sA", None, None)
            .await
            .unwrap();
        let first = store.zavet_spec_get(repo, slug).await.unwrap().unwrap();
        let src = first.source.as_ref().expect("source columns round-trip");
        assert_eq!(src.kind, "openspec");
        assert_eq!(src.id, "add-csv-import");
        assert_eq!(src.root, "openspec");
        assert_eq!(src.state, "active");
        assert_eq!(src.native_state.as_deref(), Some("in-progress"));
        assert_eq!(src.requirement_refs[0].id, "R1");
        let stamped = src
            .state_changed_at
            .clone()
            .expect("first sight is stamped");

        // Text never lands locally — not in the JSON column, nowhere.
        let raw: String = sqlx::query("SELECT source_json FROM zavet_specs WHERE slug = ?1")
            .bind(slug)
            .fetch_one(&store.pool)
            .await
            .unwrap()
            .get("source_json");
        assert!(!raw.contains("SECRET") && !raw.contains("GH#123"), "{raw}");
        assert!(src.requirement_bodies.is_empty() && src.summary_md.is_none());

        // Same state re-captured: the stamp is preserved.
        store
            .zavet_upsert_spec(repo, &source_spec("active"), "sB", None, None)
            .await
            .unwrap();
        let again = store.zavet_spec_get(repo, slug).await.unwrap().unwrap();
        assert_eq!(
            again.source.as_ref().unwrap().state_changed_at.as_deref(),
            Some(stamped.as_str())
        );

        // A transition restamps (and the listing / sync window carry it too).
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        store
            .zavet_upsert_spec(repo, &source_spec("archived"), "sC", None, None)
            .await
            .unwrap();
        let moved = store.zavet_spec_get(repo, slug).await.unwrap().unwrap();
        let ms = moved.source.as_ref().unwrap();
        assert_eq!(ms.state, "archived");
        assert_ne!(ms.state_changed_at.as_deref(), Some(stamped.as_str()));
        let listed = store.zavet_specs_list(repo).await.unwrap();
        assert_eq!(listed[0].source.as_ref().unwrap().state, "archived");
        let window = store.zavet_specs_since(0, 10).await.unwrap();
        assert_eq!(window[0].1.source.as_ref().unwrap().state, "archived");
    }

    #[tokio::test]
    async fn slugs_and_source_counts_read_without_loading_rows_and_batches_commit_together() {
        let store = Store::open_in_memory().await.unwrap();
        let repo = "github.com/o/r";
        let mut gone = source_spec("removed");
        gone.slug = "openspec:old".into();
        let live = source_spec("active");
        let native = spec("auth-flow", &[], &[]);
        // One transaction: first sight then latest sighting of a slug, plus others.
        store
            .zavet_upsert_specs(
                repo,
                None,
                &[
                    ZavetSpecWrite {
                        cap: &live,
                        commit_sha: "sA",
                        authored_at: None,
                    },
                    ZavetSpecWrite {
                        cap: &live,
                        commit_sha: "sB",
                        authored_at: None,
                    },
                    ZavetSpecWrite {
                        cap: &gone,
                        commit_sha: "",
                        authored_at: None,
                    },
                    ZavetSpecWrite {
                        cap: &native,
                        commit_sha: "sC",
                        authored_at: None,
                    },
                ],
            )
            .await
            .unwrap();
        let got = store
            .zavet_spec_get(repo, &live.slug)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.first_commit.as_deref(), Some("sA"));
        assert_eq!(got.last_commit.as_deref(), Some("sB"));

        let mut slugs = store.zavet_spec_slugs(repo).await.unwrap();
        slugs.sort();
        assert_eq!(
            slugs,
            vec![
                ("auth-flow".to_string(), None),
                (
                    "openspec:add-csv-import".to_string(),
                    Some("active".to_string())
                ),
                ("openspec:old".to_string(), Some("removed".to_string())),
            ]
        );
        let mut counts = store.zavet_source_counts(repo).await.unwrap();
        counts.sort_by(|a, b| a.state.cmp(&b.state));
        let flat: Vec<_> = counts
            .iter()
            .map(|c| (c.kind.as_str(), c.root.as_str(), c.state.as_str(), c.units))
            .collect();
        assert_eq!(
            flat,
            vec![
                ("openspec", "openspec", "active", 1),
                ("openspec", "openspec", "removed", 1)
            ],
            "native specs are not units"
        );
        assert!(store
            .zavet_source_counts("other/repo")
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn native_spec_has_no_source_and_event_spec_round_trips() {
        let store = Store::open_in_memory().await.unwrap();
        let repo = "github.com/o/r";
        store
            .zavet_upsert_spec(repo, &spec("auth-flow", &[], &[]), "sA", None, None)
            .await
            .unwrap();
        assert!(store
            .zavet_spec_get(repo, "auth-flow")
            .await
            .unwrap()
            .unwrap()
            .source
            .is_none());

        let mut e = ev("e1", EventKind::ManualStart);
        e.spec = Some("openspec:add-csv-import".into());
        store.append(&e).await.unwrap();
        let back = store.events_since(None).await.unwrap();
        assert_eq!(back[0].spec.as_deref(), Some("openspec:add-csv-import"));
    }

    #[tokio::test]
    async fn zavet_session_set_unions_guard_events_trailers_and_record_commits() {
        let store = Store::open_in_memory().await.unwrap();
        let repo = "github.com/o/r";

        // The record itself was introduced by sha1 (session s1).
        store
            .zavet_upsert_decision(repo, &decision("D-0001", &[]), "sha1", None, Some("s1"))
            .await
            .unwrap();
        // A captured commit references it via trailer (session s2)…
        let c = CapturedCommit {
            sha: "sha2".into(),
            authored_at: Some("2026-01-02T00:00:00Z".into()),
            author_email: None,
            author_name: None,
            message: "feat: x".into(),
            additions: 1,
            deletions: 0,
            patch_id: None,
        };
        store
            .record_commit(&c, Some(repo), None, Some("s2"), None)
            .await
            .unwrap();
        store
            .zavet_record_trailers(
                Some(repo),
                "sha2",
                &[ZavetTrailer {
                    key: "refs".into(),
                    value: "D-0001".into(),
                    decision_id: Some("D-0001".into()),
                }],
            )
            .await
            .unwrap();
        // …an attributed guard event adds s3, and an unattributed one adds nothing.
        store
            .zavet_record_guard_event(
                "2026-01-03T00:00:00Z",
                Some(repo),
                "D-0001",
                "guard_shown",
                Some("a.rs"),
                Some("s3"),
            )
            .await
            .unwrap();
        store
            .zavet_record_guard_event(
                "2026-01-03T00:01:00Z",
                Some(repo),
                "D-0001",
                "guard_blocked",
                None,
                None,
            )
            .await
            .unwrap();

        // sha1 (first_commit) was never captured into artifacts, so it cannot
        // contribute a session — but s2 (trailer) and s3 (guard event) do.
        let sessions = store
            .zavet_sessions_for_decision(repo, "D-0001")
            .await
            .unwrap();
        assert_eq!(sessions, vec!["s2".to_string(), "s3".to_string()]);

        // Once sha1 IS captured, its source session joins the set.
        let c1 = CapturedCommit {
            sha: "sha1".into(),
            authored_at: Some("2026-01-01T00:00:00Z".into()),
            author_email: None,
            author_name: None,
            message: "docs: decide".into(),
            additions: 1,
            deletions: 0,
            patch_id: None,
        };
        store
            .record_commit(&c1, Some(repo), None, Some("s1"), None)
            .await
            .unwrap();
        let sessions = store
            .zavet_sessions_for_decision(repo, "D-0001")
            .await
            .unwrap();
        assert_eq!(
            sessions,
            vec!["s1".to_string(), "s2".to_string(), "s3".to_string()]
        );

        // Stats keep the honest unattributed tally per kind.
        let stats = store
            .zavet_guard_event_stats(repo, Some("D-0001"))
            .await
            .unwrap();
        let blocked = stats.iter().find(|s| s.kind == "guard_blocked").unwrap();
        assert_eq!((blocked.total, blocked.unattributed), (1, 1));
        let shown = stats.iter().find(|s| s.kind == "guard_shown").unwrap();
        assert_eq!((shown.total, shown.unattributed), (1, 0));

        // Linked commits list both shas, captured or not.
        let commits = store
            .zavet_commits_for_decision(repo, "D-0001")
            .await
            .unwrap();
        let shas: Vec<&str> = commits.iter().map(|c| c.sha.as_str()).collect();
        assert!(shas.contains(&"sha1") && shas.contains(&"sha2"));
    }

    #[tokio::test]
    async fn zavet_override_round_trips_and_clears() {
        let store = Store::open_in_memory().await.unwrap();
        let repo = "github.com/o/r";
        assert_eq!(store.zavet_override_get(repo).await.unwrap(), None);
        store.zavet_override_set(repo, Some(true)).await.unwrap();
        assert_eq!(store.zavet_override_get(repo).await.unwrap(), Some(true));
        store.zavet_override_set(repo, Some(false)).await.unwrap();
        assert_eq!(store.zavet_override_get(repo).await.unwrap(), Some(false));
        store.zavet_override_set(repo, None).await.unwrap();
        assert_eq!(store.zavet_override_get(repo).await.unwrap(), None);
    }

    #[tokio::test]
    async fn token_totals_empty_store_is_zero() {
        // Regression: `COALESCE(SUM(est_cost),0)` returned an integer 0 on an
        // empty table, which sqlx could not decode as f64 (panicking on the
        // `cost` get). `0.0` keeps the column a real.
        let store = Store::open_in_memory().await.unwrap();
        let totals = store.token_totals_since(None).await.unwrap();
        assert_eq!(totals.input, 0);
        assert_eq!(totals.output, 0);
        assert_eq!(totals.cache_read, 0);
        assert_eq!(totals.cache_create, 0);
        assert_eq!(totals.est_cost_usd, 0.0);
    }
}

#[cfg(test)]
mod v2_tests {
    use super::*;
    use dira_contract::{AttestationBatch, Interval};

    fn interval(id: &str, day: &str, secs: u64) -> Interval {
        Interval {
            id: id.into(),
            repo_canonical: Some("github.com/acme/api".into()),
            identity_email: "e".into(),
            started_at: format!("{day}T10:00:00Z"),
            ended_at: format!("{day}T10:30:00Z"),
            human_seconds: secs,
            activity: None,
            source_session: "s".into(),
            meeting_id: None,
        }
    }

    fn batch(intervals: Vec<Interval>) -> AttestationBatch {
        AttestationBatch {
            batch_id: "b".into(),
            device_id: "d".into(),
            generated_at: "t".into(),
            seq: 0,
            prev_batch_hash: String::new(),
            chain_epoch: 0,
            client: None,
            capture_health: None,
            intervals,
            sessions: vec![],
            token_usage: vec![],
            artifacts: vec![],
            day_rollups: vec![],
            meetings: vec![],
            windows: vec![],
        }
    }

    fn today() -> String {
        OffsetDateTime::now_utc().date().to_string()
    }

    #[tokio::test]
    async fn a_day_is_sent_once_per_change_with_a_rising_revision() {
        let store = Store::open_in_memory().await.unwrap();
        let day = today();
        store
            .record_acked_batch(&batch(vec![
                span("i1", &day, "10:00:00", "10:01:00", 60),
                span("i2", &day, "11:00:00", "11:00:30", 30),
            ]))
            .await
            .unwrap();
        // A re-sent interval replaces itself rather than counting twice.
        store
            .record_acked_batch(&batch(vec![span("i1", &day, "10:00:00", "10:01:00", 60)]))
            .await
            .unwrap();

        let pending = store.pending_day_rollups(10).await.unwrap();
        assert_eq!(pending.len(), 1);
        let d = &pending[0];
        assert_eq!((d.human_seconds, d.interval_count, d.revision), (90, 2, 0));
        assert_eq!(d.interval_digest.len(), 64);
        assert_eq!(d.repo_canonical.as_deref(), Some("github.com/acme/api"));

        let keys = vec![(d.day.clone(), d.repo_canonical.clone())];
        store.mark_day_rollups_sent(&keys).await.unwrap();
        assert!(store.pending_day_rollups(10).await.unwrap().is_empty());

        store
            .record_acked_batch(&batch(vec![span("i3", &day, "12:00:00", "12:00:15", 15)]))
            .await
            .unwrap();
        let again = store.pending_day_rollups(10).await.unwrap();
        assert_eq!((again[0].human_seconds, again[0].revision), (105, 1));
    }

    fn span(id: &str, day: &str, from: &str, to: &str, secs: u64) -> Interval {
        Interval {
            started_at: format!("{day}T{from}Z"),
            ended_at: format!("{day}T{to}Z"),
            ..interval(id, day, secs)
        }
    }

    #[tokio::test]
    async fn a_late_split_replaces_the_wider_interval_instead_of_adding_to_it() {
        let store = Store::open_in_memory().await.unwrap();
        let day = today();
        store
            .record_acked_batch(&batch(vec![span(
                "wide", &day, "10:00:00", "10:04:00", 240,
            )]))
            .await
            .unwrap();
        // A late signal at 10:02 splits the same gap into two.
        store
            .record_acked_batch(&batch(vec![
                span("a", &day, "10:00:00", "10:02:00", 120),
                span("b", &day, "10:02:00", "10:04:00", 120),
            ]))
            .await
            .unwrap();
        let d = &store.pending_day_rollups(10).await.unwrap()[0];
        assert_eq!((d.human_seconds, d.interval_count), (240, 2));
    }

    #[tokio::test]
    async fn sub_second_spans_are_compared_as_times_not_text() {
        let store = Store::open_in_memory().await.unwrap();
        let day = today();
        // As text, "…04:00.1Z" sorts after "…04:00.12Z": the stored interval
        // would read as overlapping the next one and be deleted.
        store
            .record_acked_batch(&batch(vec![span("a", &day, "10:00:00", "10:04:00.1", 240)]))
            .await
            .unwrap();
        store
            .record_acked_batch(&batch(vec![span(
                "b",
                &day,
                "10:04:00.12",
                "10:06:00",
                120,
            )]))
            .await
            .unwrap();
        let d = &store.pending_day_rollups(10).await.unwrap()[0];
        assert_eq!((d.human_seconds, d.interval_count), (360, 2));
    }

    #[tokio::test]
    async fn an_overlap_from_another_session_also_replaces_the_stale_interval() {
        let store = Store::open_in_memory().await.unwrap();
        let day = today();
        store
            .record_acked_batch(&batch(vec![span("x", &day, "10:00:00", "10:04:00", 240)]))
            .await
            .unwrap();
        // Human time is de-duplicated across sessions, so a re-derived interval
        // from another session overlapping a stored one means the stored one is
        // stale.
        let mut late = span("y", &day, "10:00:00", "10:04:00", 240);
        late.source_session = "other".into();
        store.record_acked_batch(&batch(vec![late])).await.unwrap();
        let d = &store.pending_day_rollups(10).await.unwrap()[0];
        assert_eq!((d.human_seconds, d.interval_count), (240, 1));
    }

    #[tokio::test]
    async fn a_session_that_moves_repo_marks_the_day_it_left() {
        let store = Store::open_in_memory().await.unwrap();
        let day = today();
        let rollup = |repo: Option<&str>| dira_contract::SessionRollup {
            session_id: "s".into(),
            harness: dira_contract::Harness::ClaudeCode,
            kind: dira_contract::SessionKind::Agent,
            repo_canonical: repo.map(str::to_string),
            identity_email: "e".into(),
            started_at: format!("{day}T09:00:00Z"),
            ended_at: None,
            agent_wall_seconds: 60,
            prompts: Some(1),
            branch: None,
            note: None,
            label: None,
            runtime: None,
            runtime_session_ref: None,
            spec: None,
            role: None,
            parent_session: None,
            repos: None,
            workspace_ref: None,
            trigger: None,
            trigger_name: None,
            stats: None,
            workspace_hint: None,
        };
        let mut b = batch(vec![]);
        b.sessions = vec![rollup(None)];
        store.record_acked_batch(&b).await.unwrap();
        let first = store.pending_day_rollups(10).await.unwrap();
        let keys: Vec<_> = first
            .iter()
            .map(|d| (d.day.clone(), d.repo_canonical.clone()))
            .collect();
        store.mark_day_rollups_sent(&keys).await.unwrap();

        b.sessions = vec![rollup(Some("github.com/acme/api"))];
        store.record_acked_batch(&b).await.unwrap();
        let pending = store.pending_day_rollups(10).await.unwrap();
        let repos: Vec<_> = pending.iter().map(|d| d.repo_canonical.clone()).collect();
        assert!(
            repos.contains(&None),
            "the repo-less day it left is re-sent: {repos:?}"
        );
        let left = pending.iter().find(|d| d.repo_canonical.is_none()).unwrap();
        assert_eq!(left.sessions, 0);
    }

    #[tokio::test]
    async fn prune_drops_only_days_past_the_window() {
        let store = Store::open_in_memory().await.unwrap();
        let old = (OffsetDateTime::now_utc() - time::Duration::days(60))
            .date()
            .to_string();
        let day = today();
        store
            .record_acked_batch(&batch(vec![
                interval("old", &old, 10),
                interval("new", &day, 20),
            ]))
            .await
            .unwrap();
        assert!(store.prune_day_rollups().await.unwrap() > 0);
        let pending = store.pending_day_rollups(10).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].day, day);
    }

    #[tokio::test]
    async fn a_restated_window_replaces_its_intervals_in_the_day_rollup() {
        let store = Store::open_in_memory().await.unwrap();
        let day = today();
        // Flushed earlier: one 30-minute interval at 10:00 (see `interval`).
        store
            .record_acked_batch(&batch(vec![interval("work-1", &day, 1800)]))
            .await
            .unwrap();
        let keys: Vec<_> = store
            .pending_day_rollups(10)
            .await
            .unwrap()
            .into_iter()
            .map(|d| (d.day, d.repo_canonical))
            .collect();
        store.mark_day_rollups_sent(&keys).await.unwrap();

        // A meeting restatement over 09:55-10:35 re-decomposes the same minutes
        // under new ids (work clipped around the meeting).
        // The slices are disjoint, as the overlay emits them.
        let mut restated = batch(vec![
            Interval {
                id: "meeting-slice".into(),
                activity: Some("meeting".into()),
                meeting_id: Some("m1".into()),
                ended_at: format!("{day}T10:20:00Z"),
                ..interval("x", &day, 1200)
            },
            Interval {
                started_at: format!("{day}T10:20:00Z"),
                ..interval("work-2", &day, 600)
            },
        ]);
        restated.windows = vec![dira_contract::BatchWindow {
            started_at: format!("{day}T09:55:00Z"),
            ended_at: format!("{day}T10:35:00Z"),
        }];
        store.record_acked_batch(&restated).await.unwrap();

        let d = &store.pending_day_rollups(10).await.unwrap()[0];
        // The old id is gone, not summed next to the new ones.
        assert_eq!(
            (d.human_seconds, d.interval_count, d.revision),
            (1800, 2, 1)
        );
    }

    #[tokio::test]
    async fn a_restatement_clips_a_straddling_row_like_the_cloud() {
        let store = Store::open_in_memory().await.unwrap();
        let day = today();
        let at = |hm: &str| format!("{day}T{hm}:00Z");
        let span = |id: &str, s: &str, e: &str, secs: u64| Interval {
            id: id.into(),
            started_at: at(s),
            ended_at: at(e),
            ..interval(id, &day, secs)
        };
        // The cloud test's flush (unpack-windows.pg.test.ts): one row straddles
        // the restated region's start, one lies inside it, one after it.
        store
            .record_acked_batch(&batch(vec![
                span("w1", "09:30", "09:58", 1680),
                span("w2", "10:05", "10:25", 1200),
                span("w3", "10:40", "11:00", 1200),
            ]))
            .await
            .unwrap();
        let mut restated = batch(vec![span("r1", "09:50", "10:00", 600)]);
        restated.windows = vec![dira_contract::BatchWindow {
            started_at: at("09:55"),
            ended_at: at("10:35"),
        }];
        store.record_acked_batch(&restated).await.unwrap();

        let rows: Vec<(String, String, String, i64)> = sqlx::query(
            "SELECT id, started_at, ended_at, human_seconds FROM day_intervals ORDER BY started_at",
        )
        .fetch_all(&store.pool)
        .await
        .unwrap()
        .iter()
        .map(|r| {
            (
                r.get("id"),
                r.get("started_at"),
                r.get("ended_at"),
                r.get("human_seconds"),
            )
        })
        .collect();
        // w1 keeps 09:30-09:50 under its own id with floor(1680 * 20 / 28)
        // seconds, as the cloud's clipped claim does; w2 is gone; w3 untouched.
        assert_eq!(
            rows,
            vec![
                ("w1".into(), at("09:30"), at("09:50"), 1200),
                ("r1".into(), at("09:50"), at("10:00"), 600),
                ("w3".into(), at("10:40"), at("11:00"), 1200),
            ]
        );
    }

    #[tokio::test]
    async fn session_facts_accumulate_and_count_distinct_files() {
        let store = Store::open_in_memory().await.unwrap();
        assert_eq!(store.session_facts("s").await.unwrap(), None);
        store
            .record_hook_facts("s", 3, 1, Compaction::None, Some("aa"))
            .await
            .unwrap();
        store
            .record_hook_facts("s", 2, 0, Compaction::None, Some("aa"))
            .await
            .unwrap();
        store
            .record_hook_facts("s", 0, 0, Compaction::Ended, Some("bb"))
            .await
            .unwrap();
        let f = store.session_facts("s").await.unwrap().unwrap();
        assert_eq!(
            (
                f.lines_added,
                f.lines_removed,
                f.compactions,
                f.files_touched
            ),
            (5, 1, 1, 2)
        );
        let many = store.session_facts_many(&["s", "none"]).await.unwrap();
        assert_eq!(
            many.get("s"),
            Some(&f),
            "one query agrees with the single lookup"
        );
        assert!(!many.contains_key("none"));
    }

    /// Claude Code says one compaction twice (`PostCompact`, then
    /// `SessionStart`), in either order of arrival, and an older wiring says it
    /// once. Each reads as one.
    #[tokio::test]
    async fn a_compaction_announced_twice_counts_once() {
        use Compaction::{Ended, Resumed};
        let store = Store::open_in_memory().await.unwrap();
        for (session, said, want) in [
            ("both", &[Ended, Resumed][..], 1),
            ("late", &[Resumed, Ended][..], 1),
            ("old-wiring", &[Resumed][..], 1),
            ("not-resumed", &[Ended][..], 1),
            (
                "three",
                &[Ended, Resumed, Ended, Resumed, Ended, Resumed][..],
                3,
            ),
        ] {
            for c in said {
                store
                    .record_hook_facts(session, 0, 0, *c, None)
                    .await
                    .unwrap();
            }
            let one = store.session_facts(session).await.unwrap().unwrap();
            assert_eq!(one.compactions, want, "{session}");
            let many = store.session_facts_many(&[session]).await.unwrap();
            assert_eq!(many[session].compactions, want, "{session}");
        }
    }

    /// The tables later changes fill keep their promises: no column that could
    /// hold content or name a person, and a queue that bounds itself.
    #[tokio::test]
    async fn telemetry_and_analytics_tables_hold_metadata_only() {
        let store = Store::open_in_memory().await.unwrap();
        for (table, want) in [
            (
                "otel_api_requests",
                "seq id at session_id harness prompt_id request_id model source outcome \
                 status_code attempt duration_ms input output cache_read cache_create \
                 cache_create_1h fast cost_usd",
            ),
            (
                "otel_tool_calls",
                "seq id at session_id harness prompt_id tool outcome decision_source duration_ms",
            ),
            (
                "otel_metric_points",
                "seq id at started_at session_id harness metric kind model value",
            ),
            ("analytics_queue", "id day name props"),
        ] {
            let cols: Vec<String> = sqlx::query("SELECT name FROM pragma_table_info(?1)")
                .bind(table)
                .fetch_all(&store.pool)
                .await
                .unwrap()
                .iter()
                .map(|r| r.get("name"))
                .collect();
            assert_eq!(cols.join(" "), want, "{table}");
        }
        for _ in 0..620 {
            sqlx::query("INSERT INTO analytics_queue (day, name) VALUES ('2026-12-23', 'x')")
                .execute(&store.pool)
                .await
                .unwrap();
        }
        let r = sqlx::query("SELECT COUNT(*) AS n, MIN(id) AS lo FROM analytics_queue")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!((r.get::<i64, _>("n"), r.get::<i64, _>("lo")), (500, 121));
        // Acknowledged rows go, and their ids never come back.
        sqlx::query("DELETE FROM analytics_queue")
            .execute(&store.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO analytics_queue (day, name) VALUES ('2026-12-23', 'x')")
            .execute(&store.pool)
            .await
            .unwrap();
        let id: i64 = sqlx::query("SELECT id FROM analytics_queue")
            .fetch_one(&store.pool)
            .await
            .unwrap()
            .get("id");
        assert_eq!(id, 621);
    }

    fn request(uuid: &str, request_id: Option<&str>, output: u64) -> TokenTurn {
        TokenTurn {
            id: uuid.into(),
            request_id: request_id.map(str::to_string),
            at: "2026-12-23T10:00:00Z".into(),
            model: "claude-opus-5".into(),
            input: 2,
            output,
            cache_read: 100,
            cache_create: 10,
            cache_create_1h: 0,
            cwd: None,
        }
    }

    /// One request read in two passes, or copied into a resumed session's
    /// transcript, is one row (DIRASH-0084).
    #[tokio::test]
    async fn a_request_is_stored_once_across_reads_and_sessions() {
        let store = Store::open_in_memory().await.unwrap();
        for (turn, session) in [
            (request("line-1", Some("req_a"), 50), "s1"),
            (request("line-2", Some("req_a"), 50), "s1"),
            (request("copy-1", Some("req_a"), 50), "resumed"),
            (request("line-3", Some("req_b"), 7), "s1"),
            (request("no-request-id", None, 1), "s1"),
            (request("no-request-id", None, 1), "s1"),
        ] {
            store
                .upsert_token_usage(&turn, session, None)
                .await
                .unwrap();
        }
        let rows = store.unsynced_token_usage(None, i64::MAX).await.unwrap();
        let ids: Vec<(&str, &str)> = rows
            .iter()
            .map(|r| (r.id.as_str(), r.session_id.as_str()))
            .collect();
        assert_eq!(
            ids,
            [("line-1", "s1"), ("line-3", "s1"), ("no-request-id", "s1")]
        );
        assert_eq!(store.token_totals_since(None).await.unwrap().output, 58);
    }

    /// A row that grew after the sync cursor passed it goes out again, under
    /// the same id. A line that adds nothing moves nothing.
    #[tokio::test]
    async fn a_request_that_grew_after_it_was_synced_is_sent_again() {
        let store = Store::open_in_memory().await.unwrap();
        for t in [
            request("line-1", Some("req_a"), 3),
            request("line-9", Some("req_b"), 9),
        ] {
            store.upsert_token_usage(&t, "s", None).await.unwrap();
        }
        let synced = store.max_token_usage_rowid().await.unwrap();

        store
            .upsert_token_usage(&request("line-2", Some("req_b"), 9), "s", None)
            .await
            .unwrap();
        assert_eq!(store.count_token_usage_after(synced).await.unwrap(), 0);

        let grown = request("line-3", Some("req_a"), 40);
        store.upsert_token_usage(&grown, "s", None).await.unwrap();
        let rows = store.unsynced_token_usage(synced, i64::MAX).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].id.as_str(), rows[0].output), ("line-1", 40));
        assert_eq!(rows[0].est_cost_usd, Some(grown.est_cost_usd()));
        assert_eq!(store.token_totals_since(None).await.unwrap().output, 49);

        // Only the one-hour share grew: same total, higher price, sent again.
        let synced = store.max_token_usage_rowid().await.unwrap();
        let mut split = request("line-4", Some("req_a"), 40);
        split.cache_create_1h = 8;
        store.upsert_token_usage(&split, "s", None).await.unwrap();
        store.upsert_token_usage(&grown, "s", None).await.unwrap();
        let rows = store.unsynced_token_usage(synced, i64::MAX).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].cache_create, rows[0].cache_create_1h), (10, 8));
        assert_eq!(rows[0].est_cost_usd, Some(split.est_cost_usd()));
        assert!(split.est_cost_usd() > grown.est_cost_usd());
    }
}
