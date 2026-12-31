//! Which cloud this daemon may talk to, and how every sender reads its answers
//! (DIRASH-0079).
//!
//! Every device→cloud task asks [`Gate::open`] first. It answers with a [`Link`]
//! only when a cloud is configured, the device is linked, and
//! `GET /api/device/v1/meta` was read in the last ten minutes and named the
//! generation the device was linked to. Otherwise nothing is sent.
//!
//! The same generation also travels in each envelope, so a cloud that was
//! replaced between two reads refuses the request itself.

use crate::state::AppState;
use dira_contract::{error_codes, ErrorResponse, SyncAck, SCHEMA_VERSION};
use dira_core::identity;
use dira_core::store::ResetMark;
use dira_core::sync::meta::{read_meta, too_old_for, MetaError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long one reading of the meta is good for.
const META_FRESH: Duration = Duration::from_secs(600);

/// Errors that distinguish "retry later" from "stop until a human acts".
#[derive(Debug)]
pub(crate) enum SyncError {
    /// Network, 5xx or 429. `retry_after` carries the cloud's requested wait
    /// when it gave one; the caller honors it over its own backoff.
    Transient {
        message: String,
        retry_after: Option<Duration>,
    },
    /// Nothing at this address speaks the device contract: 404, 410, or a meta
    /// that is not one. Sync pauses. Never about a batch.
    CloudMissing(String),
    /// Another cloud than the one this device is linked to. Sync pauses until
    /// the right one is back or the person links again. Never about a batch.
    WrongGeneration(String),
    /// The cloud took the batch and says it could not store all of it.
    RecordsMissing(u64),
    /// 401 `unknown_device`: the device needs a new link.
    ReLinkRequired,
    /// 403 `runner_revoked`: the token this device was linked with was revoked.
    RunnerRevoked,
    /// 401 `bad_signature`: the key we signed with is not the registered one
    /// (typically an interrupted rotation). Identical bytes cannot succeed.
    SignatureRejected(String),
    /// The cloud does not read our contract major. Pause until one side is
    /// updated.
    SchemaSkew(String),
    /// Too large (413): one oversized record, because batches are bounded by
    /// construction.
    PayloadTooLarge(String),
    /// 400 or 422 with a typed error: about this batch.
    Rejected(String),
    /// A resync, a nuke, a new link or a cloud that lost its log came in between.
    /// What was sent before it advances nothing (DIRASH-0105). No failure: send
    /// again from where the reset put the cursors.
    Reset,
    /// Anything else: a local failure, or an answer that names no cause.
    Fatal(String),
}

impl SyncError {
    /// The stable code for the health snapshot.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Transient { .. } => "transient",
            Self::CloudMissing(_) => "cloud_missing",
            Self::WrongGeneration(_) => "wrong_generation",
            Self::RecordsMissing(_) => "records_missing",
            Self::ReLinkRequired => "unknown_device",
            Self::RunnerRevoked => "runner_revoked",
            Self::SignatureRejected(_) => "signature_rejected",
            Self::SchemaSkew(_) => "schema_skew",
            Self::PayloadTooLarge(_) => "payload_too_large",
            Self::Rejected(_) => "rejected",
            Self::Reset => "reset",
            Self::Fatal(_) => "fatal",
        }
    }

    /// Whether the cloud judged the batch itself, so the same bytes will fail
    /// again. Only these may ever set a batch aside (DIRASH-0049).
    pub fn is_about_the_batch(&self) -> bool {
        matches!(self, Self::PayloadTooLarge(_) | Self::Rejected(_))
    }

    /// Whether what we know about the cloud is in doubt, so the next sender
    /// reads the meta again.
    fn doubts_the_cloud(&self) -> bool {
        matches!(self, Self::CloudMissing(_) | Self::WrongGeneration(_))
    }
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReLinkRequired => write!(f, "unknown_device"),
            Self::RunnerRevoked => write!(f, "the runner token was revoked"),
            Self::Reset => write!(f, "sync was reset in between"),
            Self::RecordsMissing(n) => write!(f, "the cloud could not store {n} record(s)"),
            Self::Transient { message: m, .. }
            | Self::CloudMissing(m)
            | Self::WrongGeneration(m)
            | Self::SignatureRejected(m)
            | Self::SchemaSkew(m)
            | Self::PayloadTooLarge(m)
            | Self::Rejected(m)
            | Self::Fatal(m) => f.write_str(m),
        }
    }
}

