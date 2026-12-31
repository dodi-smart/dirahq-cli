//! Batches the cloud took without storing all of them (DIRASH-0079).
//!
//! The daemon sends such a batch again a few times and then moves on, so one
//! record the cloud cannot store never blocks the ones after it. What stays
//! missing is kept here, and the events behind it are not compacted, until a
//! full `dira device resync` sends everything again.

use crate::store::ResetMark;
use crate::{Error, Store};
use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// `meta` key: the open [`Gap`]s as JSON, oldest first.
pub const META_SYNC_GAPS: &str = "sync_gaps";
/// Beyond this many, the two oldest are merged. None is ever dropped.
const KEEP: usize = 100;

/// One batch the cloud stored with records missing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Gap {
    /// RFC 3339, when the daemon moved on.
    pub at: String,
    /// Which sender: `events`, `meetings`, `lineage`, `days` or `knowledge`.
    pub stream: String,
    /// Where in the stream the batch starts. With `stream`, what the gap is
    /// known by: a batch id changes when the same window is built again.
    pub position: String,
    pub batch_id: String,
    pub records_missing: u64,
    /// RFC 3339 time of the oldest event in the batch, when it has any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

impl Gap {
    fn is(&self, stream: &str, position: &str) -> bool {
        self.stream == stream && self.position == position
    }
}

pub async fn load(store: &Store) -> Vec<Gap> {
    store
        .meta_get(META_SYNC_GAPS)
        .await
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Whether this place in the stream already has a gap.
pub async fn noted(store: &Store, stream: &str, position: &str) -> bool {
    load(store).await.iter().any(|g| g.is(stream, position))
}

/// The cloud now holds what it missed here. `false` when a reset since `mark`
/// makes that old news.
#[must_use = "`false` means that nothing was written"]
pub async fn close(
    store: &Store,
    mark: ResetMark,
    stream: &str,
    position: &str,
) -> Result<bool, Error> {
    let mut gaps = load(store).await;
    let before = gaps.len();
    gaps.retain(|g| !g.is(stream, position));
    if gaps.len() == before {
        return Ok(true);
    }
    save(store, mark, &gaps).await
}

/// Keep `gap`. The same one noted twice stays one. `false` when a reset since
/// `mark` sends it all again anyway.
#[must_use = "`false` means that nothing was written"]
pub async fn note(store: &Store, mark: ResetMark, gap: Gap) -> Result<bool, Error> {
    let mut gaps = load(store).await;
    gaps.retain(|g| !g.is(&gap.stream, &gap.position));
    gaps.push(gap);
    while gaps.len() > KEEP {
        let oldest = gaps.remove(0);
        let next = &mut gaps[0];
        next.records_missing += oldest.records_missing;
        // Several places now, so a success at one of them does not close it.
        next.position.clear();
        next.since = earlier(oldest.since, next.since.take());
    }
    save(store, mark, &gaps).await
}

async fn save(store: &Store, mark: ResetMark, gaps: &[Gap]) -> Result<bool, Error> {
    let json = serde_json::to_string(gaps).unwrap_or_default();
    store.meta_set_since(mark, &[(META_SYNC_GAPS, &json)]).await
}

fn earlier(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(if parse(&a) <= parse(&b) { a } else { b }),
        (a, b) => a.or(b),
    }
}

fn parse(s: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(s, &Rfc3339).ok()
}

/// The earliest event a gap still needs, which compaction must keep.
pub async fn compaction_floor(store: &Store) -> Option<OffsetDateTime> {
    load(store)
        .await
        .iter()
        .filter_map(|g| parse(g.since.as_deref()?))
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gap(n: usize) -> Gap {
        Gap {
            at: "2026-12-24T00:00:00Z".into(),
            stream: "events".into(),
            position: n.to_string(),
            batch_id: format!("b{n}"),
            records_missing: 1,
            since: Some(format!("2026-12-24T01:{:02}:00Z", n % 60)),
        }
    }

    #[tokio::test]
    async fn gaps_are_merged_and_never_dropped() {
        let store = Store::open_in_memory().await.unwrap();
        let mark = store.reset_mark().await.unwrap();
        assert!(note(&store, mark, gap(0)).await.unwrap());
        assert!(note(&store, mark, gap(0)).await.unwrap());
        assert_eq!(load(&store).await.len(), 1, "noted twice is one");
        for n in 1..=KEEP + 5 {
            assert!(note(&store, mark, gap(n)).await.unwrap());
        }
        let gaps = load(&store).await;
        assert_eq!(gaps.len(), KEEP);
        let missing: u64 = gaps.iter().map(|g| g.records_missing).sum();
        assert_eq!(missing as usize, KEEP + 6);
        assert_eq!(
            compaction_floor(&store).await,
            parse("2026-12-24T01:00:00Z")
        );
    }
}
