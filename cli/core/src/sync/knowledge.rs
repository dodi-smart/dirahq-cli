//! Knowledge sync (M2): turn "changed since cursor" zavet rows into
//! signed-ready [`dira_contract::KnowledgeBatch`] chunks. Pure, testable
//! derivation — the daemon (`dirad::knowledge_sync`) owns scheduling,
//! signing, and transport.
//!
//! Cursors are per-table because the tables move differently: decisions and
//! specs are upserted (their `touched_seq` watermark, migration 0004),
//! trailers are insert-only (rowid), guard events are ULID-keyed (id). All
//! four blank together on a `dataEpoch` change, on `nuke`, and on
//! `dira device resync` — wipe-and-resync reproduces cloud state because the
//! cloud is idempotent by natural keys.

use crate::store::{
    ZavetCheck, ZavetDecisionRow, ZavetGuardEventSyncRow, ZavetSpecRow, ZavetTrailerSyncRow,
};
use dira_contract::{
    KnowledgeBatch, KnowledgeCheck, KnowledgeDecision, KnowledgeGuardEvent, KnowledgeLink,
    KnowledgeLoopLint, KnowledgeRepoStats, KnowledgeSpec, KnowledgeTrailerRef,
};
use serde::Deserialize;

/// `meta` key: highest `zavet_decisions.touched_seq` confirmed-synced.
pub const META_KNOWLEDGE_DECISION_CURSOR: &str = "knowledge_cursor_decision_seq";
/// `meta` key: highest `zavet_specs.touched_seq` confirmed-synced.
pub const META_KNOWLEDGE_SPEC_CURSOR: &str = "knowledge_cursor_spec_seq";
/// `meta` key: highest `zavet_trailers.rowid` confirmed-synced.
pub const META_KNOWLEDGE_TRAILER_CURSOR: &str = "knowledge_cursor_trailer_rowid";
/// `meta` key: highest `zavet_guard_events.id` (ULID) confirmed-synced.
pub const META_KNOWLEDGE_GUARD_CURSOR: &str = "knowledge_cursor_guard_event_id";
/// `meta` key: the knowledge channel's health snapshot (same shape discipline
/// as [`super::META_SYNC_HEALTH`]).
pub const META_KNOWLEDGE_HEALTH: &str = "knowledge_sync_health";
/// `meta` key prefix: RFC 3339 instant the per-repo stats snapshot was last
/// computed (`knowledge_stats_at:<canonical repo>`), throttling the git pass.
pub const META_KNOWLEDGE_STATS_PREFIX: &str = "knowledge_stats_at:";
/// `meta` key prefix: the fingerprint of the last loop lint the cloud
/// acknowledged for a repo (`knowledge_loop_lint:<canonical repo>`), so an
/// unchanged recipe is not re-sent every flush (DIRASH-0070). A cloud reset
/// clears every key under it, like a cursor. See [`loop_lint_ack`].
pub const META_KNOWLEDGE_LOOP_LINT_PREFIX: &str = "knowledge_loop_lint:";

/// What a loop lint is compared on: the whole wire entry. A new recipe blob,
/// a new catalogue or a rule change moves it. The batch id uses it too.
pub fn loop_lint_fingerprint(lint: &KnowledgeLoopLint) -> String {
    serde_json::to_string(lint).unwrap_or_default()
}

/// The `meta` write that records `lint` as acknowledged: its per-repo key and
/// its fingerprint.
pub fn loop_lint_ack(lint: &KnowledgeLoopLint) -> (String, String) {
    (
        format!("{META_KNOWLEDGE_LOOP_LINT_PREFIX}{}", lint.repo_canonical),
        loop_lint_fingerprint(lint),
    )
}

/// Guard events per chunk — the only high-volume stream. Decisions, specs,
/// trailers, and repo stats ride the final chunk (mirroring how artifacts
/// ride the last attestation chunk).
pub const KNOWLEDGE_CHUNK_ITEMS: usize = 500;

