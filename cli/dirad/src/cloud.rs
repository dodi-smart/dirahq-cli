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
            Self::SignatureRejected(_) => "signature_rejected",
            Self::SchemaSkew(_) => "schema_skew",
            Self::PayloadTooLarge(_) => "payload_too_large",
            Self::Rejected(_) => "rejected",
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
}

impl Link {
    pub fn url(&self, route: &str) -> String {
        format!("{}{route}", self.base)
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
/// `recordsMissing` is the caller's to act on, with [`all_stored`], after it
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

/// `Err` when the cloud says part of the batch is still missing.
pub(crate) fn all_stored(ack: &SyncAck) -> Result<(), SyncError> {
    match ack.records_missing {
        0 => Ok(()),
        n => Err(SyncError::RecordsMissing(n)),
    }
}

/// Whether to set a batch aside after `err`: it was refused
/// [`crate::quarantine::THRESHOLD`] times in a row, for its own content, by a
/// cloud whose generation was just checked again.
///
/// `Err` when that check fails. The refusal is then not counted, because
/// nothing says it came from this device's cloud.
pub(crate) async fn set_aside(
    state: &AppState,
    streak_key: &str,
    bounds: &crate::quarantine::ChunkBounds,
    err: &SyncError,
) -> Result<bool, SyncError> {
    if !err.is_about_the_batch() {
        return Ok(false);
    }
    state.cloud.forget();
    state.cloud.open(state).await?;
    Ok(
        crate::quarantine::note_rejection_on(&state.store, streak_key, bounds, &err.to_string())
            .await
            .is_some(),
    )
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
            SyncError::SignatureRejected(s()),
            SyncError::SchemaSkew(s()),
            SyncError::Fatal(s()),
        ] {
            assert!(!e.is_about_the_batch(), "{e:?}");
        }
    }
}
