//! Step past a chunk the cloud keeps rejecting (DIRASH-0049).
//!
//! A `413` or a non-auth `4xx` on an ingest chunk used to back off and retry
//! the identical chunk forever. Re-sending the same bytes cannot succeed, so
//! one malformed row stopped the event cursor for good and every later event
//! queued up behind it, which users saw as a large backlog that never cleared.
//!
//! Now the same chunk failing [`THRESHOLD`] times in a row with such a
//! rejection is quarantined: the cursors advance to the chunk's high-water
//! marks and the chunk's bounds and reason are kept in `meta` for `dira doctor`
//! and `dira device resync`. Nothing is deleted locally.
//!
//! What counts is `crate::cloud::set_aside`'s to say: only an answer in which
//! this device's own cloud judged this batch. A cloud that is missing (404, 410)
//! or another one never counts (DIRASH-0079).

use crate::cloud::{self, SyncError};
use dira_core::store::ResetMark;
use dira_core::Store;
use serde::{Deserialize, Serialize};

/// Consecutive identical rejections before a chunk is stepped past.
pub const THRESHOLD: u32 = 5;
/// The newest entries kept in the quarantine list.
const KEEP: usize = 100;

pub(crate) const META_POISON: &str = "sync_poison";
pub use dira_core::sync::META_SYNC_QUARANTINE as META_QUARANTINE;

/// The cursors a chunk would have advanced to on success.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkBounds {
    pub event_cursor: Option<String>,
    pub artifact_rowid: Option<i64>,
    pub token_rowid: Option<i64>,
}

impl ChunkBounds {
    /// Move the event, artifact and token cursors to this chunk's high-water
    /// marks. The one place a flush advances them, whether the chunk was
    /// acknowledged or stepped past (D-0020: per chunk, never the flush-wide
    /// bound).
    pub(crate) async fn advance(&self, store: &Store, since: ResetMark) -> Result<(), SyncError> {
        use dira_core::sync::{META_ARTIFACTS_CURSOR, META_SYNC_CURSOR, META_TOKEN_CURSOR};
        let artifact = self.artifact_rowid.map(|n| n.to_string());
        let token = self.token_rowid.map(|n| n.to_string());
        let moved: Vec<(&str, &str)> = [
            (META_SYNC_CURSOR, &self.event_cursor),
            (META_ARTIFACTS_CURSOR, &artifact),
            (META_TOKEN_CURSOR, &token),
        ]
        .into_iter()
        .filter_map(|(key, to)| Some((key, to.as_deref()?)))
        .collect();
        cloud::advance(store, since, &moved).await
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Poison {
    bounds: ChunkBounds,
    count: u32,
}

/// One stepped-past chunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub at: String,
    pub reason: String,
    pub bounds: ChunkBounds,
}

/// Record a content rejection of `bounds` on `streak_key`. `true` when this was
/// the [`THRESHOLD`]th in a row for the same chunk and the caller must advance
/// the cursors past it. The quarantine entry is already written by then.
///
/// A producer with its own cursor (meeting restatements) has its own streak key,
/// so that the flush's successes do not reset it, nor the other way round.
pub(crate) async fn note_rejection(
    store: &Store,
    since: ResetMark,
    streak_key: &str,
    bounds: &ChunkBounds,
    reason: &str,
) -> Result<bool, SyncError> {
    let json = |e| SyncError::Fatal(format!("record a refused chunk: {e}"));
    let prev: Option<Poison> = store
        .meta_get(streak_key)
        .await
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok());
    let count = match prev {
        Some(p) if &p.bounds == bounds => p.count + 1,
        _ => 1,
    };
    if count < THRESHOLD {
        let bounds = bounds.clone();
        let streak = serde_json::to_string(&Poison { bounds, count }).map_err(json)?;
        cloud::advance(store, since, &[(streak_key, &streak)]).await?;
        return Ok(false);
    }
    let mut list = entries(store).await;
    list.push(Entry {
        at: crate::heartbeat::fmt_rfc3339(time::OffsetDateTime::now_utc()),
        reason: reason.chars().take(500).collect(),
        bounds: bounds.clone(),
    });
    if list.len() > KEEP {
        let drop = list.len() - KEEP;
        list.drain(..drop);
    }
    let list = serde_json::to_string(&list).map_err(json)?;
    let pairs = [(META_QUARANTINE, list.as_str()), (streak_key, "")];
    cloud::advance(store, since, &pairs).await?;
    Ok(true)
}

/// Forget a pending rejection streak (a chunk went through).
pub async fn clear_streak(store: &Store) {
    let _ = store.meta_set(META_POISON, "").await;
}

/// Every quarantined chunk, oldest first.
pub async fn entries(store: &Store) -> Vec<Entry> {
    store
        .meta_get(META_QUARANTINE)
        .await
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(ev: &str) -> ChunkBounds {
        ChunkBounds {
            event_cursor: Some(ev.into()),
            artifact_rowid: Some(7),
            token_rowid: None,
        }
    }

    async fn reject(store: &Store, ev: &str) -> bool {
        let since = store.reset_mark().await.unwrap();
        let noted = note_rejection(store, since, META_POISON, &bounds(ev), "400 bad row").await;
        noted.unwrap()
    }

    #[tokio::test]
    async fn steps_past_only_after_the_threshold_for_the_same_chunk() {
        let store = Store::open_in_memory().await.unwrap();
        for _ in 1..THRESHOLD {
            assert!(!reject(&store, "A").await);
        }
        assert!(reject(&store, "A").await);
        let list = entries(&store).await;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].bounds, bounds("A"));
    }

    #[tokio::test]
    async fn a_different_chunk_or_a_success_resets_the_streak() {
        let store = Store::open_in_memory().await.unwrap();
        for _ in 1..THRESHOLD {
            reject(&store, "A").await;
        }
        assert!(!reject(&store, "B").await);
        clear_streak(&store).await;
        for _ in 1..THRESHOLD {
            assert!(!reject(&store, "B").await);
        }
        assert!(entries(&store).await.is_empty());
    }
}