/// The tier a batch is built at. `Off` never reaches here — the daemon gates
/// before building.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnowledgeTier {
    Metadata,
    Full,
}

impl KnowledgeTier {
    pub fn label(&self) -> &'static str {
        match self {
            KnowledgeTier::Metadata => "metadata",
            KnowledgeTier::Full => "full",
        }
    }
}

/// One POST-able chunk plus the cursor bookkeeping to apply on its 2xx.
#[derive(Debug, Clone)]
pub struct KnowledgeChunk {
    pub batch: KnowledgeBatch,
    /// High-water guard-event id in THIS chunk (advance per chunk).
    pub cursor_guard_id: Option<String>,
    /// Window high-waters for the upserted/insert-only tables — applied only
    /// on the LAST chunk's ack, like the artifacts cursor.
    pub decision_seq: Option<i64>,
    pub spec_seq: Option<i64>,
    pub trailer_rowid: Option<i64>,
    /// Snapshot `meta` writes (key, value) applied on this chunk's ack, like
    /// a cursor. Only the last chunk carries any.
    pub acks: Vec<(String, String)>,
    pub is_last: bool,
}

fn decision_to_wire(row: &ZavetDecisionRow, tier: KnowledgeTier) -> KnowledgeDecision {
    KnowledgeDecision {
        repo_canonical: row.repo.clone(),
        id: row.id.clone(),
        slug: row.slug.clone(),
        status: row.status.clone(),
        supersedes: row.supersedes.clone(),
        path: row.path.clone(),
        title: row.title.clone(),
        record_sha: row.content_hash.clone(),
        first_commit: row.first_commit.clone(),
        last_commit: row.last_commit.clone(),
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
        source_session: row.source_session.clone(),
        origin: row.origin.clone(),
        verified: row.verified,
        guards: row.guards.clone(),
        corrected_by: row.corrected_by.clone(),
        links: row
            .links
            .iter()
            .map(|l| KnowledgeLink {
                kind: l.kind.clone(),
                to: l.to.clone(),
            })
            .collect(),
        checks: checks_to_wire(&row.checks, tier),
        // Content flows only at the full tier — the metadata arm never even
        // reads the column's value into the wire struct.
        body_md: match tier {
            KnowledgeTier::Full => row.body_md.clone(),
            KnowledgeTier::Metadata => None,
        },
    }
}

/// Map checks to the wire, splitting them across the tier boundary: the label
/// is metadata and always rides, the command is content and rides only at the
/// full tier. Same arm shape as `body_md` — the metadata arm never reads the
/// command into the wire struct at all.
fn checks_to_wire(checks: &[ZavetCheck], tier: KnowledgeTier) -> Vec<KnowledgeCheck> {
    checks
        .iter()
        .map(|c| KnowledgeCheck {
            label: c.label.clone(),
            command: match tier {
                KnowledgeTier::Full => Some(c.command.clone()),
                KnowledgeTier::Metadata => None,
            },
        })
        .collect()
}

fn spec_to_wire(row: &ZavetSpecRow, tier: KnowledgeTier) -> KnowledgeSpec {
    KnowledgeSpec {
        repo_canonical: row.repo.clone(),
        slug: row.slug.clone(),
        version: row.version.max(0) as u64,
        origin: row.origin.clone(),
        confidence: row.confidence.clone(),
        date: row.date.clone(),
        verified: row.verified,
        path: row.path.clone(),
        title: row.title.clone(),
        record_sha: row.content_hash.clone(),
        first_commit: row.first_commit.clone(),
        last_commit: row.last_commit.clone(),
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
        source_session: row.source_session.clone(),
        paths: row.paths.clone(),
        decisions: row.decisions.clone(),
        checks: checks_to_wire(&row.checks, tier),
        body_md: match tier {
            KnowledgeTier::Full => row.body_md.clone(),
            KnowledgeTier::Metadata => None,
        },
        // Source-backed units carry their framework provenance; the stored
        // value is already text-free, and the full-tier text is overlaid by the
        // daemon's flush (it re-reads it from the repo, never the store).
        // Native specs carry none.
        source: row.source.clone(),
    }
}