impl From<MetaError> for SyncError {
    fn from(e: MetaError) -> Self {
        match e {
            MetaError::Unreachable {
                message,
                retry_after,
            } => Self::Transient {
                message,
                retry_after,
            },
            MetaError::NotACloud(m) => Self::CloudMissing(m),
        }
    }
}

/// An open way to the linked cloud.
#[derive(Debug, Clone)]
pub(crate) struct Link {
    base: String,
    pub device_id: String,
    /// Goes into every envelope.
    pub generation: String,
    /// Whether ingest takes zstd bodies.
    pub zstd: bool,
    /// The resets seen when this link was opened. Whatever is learned over it is
    /// written with [`advance`], or not at all.
    pub since: ResetMark,
}

impl Link {
    pub fn url(&self, route: &str) -> String {
        format!("{}{route}", self.base)
    }
}

/// Write down what the cloud now has: the only way a cursor, the chain or any
/// other place in a stream moves forward (DIRASH-0105). [`SyncError::Reset`] when
/// there was a reset since `since`, and nothing is written.
pub(crate) async fn advance(
    store: &dira_core::Store,
    since: ResetMark,
    pairs: &[(&str, &str)],
) -> Result<(), SyncError> {
    unless_reset(store.meta_set_since(since, pairs).await)
}

/// [`SyncError::Reset`] when there was a reset since `since`. Asked before each
/// send, so that nothing more of an old window goes out.
pub(crate) async fn check(store: &dira_core::Store, since: ResetMark) -> Result<(), SyncError> {
    unless_reset(store.reset_mark().await.map(|now| now == since))
}

fn unless_reset(written: Result<bool, dira_core::Error>) -> Result<(), SyncError> {
    match written {
        Ok(true) => Ok(()),
        Ok(false) => Err(SyncError::Reset),
        Err(e) => Err(SyncError::Fatal(format!("record the sync progress: {e}"))),
    }
}

/// The last good reading of the meta. Shared by every sender.
#[derive(Clone, Default)]
pub struct Gate {
    seen: Arc<Mutex<Option<Seen>>>,
}

struct Seen {
    at: Instant,
    generation: String,
    zstd: bool,
}

impl Gate {
    /// A way to the linked cloud, or `None` when none is configured or the
    /// device is not linked: then nothing leaves this machine, not even a meta
    /// request.
    pub(crate) async fn open(&self, state: &AppState) -> Result<Option<Link>, SyncError> {
        let Some(url) = state.config.cloud_url.as_deref() else {
            return Ok(None);
        };
        let read = |e| SyncError::Fatal(format!("read the device's link: {e}"));
        // First: a reset after this is then always noticed.
        let since = state.store.reset_mark().await.map_err(read)?;
        let Some(device_id) = identity::device_id(&state.store).await.map_err(read)? else {
            return Ok(None);
        };
        let Some(generation) = identity::generation(&state.store).await.map_err(read)? else {
            // `bind_device` writes both at once, so this store was edited.
            return Err(SyncError::ReLinkRequired);
        };
        let base = url.trim_end_matches('/').to_string();
        let known = self.lock().as_ref().and_then(|s| {
            (s.at.elapsed() < META_FRESH && s.generation == generation).then_some(s.zstd)
        });
        let zstd = match known {
            Some(zstd) => zstd,
            None => {
                let meta = read_meta(&state.http, &base).await?;
                if meta.generation != generation {
                    self.forget();
                    return Err(SyncError::WrongGeneration(format!(
                        "{base} is not the cloud this device is linked to"
                    )));
                }
                if too_old_for(&meta) {
                    self.forget();
                    return Err(SyncError::SchemaSkew(format!(
                        "{base} accepts contract {} and newer, this dira has {SCHEMA_VERSION}",
                        meta.min_schema_version
                    )));
                }
                let zstd = meta
                    .accept_encodings
                    .iter()
                    .any(|e| e.eq_ignore_ascii_case("zstd"));
                *self.lock() = Some(Seen {
                    at: Instant::now(),
                    generation: generation.clone(),
                    zstd,
                });
                zstd
            }
        };
        Ok(Some(Link {
            base,
            device_id,
            generation,
            zstd,
            since,
        }))
    }

