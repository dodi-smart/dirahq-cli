//! Cloud sync: turn a window of the local event log into a signed-ready
//! [`dira_contract::AttestationBatch`]. The daemon owns scheduling + transport;
//! this module is the pure, testable derivation.

pub mod batch;
pub mod billing;
pub mod drift;
pub mod gaps;
pub mod handshake;
pub mod health;
pub mod knowledge;
pub mod meetings;
pub mod meta;
pub mod ratelimit;

pub use batch::{
    build_batch, build_batch_with_partials, build_chunked_batches, build_lineage_resend_batches,
    build_lineage_resend_rollups, est_cost, fnv1a_bytes, ArtifactRow, ChunkBatch, PartialSession,
    SessionBranch, TokenRow, CHUNK_ARTIFACTS, CHUNK_EVENTS, CHUNK_RESEND_SESSIONS, CHUNK_TOKENS,
};
pub use billing::{
    parse_billing_summary_response, BillingSummary, CachedBillingSummary, META_BILLING_SUMMARY,
};
pub use drift::{body_head, warn_unreadable_body};
pub use handshake::parse_ack;
pub use health::{parse_sync_health, SyncHealth, META_SYNC_HEALTH};
pub use ratelimit::{parse_retry_after_body, parse_retry_after_secs, Backoff};

/// `meta` key: how far meeting changes are acknowledged.
pub const META_MEETING_CURSOR: &str = "meeting_cursor";

/// This build and platform, read once per process. The channel comes from the
/// config at first use; a later `update.channel` change shows from the next start.
pub fn client_info() -> dira_contract::ClientInfo {
    static CLIENT: std::sync::OnceLock<dira_contract::ClientInfo> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            let channel = crate::Config::load()
                .ok()
                .and_then(|c| c.update.channel)
                .or_else(|| {
                    let pre = env!("CARGO_PKG_VERSION").contains('-');
                    Some(if pre { "prerelease" } else { "stable" }.to_string())
                });
            dira_contract::ClientInfo {
                version: env!("CARGO_PKG_VERSION").to_string(),
                channel,
                os: std::env::consts::OS.to_string(),
                arch: std::env::consts::ARCH.to_string(),
            }
        })
        .clone()
}

/// Forget everything a cloud acknowledged, so all this device holds goes out
/// again: to another cloud after a new link, or to the same one after it lost
/// data ([`dira_contract::SyncAck::data_epoch`]). Receivers upsert, so it never
/// counts twice. The batch chain is the caller's.
pub async fn forget_acknowledgements(store: &crate::Store) -> Result<(), crate::Error> {
    use knowledge::*;
    store
        .meta_set_many(&[
            (META_SYNC_CURSOR, ""),
            (META_ARTIFACTS_CURSOR, ""),
            (META_TOKEN_CURSOR, ""),
            (META_MEETING_CURSOR, "0"),
            (META_CLOUD_WATERMARK, ""),
            (META_LAST_EPOCH, ""),
            // Everything goes out again, what was missing or refused included.
            (gaps::META_SYNC_GAPS, ""),
            (META_SYNC_QUARANTINE, ""),
            (META_KNOWLEDGE_DECISION_CURSOR, ""),
            (META_KNOWLEDGE_SPEC_CURSOR, ""),
            (META_KNOWLEDGE_TRAILER_CURSOR, ""),
            (META_KNOWLEDGE_GUARD_CURSOR, ""),
        ])
        .await?;
    // Per-repo snapshots: acknowledged loop lints (DIRASH-0070), and when the
    // coverage counts were last sent.
    for prefix in [META_KNOWLEDGE_LOOP_LINT_PREFIX, META_KNOWLEDGE_STATS_PREFIX] {
        store.meta_delete_prefix(prefix).await?;
    }
    Ok(())
}

/// `meta` key: the last event id confirmed-synced to the cloud. The window for a
/// flush is `(cursor, max_event_id]`. Lives here (rather than in the daemon) so
/// the store can reset it on `nuke` and the daemon + CLI share one definition.
pub const META_SYNC_CURSOR: &str = "sync_cursor_event_id";

/// `meta` key: the largest `artifacts.rowid` confirmed-synced to the cloud.
/// Artifacts aren't event-id ordered, so they ship on their own cursor; the
/// cloud dedups on `sha`, making an over-inclusive lower bound harmless.
pub const META_ARTIFACTS_CURSOR: &str = "sync_cursor_artifact_rowid";

/// `meta` key: the largest `token_usage.rowid` confirmed-synced to the cloud.
///
/// Deliberately a rowid and not an `at` watermark. Token rows carry the
/// *transcript's* timestamp, which is not monotonic with respect to capture
/// order: a turn is discovered by the `Stop` that follows it, so it is always
/// back-dated relative to its trigger, and a re-read after `nuke` re-imports a
/// whole transcript at its original historical timestamps. Selecting on `at`
/// therefore skips rows permanently — which is exactly the defect this cursor
/// replaces. `rowid` is insertion-ordered by construction, so it cannot.
///
/// The cloud dedups on `TokenUsage.id` (the transcript uuid), so an
/// over-inclusive lower bound is free; under-inclusion is the only direction
/// the id cannot protect against.
pub const META_TOKEN_CURSOR: &str = "sync_cursor_token_rowid";
/// `meta` key: JSON list of ingest chunks the cloud kept rejecting, which the
/// daemon stepped past (DIRASH-0049). Read by `dira doctor`.
pub const META_SYNC_QUARANTINE: &str = "sync_quarantine";
/// `meta` keys for the batch hash chain (DIRASH-0052): the next
/// batch's `seq`, the previous acknowledged batch's hash, and the epoch.
pub const META_BATCH_SEQ: &str = "batch_seq";
pub const META_BATCH_PREV_HASH: &str = "batch_prev_hash";
pub const META_CHAIN_EPOCH: &str = "chain_epoch";
/// `meta` key: the batch the daemon last stamped, so that a retry of it is the
/// same batch, byte for byte (DIRASH-0104).
pub const META_BATCH_ATTEMPT: &str = "batch_attempt";

/// `meta` key: the last `dataEpoch` the cloud reported. A change means the cloud's
/// durable log was reset → the daemon re-sends from scratch (see [`handshake`]).
pub const META_LAST_EPOCH: &str = "sync_last_data_epoch";

/// `meta` key: the cloud's last-reported persisted watermark (`syncedEventId`),
/// cached so `dira device status` can show "in sync / cloud behind" without a round
/// trip. Advisory/display only — never drives an automatic rewind.
pub const META_CLOUD_WATERMARK: &str = "sync_cloud_watermark";

/// `meta` key: the [`crate::orchestration::LINEAGE_RULES_VERSION`] whose
/// corrected rollups were last re-sent to the cloud in full. Missing reads as
/// 0. Written only after every re-send chunk was acked (DIRASH-0045).
pub const META_LINEAGE_RULES_VERSION: &str = "lineage_rules_version";