fn trailer_to_wire(row: &ZavetTrailerSyncRow, tier: KnowledgeTier) -> KnowledgeTrailerRef {
    KnowledgeTrailerRef {
        repo_canonical: row.repo.clone(),
        sha: row.sha.clone(),
        seq: row.seq.max(0) as u32,
        key: row.key.clone(),
        decision_id: row.decision_id.clone(),
        value: match tier {
            KnowledgeTier::Full => row.value.clone(),
            KnowledgeTier::Metadata => None,
        },
        // Filled by `apply_spec_refs` once the captured spec slugs are known.
        spec_refs: Vec::new(),
    }
}

/// For each `spec` trailer in `rows`, the comma-split values that EXACTLY match
/// a captured spec slug of the trailer's repo, keyed `(sha, seq)`. Slugs that
/// match nothing are dropped: they are free text (a typo, a prose phrase) and
/// only values that are already on the wire as `KnowledgeSpec.slug` may cross
/// at the metadata tier. Uses [`crate::zavet::spec_trailer_slugs`], the same
/// split the store's `zavet_trailer_values` uses.
pub fn trailer_spec_refs(
    rows: &[ZavetTrailerSyncRow],
    known_slugs_by_repo: &std::collections::HashMap<String, std::collections::BTreeSet<String>>,
) -> std::collections::HashMap<(String, u32), Vec<String>> {
    let mut out = std::collections::HashMap::new();
    for row in rows.iter().filter(|r| r.key == "spec") {
        let (Some(repo), Some(value)) = (row.repo.as_ref(), row.value.as_ref()) else {
            continue;
        };
        let Some(known) = known_slugs_by_repo.get(repo) else {
            continue;
        };
        let mut refs: Vec<String> = Vec::new();
        for slug in crate::zavet::spec_trailer_slugs(value) {
            if known.contains(&slug) && !refs.contains(&slug) {
                refs.push(slug);
            }
        }
        if !refs.is_empty() {
            out.insert((row.sha.clone(), row.seq.max(0) as u32), refs);
        }
    }
    out
}

/// Fill `spec_refs` on a batch's trailer refs from [`trailer_spec_refs`].
/// Metadata at every tier: it survives `strip_content`.
pub fn apply_spec_refs(
    batch: &mut KnowledgeBatch,
    refs: &std::collections::HashMap<(String, u32), Vec<String>>,
) {
    for t in batch.trailer_refs.iter_mut().filter(|t| t.key == "spec") {
        if let Some(r) = refs.get(&(t.sha.clone(), t.seq)) {
            t.spec_refs = r.clone();
        }
    }
}

fn event_to_wire(row: &ZavetGuardEventSyncRow) -> KnowledgeGuardEvent {
    KnowledgeGuardEvent {
        id: row.id.clone(),
        at: row.at.clone(),
        repo_canonical: row.repo.clone(),
        decision_id: row.decision_id.clone(),
        kind: row.kind.clone(),
        file_path: row.file_path.clone(),
        session_id: row.session_id.clone(),
    }
}