    /// Whether a cloud is configured and the device is linked. No request.
    pub(crate) async fn wanted(&self, state: &AppState) -> bool {
        // A failed read counts as linked, so that `open` gets to report it.
        state.config.cloud_url.is_some()
            && !matches!(identity::device_id(&state.store).await, Ok(None))
    }

    /// A link from what is already known, without a request: for the last beat
    /// on the way out.
    pub(crate) async fn open_if_known(&self, state: &AppState) -> Option<Link> {
        let known = self
            .lock()
            .as_ref()
            .is_some_and(|s| s.at.elapsed() < META_FRESH);
        if !known {
            return None;
        }
        self.open(state).await.ok().flatten()
    }

    /// Read the meta again before the next send.
    pub(crate) fn forget(&self) {
        *self.lock() = None;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Seen>> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Parse a `Retry-After` response header (seconds form) into a [`Duration`].
/// `None` when the header is absent or not a plain integer.
pub(crate) fn retry_after_from_headers(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(dira_core::sync::parse_retry_after_secs)
        .map(Duration::from_secs)
}

/// Classify a non-2xx answer, the same way for every sender
/// ([`dira_contract::routes`] has the table).
pub(crate) async fn refusal(gate: &Gate, resp: reqwest::Response) -> SyncError {
    refusal_with_code(gate, resp).await.1
}

/// [`refusal`], with the typed code for a sender that knows more of them. Empty
/// when the body has none.
pub(crate) async fn refusal_with_code(gate: &Gate, resp: reqwest::Response) -> (String, SyncError) {
    let status = resp.status();
    let header_wait = retry_after_from_headers(resp.headers());
    let body = resp.text().await.unwrap_or_default();
    let code = serde_json::from_str::<ErrorResponse>(&body)
        .map(|e| e.error)
        .unwrap_or_default();
    let said = || {
        format!(
            "the cloud answered {status}: {}",
            dira_core::sync::body_head(&body)
        )
    };
    let err = match (status.as_u16(), code.as_str()) {
        (429, _) => SyncError::Transient {
            message: said(),
            retry_after: header_wait.or_else(|| {
                dira_core::sync::parse_retry_after_body(&body).map(Duration::from_secs)
            }),
        },
        (500.., _) => SyncError::Transient {
            message: said(),
            retry_after: header_wait,
        },
        // Before the codes: whatever the body says, the route is not there.
        (404 | 410, _) => SyncError::CloudMissing(said()),
        (_, error_codes::WRONG_GENERATION) => SyncError::WrongGeneration(said()),
        (_, error_codes::UNKNOWN_DEVICE) => SyncError::ReLinkRequired,
        (_, error_codes::RUNNER_REVOKED) => SyncError::RunnerRevoked,
        (_, error_codes::BAD_SIGNATURE) => SyncError::SignatureRejected(said()),
        (_, error_codes::UNSUPPORTED_SCHEMA_VERSION) => SyncError::SchemaSkew(said()),
        (413, _) => SyncError::PayloadTooLarge(said()),
        // Without a typed code it came from something in between.
        (400 | 422, code) if !code.is_empty() => SyncError::Rejected(said()),
        _ => SyncError::Fatal(said()),
    };
    if err.doubts_the_cloud() {
        gate.forget();
    }
    (code, err)
}

/// Read a 2xx answer as the acknowledgement of `batch_id`. An answer that is
/// not one acknowledges nothing.
///
/// `recordsMissing` is the caller's to act on, with [`settle`], after it
/// has looked at the data epoch.
pub(crate) async fn ack(
    gate: &Gate,
    resp: reqwest::Response,
    batch_id: &str,
) -> Result<SyncAck, SyncError> {
    let body = resp.text().await.map_err(|e| SyncError::Transient {
        message: format!("read the acknowledgement: {e}"),
        retry_after: None,
    })?;
    dira_core::sync::parse_ack(&body, batch_id).map_err(|e| {
        gate.forget();
        SyncError::Transient {
            message: format!(
                "a success that acknowledges nothing ({e}): {}",
                dira_core::sync::body_head(&body)
            ),
            retry_after: None,
        }
    })
}

/// How often a batch goes out before the daemon accepts that some of its records
/// stay missing. With the usual backoff that takes about half a minute.
pub(crate) const GAP_ATTEMPTS: u32 = 5;

/// What an acknowledgement is about, for [`settle`].
pub(crate) struct Sent<'a> {
    pub stream: &'a str,
    /// Where in the stream the batch starts. Not the batch id: that changes when
    /// new activity joins a retried window, and the attempts must still add up.
    pub position: String,
    /// The oldest event in the batch.
    pub since: Option<time::OffsetDateTime>,
}

/// Decide whether an acknowledged batch is done with.
///
/// `Err` while records are missing and it is worth sending again. After
/// [`GAP_ATTEMPTS`] the gap is written down and the answer is `Ok`: the caller
/// moves on, so one record the cloud cannot store never blocks the rest.
///
/// Some streams start over on a retry and send acknowledged batches again. So a
/// success ends only its own count, and a place with a known gap is not counted
/// again. Otherwise two such batches would restart each other for ever.
pub(crate) async fn settle(
    state: &AppState,
    since: ResetMark,
    sent: Sent<'_>,
    ack: &SyncAck,
) -> Result<(), SyncError> {
    use dira_core::sync::gaps::{self, Gap};
    let db = |e| SyncError::Fatal(format!("record an incomplete batch: {e}"));
    let key = format!("sync_gap_attempts:{}", sent.stream);
    let before = state.store.meta_get(&key).await.map_err(db)?;
    let attempts: Option<u32> = before.as_deref().and_then(|s| {
        let (count, position) = s.split_once(' ')?;
        (position == sent.position)
            .then(|| count.parse().ok())
            .flatten()
    });
    if ack.records_missing == 0 {
        if attempts.is_some() {
            advance(&state.store, since, &[(&key, "")]).await?;
        }
        return unless_reset(gaps::close(&state.store, since, sent.stream, &sent.position).await);
    }
    let count = attempts.unwrap_or(0) + 1;
    if count < GAP_ATTEMPTS && !gaps::noted(&state.store, sent.stream, &sent.position).await {
        let value = format!("{count} {}", sent.position);
        advance(&state.store, since, &[(&key, &value)]).await?;
        return Err(SyncError::RecordsMissing(ack.records_missing));
    }
    let gap = Gap {
        at: crate::heartbeat::fmt_rfc3339(time::OffsetDateTime::now_utc()),
        stream: sent.stream.to_string(),
        position: sent.position,
        batch_id: ack.batch_id.clone(),
        records_missing: ack.records_missing,
        since: sent.since.map(crate::heartbeat::fmt_rfc3339),
    };
    unless_reset(gaps::note(&state.store, since, gap).await)?;
    if attempts.is_some() {
        advance(&state.store, since, &[(&key, "")]).await?;
    }
    tracing::warn!(
        stream = sent.stream,
        batch_id = %ack.batch_id,
        missing = ack.records_missing,
        "sync: the cloud could not store every record of this batch. \
         Moving on; `dira device resync` sends everything again"
    );
    Ok(())
}

/// Whether to set a batch aside after `err`: it was refused
/// [`crate::quarantine::THRESHOLD`] times in a row, for its own content, by a
/// cloud whose generation was just checked again.
///
/// `Err` when that check fails, or after a reset. The refusal is then not
/// counted, because nothing says it came from this device's cloud.
pub(crate) async fn set_aside(
    state: &AppState,
    since: ResetMark,
    streak_key: &str,
    bounds: &crate::quarantine::ChunkBounds,
    err: &SyncError,
) -> Result<bool, SyncError> {
    if !err.is_about_the_batch() {
        return Ok(false);
    }
    state.cloud.forget();
    state.cloud.open(state).await?;
    let reason = err.to_string();
    crate::quarantine::note_rejection(&state.store, since, streak_key, bounds, &reason).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_or_replaced_cloud_is_never_about_the_batch() {
        let s = || "x".to_string();
        assert!(SyncError::PayloadTooLarge(s()).is_about_the_batch());
        assert!(SyncError::Rejected(s()).is_about_the_batch());
        for e in [
            SyncError::CloudMissing(s()),
            SyncError::WrongGeneration(s()),
            SyncError::RecordsMissing(1),
            SyncError::ReLinkRequired,
            SyncError::RunnerRevoked,
            SyncError::SignatureRejected(s()),
            SyncError::SchemaSkew(s()),
            SyncError::Fatal(s()),
            SyncError::Reset,
        ] {
            assert!(!e.is_about_the_batch(), "{e:?}");
        }
    }
}