/// Deterministic batch id over the covered item identities + tier: a
/// crash-retry of the same window re-sends identical bytes and the cloud
/// no-ops on the duplicate `batchId`; a knob upgrade to `full` re-ships the
/// same items under a NEW id so the cloud re-unpacks with content.
/// `repo_stats` deliberately does not participate — it is a snapshot, not a
/// cursor stream, and must not change the identity of the covered window.
///
/// Public so the daemon can recompute the id after downgrading a batch in
/// place with [`KnowledgeBatch::strip_content`] (the `content_not_allowed`
/// retry): the tier participates in the id, so the stripped re-send must not
/// reuse the full-tier id.
pub fn knowledge_batch_id(batch: &KnowledgeBatch) -> String {
    let mut ids: Vec<String> = Vec::new();
    for d in &batch.decisions {
        ids.push(format!(
            "d:{}:{}:{}",
            d.repo_canonical,
            d.id,
            d.record_sha.as_deref().unwrap_or("")
        ));
    }
    for s in &batch.specs {
        let mut id = format!(
            "s:{}:{}:{}",
            s.repo_canonical,
            s.slug,
            s.record_sha.as_deref().unwrap_or("")
        );
        // A source unit's state, counts and drift move without its files (a
        // `removed` mark keeps the same record_sha), and the cloud no-ops a
        // repeated batchId — so the metadata participates in the identity.
        if let Some(src) = &s.source {
            id.push(':');
            id.push_str(&serde_json::to_string(src).unwrap_or_default());
        }
        ids.push(id);
    }
    for t in &batch.trailer_refs {
        ids.push(format!("t:{}:{}", t.sha, t.seq));
    }
    for g in &batch.guard_events {
        ids.push(format!("g:{}", g.id));
    }
    // A snapshot like `repo_stats`, but it must take part, with the build
    // time: the daemon re-sends a lint only when it differs from the last ack,
    // and a recipe reverted A -> B -> A would otherwise re-send A under the id
    // the cloud already holds, which it no-ops. Re-applying a lint is an upsert.
    for l in &batch.loop_lints {
        ids.push(format!(
            "l:{}@{}",
            loop_lint_fingerprint(l),
            batch.generated_at
        ));
    }
    ids.push(format!("tier:{}", batch.tier));
    ids.sort_unstable();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let lo = super::batch::fnv1a(&refs, 0xcbf29ce484222325);
    let hi = super::batch::fnv1a(&refs, 0x100000001b3);
    ulid::Ulid::from(((hi as u128) << 64) | lo as u128).to_string()
}

/// Build the chunked batches for one flush window. Guard events split into
/// [`KNOWLEDGE_CHUNK_ITEMS`]-sized chunks; every other stream (and the stats
/// snapshot) rides the last chunk. An entirely empty window yields no chunks.
#[allow(clippy::too_many_arguments)]
pub fn build_knowledge_batches(
    device_id: &str,
    generated_at: &str,
    tier: KnowledgeTier,
    decisions: &[(i64, ZavetDecisionRow)],
    specs: &[(i64, ZavetSpecRow)],
    trailers: &[ZavetTrailerSyncRow],
    guard_events: &[ZavetGuardEventSyncRow],
    repo_stats: Vec<KnowledgeRepoStats>,
    loop_lints: Vec<KnowledgeLoopLint>,
) -> Vec<KnowledgeChunk> {
    let has_tail = !decisions.is_empty()
        || !specs.is_empty()
        || !trailers.is_empty()
        || !repo_stats.is_empty()
        || !loop_lints.is_empty();
    if guard_events.is_empty() && !has_tail {
        return Vec::new();
    }

    let decision_seq = decisions.iter().map(|(s, _)| *s).max();
    let spec_seq = specs.iter().map(|(s, _)| *s).max();
    let trailer_rowid = trailers.iter().map(|t| t.rowid).max();

    let mut chunks: Vec<KnowledgeChunk> = Vec::new();
    let mut event_slices: Vec<&[ZavetGuardEventSyncRow]> =
        guard_events.chunks(KNOWLEDGE_CHUNK_ITEMS).collect();
    if event_slices.is_empty() {
        event_slices.push(&[]);
    }
    let n = event_slices.len();
    for (i, slice) in event_slices.into_iter().enumerate() {
        let is_last = i + 1 == n;
        let mut batch = KnowledgeBatch {
            batch_id: String::new(),
            device_id: device_id.to_string(),
            generated_at: generated_at.to_string(),
            tier: tier.label().to_string(),
            decisions: Vec::new(),
            specs: Vec::new(),
            trailer_refs: Vec::new(),
            guard_events: slice.iter().map(event_to_wire).collect(),
            repo_stats: Vec::new(),
            loop_lints: Vec::new(),
        };
        if is_last {
            batch.decisions = decisions
                .iter()
                .map(|(_, d)| decision_to_wire(d, tier))
                .collect();
            batch.specs = specs.iter().map(|(_, s)| spec_to_wire(s, tier)).collect();
            batch.trailer_refs = trailers.iter().map(|t| trailer_to_wire(t, tier)).collect();
            batch.repo_stats = repo_stats.clone();
            batch.loop_lints = loop_lints.clone();
        }
        batch.batch_id = knowledge_batch_id(&batch);
        chunks.push(KnowledgeChunk {
            cursor_guard_id: slice.iter().map(|e| e.id.clone()).max(),
            decision_seq: if is_last { decision_seq } else { None },
            spec_seq: if is_last { spec_seq } else { None },
            trailer_rowid: if is_last { trailer_rowid } else { None },
            acks: if is_last {
                loop_lints.iter().map(loop_lint_ack).collect()
            } else {
                Vec::new()
            },
            is_last,
            batch,
        });
    }
    chunks
}

/// The knowledge endpoint's response `sync` block (unsigned, response-only,
/// tolerant — mirrors [`super::handshake::SyncBlock`] with the channel's own
/// watermark name).
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeSyncBlock {
    /// Cloud's persisted knowledge watermark for this device. Advisory.
    #[serde(default)]
    pub knowledge_synced_id: Option<String>,
    /// Opaque token that changes when the cloud's data was reset.
    #[serde(default)]
    pub data_epoch: Option<String>,
}

/// Tolerantly-parsed `POST /api/v1/knowledge` response body (2xx or 4xx).
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeResponse {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub batch_id: String,
    /// Stable machine code on errors, e.g. `knowledge_disabled`,
    /// `content_not_allowed`, `unknown_device`, `bad_signature`.
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub accepted: u64,
    #[serde(default)]
    pub duplicates: u64,
    #[serde(default)]
    pub sync: KnowledgeSyncBlock,
}

/// Parse a knowledge response body.
///
/// An empty body stays `Ok(default)`; a non-empty one that won't parse returns
/// its error so the caller can decide. On a 2xx that is drift worth warning
/// about — an all-default response drops the `dataEpoch` the reset handshake
/// rides on. On an error body it usually isn't, and the caller falls back
/// quietly. See [`super::drift`] (#104).
pub fn parse_knowledge_response(body: &str) -> Result<KnowledgeResponse, serde_json::Error> {
    if body.trim().is_empty() {
        return Ok(KnowledgeResponse::default());
    }
    serde_json::from_str(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decision(id: &str, seq: i64) -> (i64, ZavetDecisionRow) {
        (
            seq,
            ZavetDecisionRow {
                repo: "github.com/acme/api".into(),
                id: id.into(),
                title: Some("T".into()),
                path: format!(".zavet/decisions/{id}.md"),
                body_md: Some("secret prose".into()),
                content_hash: Some("blob".into()),
                guards: vec!["src/**".into()],
                ..Default::default()
            },
        )
    }

    fn event(id: &str) -> ZavetGuardEventSyncRow {
        ZavetGuardEventSyncRow {
            id: id.into(),
            at: "t".into(),
            repo: Some("github.com/acme/api".into()),
            decision_id: "D-0001".into(),
            kind: "guard_blocked".into(),
            file_path: None,
            session_id: None,
        }
    }

    #[test]
    fn empty_window_builds_nothing() {
        let chunks = build_knowledge_batches(
            "d",
            "t",
            KnowledgeTier::Metadata,
            &[],
            &[],
            &[],
            &[],
            Vec::new(),
            Vec::new(),
        );
        assert!(chunks.is_empty());
    }

    #[test]
    fn guard_events_chunk_and_tail_rides_last() {
        let events: Vec<_> = (0..KNOWLEDGE_CHUNK_ITEMS + 3)
            .map(|i| event(&format!("01J{i:06}")))
            .collect();
        let ds = [decision("D-0001", 7)];
        let chunks = build_knowledge_batches(
            "d",
            "t",
            KnowledgeTier::Metadata,
            &ds,
            &[],
            &[],
            &events,
            Vec::new(),
            Vec::new(),
        );
        assert_eq!(chunks.len(), 2);
        assert!(!chunks[0].is_last);
        assert!(chunks[0].batch.decisions.is_empty());
        assert_eq!(chunks[0].batch.guard_events.len(), KNOWLEDGE_CHUNK_ITEMS);
        assert!(chunks[0].decision_seq.is_none());
        assert!(chunks[1].is_last);
        assert_eq!(chunks[1].batch.guard_events.len(), 3);
        assert_eq!(chunks[1].batch.decisions.len(), 1);
        assert_eq!(chunks[1].decision_seq, Some(7));
        // Per-chunk guard cursor is that chunk's max event id.
        assert_eq!(
            chunks[0].cursor_guard_id.as_deref(),
            Some(format!("01J{:06}", KNOWLEDGE_CHUNK_ITEMS - 1).as_str())
        );
    }

    #[test]
    fn a_loop_lint_alone_builds_a_batch_whose_id_follows_the_recipe() {
        let lint = |oid: &str| KnowledgeLoopLint {
            repo_canonical: "github.com/acme/api".into(),
            recipe_path: ".dira/loop.yml".into(),
            recipe_blob_oid: oid.into(),
            catalogue_version: 2,
            results: vec![],
        };
        let build_at = |oid: &str, at: &str| {
            build_knowledge_batches(
                "d",
                at,
                KnowledgeTier::Metadata,
                &[],
                &[],
                &[],
                &[],
                Vec::new(),
                vec![lint(oid)],
            )
        };
        let build = |oid: &str| build_at(oid, "t");
        let a = build("aaaa");
        assert_eq!(a.len(), 1, "a lint alone is worth a batch");
        assert_eq!(a[0].batch.loop_lints.len(), 1);
        assert_eq!(a[0].batch.batch_id, build("aaaa")[0].batch.batch_id);
        assert_ne!(a[0].batch.batch_id, build("bbbb")[0].batch.batch_id);
        // A recipe reverted to an earlier blob is a new send, not a replay
        // the cloud would no-op.
        assert_ne!(
            a[0].batch.batch_id,
            build_at("aaaa", "t2")[0].batch.batch_id
        );
    }

    #[test]
    fn only_the_last_chunk_acks_the_loop_lint() {
        let lint = KnowledgeLoopLint {
            repo_canonical: "github.com/acme/api".into(),
            recipe_path: ".dira/loop.yml".into(),
            recipe_blob_oid: "aaaa".into(),
            catalogue_version: 2,
            results: vec![],
        };
        let events: Vec<_> = (0..KNOWLEDGE_CHUNK_ITEMS + 1)
            .map(|i| event(&format!("01J{i:06}")))
            .collect();
        let chunks = build_knowledge_batches(
            "d",
            "t",
            KnowledgeTier::Metadata,
            &[],
            &[],
            &[],
            &events,
            Vec::new(),
            vec![lint.clone()],
        );
        assert_eq!(chunks.len(), 2);
        assert!(chunks[0].acks.is_empty());
        assert_eq!(
            chunks[1].acks,
            vec![(
                "knowledge_loop_lint:github.com/acme/api".to_string(),
                loop_lint_fingerprint(&lint)
            )]
        );
    }

    #[test]
    fn batch_id_is_deterministic_and_tier_sensitive() {
        let ds = [decision("D-0001", 1)];
        let build = |tier| {
            build_knowledge_batches("d", "t", tier, &ds, &[], &[], &[], Vec::new(), Vec::new())
                .pop()
                .unwrap()
                .batch
                .batch_id
        };
        let a = build(KnowledgeTier::Metadata);
        let b = build(KnowledgeTier::Metadata);
        let c = build(KnowledgeTier::Full);
        assert_eq!(a, b, "same window + tier must re-produce the same id");
        assert_ne!(a, c, "a tier upgrade must produce a new id");
    }

    #[test]
    fn metadata_tier_never_serializes_content() {
        let ds = [decision("D-0001", 1)];
        let trailers = [ZavetTrailerSyncRow {
            rowid: 1,
            sha: "sha".into(),
            repo: None,
            key: "why".into(),
            value: Some("secret trailer prose".into()),
            decision_id: None,
            seq: 0,
        }];
        let chunk = build_knowledge_batches(
            "d",
            "t",
            KnowledgeTier::Metadata,
            &ds,
            &[],
            &trailers,
            &[],
            Vec::new(),
            Vec::new(),
        )
        .pop()
        .unwrap();
        let json = serde_json::to_string(&chunk.batch).unwrap();
        assert!(!json.contains("secret"));
        assert!(!json.contains("bodyMd"));
        assert!(!json.contains("\"value\""));
        // Titles are metadata by design and survive.
        assert!(json.contains("\"title\""));
    }

    #[test]
    fn full_tier_carries_content() {
        let ds = [decision("D-0001", 1)];
        let chunk = build_knowledge_batches(
            "d",
            "t",
            KnowledgeTier::Full,
            &ds,
            &[],
            &[],
            &[],
            Vec::new(),
            Vec::new(),
        )
        .pop()
        .unwrap();
        let json = serde_json::to_string(&chunk.batch).unwrap();
        assert!(json.contains("secret prose"));
    }

    #[test]
    fn knowledge_response_parses_tolerantly() {
        let r = parse_knowledge_response(
            r#"{"status":"accepted","batchId":"01K","accepted":3,"duplicates":1,
                "sync":{"knowledgeSyncedId":"01X","dataEpoch":"ep-2"}}"#,
        )
        .unwrap();
        assert_eq!(r.status, "accepted");
        assert_eq!(r.accepted, 3);
        assert_eq!(r.sync.data_epoch.as_deref(), Some("ep-2"));
        let empty = parse_knowledge_response("").expect("an empty body stays OK");
        assert!(empty.error.is_empty());
        let err = parse_knowledge_response(r#"{"error":"content_not_allowed"}"#).unwrap();
        assert_eq!(err.error, "content_not_allowed");
    }

    /// #104: a non-empty body the contract can't read reports its error rather
    /// than collapsing to all-default. The 2xx caller warns on it; the error-body
    /// caller deliberately falls back quietly (a proxy's HTML is not drift).
    #[test]
    fn a_drifted_knowledge_body_reports_an_error() {
        assert!(parse_knowledge_response(r#"{"accepted":"three"}"#).is_err());
        assert!(parse_knowledge_response("<html>502 Bad Gateway</html>").is_err());
        assert!(
            parse_knowledge_response("<html>502</html>")
                .unwrap_or_default()
                .error
                .is_empty(),
            "the error-body caller's quiet fallback still yields a usable default"
        );
    }

    // -- source-backed specs ---------------------------------------------------

    fn source_row(state: &str) -> ZavetSpecRow {
        ZavetSpecRow {
            repo: "github.com/acme/api".into(),
            slug: "openspec:add-csv-import".into(),
            path: "openspec/changes/add-csv-import/proposal.md".into(),
            origin: Some("external".into()),
            verified: Some(false),
            content_hash: Some("rs1".into()),
            // A row never holds text, whatever the resolver once returned.
            body_md: None,
            source: Some(dira_contract::SpecSource {
                kind: "openspec".into(),
                id: "add-csv-import".into(),
                root: "openspec".into(),
                state: state.into(),
                requirement_refs: vec![dira_contract::RequirementRef {
                    id: "R1".into(),
                    state: "added".into(),
                    scenarios: 2,
                    capability: None,
                }],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_source_spec_maps_its_metadata_and_no_text_at_the_metadata_tier() {
        let w = spec_to_wire(&source_row("active"), KnowledgeTier::Metadata);
        let src = w.source.as_ref().expect("source rides the wire");
        assert_eq!(
            (src.kind.as_str(), src.state.as_str()),
            ("openspec", "active")
        );
        assert_eq!(src.requirement_refs[0].id, "R1");
        assert_eq!(w.record_sha.as_deref(), Some("rs1"));
        assert!(w.body_md.is_none());
        assert!(src.requirement_bodies.is_empty() && src.summary_md.is_none());
        // A native spec carries none.
        let native = spec_to_wire(&ZavetSpecRow::default(), KnowledgeTier::Full);
        assert!(native.source.is_none());
    }

    #[test]
    fn the_batch_id_moves_with_a_source_units_state_but_not_a_native_specs() {
        let build = |state: &str| {
            build_knowledge_batches(
                "d",
                "t",
                KnowledgeTier::Metadata,
                &[],
                &[(1, source_row(state))],
                &[],
                &[],
                Vec::new(),
                Vec::new(),
            )
            .remove(0)
            .batch
            .batch_id
        };
        assert_eq!(build("active"), build("active"));
        assert_ne!(
            build("active"),
            build("removed"),
            "same record_sha, different state: the cloud must not dedupe the removal"
        );
    }

    fn spec_trailer_row(
        sha: &str,
        seq: i64,
        repo: Option<&str>,
        value: &str,
    ) -> ZavetTrailerSyncRow {
        ZavetTrailerSyncRow {
            rowid: seq,
            sha: sha.into(),
            repo: repo.map(str::to_string),
            key: "spec".into(),
            value: Some(value.into()),
            decision_id: None,
            seq,
        }
    }

    #[test]
    fn spec_refs_keep_only_exact_matches_to_captured_slugs_and_survive_the_strip() {
        let repo = "github.com/acme/api";
        let rows = vec![
            spec_trailer_row(
                "c1",
                0,
                Some(repo),
                " openspec:add-csv-import , capture-pipeline,, typo-slug",
            ),
            spec_trailer_row("c2", 0, Some(repo), "openspec:add-csv-import-v2"),
            spec_trailer_row("c3", 0, Some("github.com/other/repo"), "capture-pipeline"),
            spec_trailer_row("c4", 0, None, "capture-pipeline"),
            // A non-spec trailer is never touched.
            ZavetTrailerSyncRow {
                key: "why".into(),
                ..spec_trailer_row("c5", 0, Some(repo), "capture-pipeline")
            },
        ];
        let mut known = std::collections::HashMap::new();
        known.insert(
            repo.to_string(),
            ["openspec:add-csv-import", "capture-pipeline"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        );
        let refs = trailer_spec_refs(&rows, &known);
        assert_eq!(
            refs.get(&("c1".into(), 0)).unwrap(),
            &vec![
                "openspec:add-csv-import".to_string(),
                "capture-pipeline".to_string()
            ],
            "exact matches only; the typo is free text and stays off the wire"
        );
        assert_eq!(
            refs.len(),
            1,
            "no match, other repo, no repo, non-spec key: all omitted"
        );

        let mut batch = build_knowledge_batches(
            "d",
            "t",
            KnowledgeTier::Full,
            &[],
            &[],
            &rows,
            &[],
            Vec::new(),
            Vec::new(),
        )
        .remove(0)
        .batch;
        apply_spec_refs(&mut batch, &refs);
        let c1 = batch.trailer_refs.iter().find(|t| t.sha == "c1").unwrap();
        assert_eq!(c1.spec_refs.len(), 2);
        assert!(c1.value.is_some());
        batch.strip_content();
        let c1 = batch.trailer_refs.iter().find(|t| t.sha == "c1").unwrap();
        assert!(c1.value.is_none(), "the free text is content");
        assert_eq!(c1.spec_refs.len(), 2, "the exact-match slugs are metadata");
    }
}
