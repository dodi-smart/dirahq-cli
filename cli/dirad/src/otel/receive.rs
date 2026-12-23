//! OTLP/HTTP on the loopback ingress: `/v1/logs`, `/v1/metrics`, `/v1/traces`.
//!
//! Checks run cheapest first, and nothing of the body is read before the
//! bearer is right. Every refusal is a bare status: an error text could quote
//! the request (DIRASH-0090). Answers 200 once the reduced records are queued,
//! never after a database write, like the hook route.

use super::{forward, Hub};
use crate::http::{authorized, is_loopback_origin, origin_allowed};
use crate::state::AppState;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use dira_core::otel::decode::{decode, DecodeError, Encoding};
use dira_core::otel::reduce::{reduce, Reduced};
use dira_core::otel::Signal;
use futures_util::StreamExt;
use std::io::Read;
use std::sync::atomic::Ordering;
use std::time::Duration;
use time::OffsetDateTime;
use tokio::sync::mpsc::error::TrySendError;

/// Largest body on the wire. Claude Code sends up to 512 events at a time.
pub const MAX_BODY: usize = 8 * 1024 * 1024;
/// Largest body after gzip.
pub const MAX_UNPACKED: usize = 16 * 1024 * 1024;
/// Requests read or decoded at once.
pub const MAX_INFLIGHT: usize = 4;
/// Longest a sender may take over its body.
pub const READ_TIMEOUT: Duration = Duration::from_secs(10);

pub fn routes() -> Router<AppState> {
    let route = |signal: Signal| {
        post(
            move |State(state): State<AppState>, headers: HeaderMap, body: Body| async move {
                match accept(&state, signal, &headers, body).await {
                    Ok(encoding) => success(encoding),
                    Err(status) => refuse(&state.otel, status),
                }
            },
        )
    };
    Signal::ALL
        .iter()
        .fold(Router::new(), |r, s| r.route(s.path(), route(*s)))
}

/// An empty `Export*ServiceResponse` in the request's encoding.
fn success(encoding: Encoding) -> Response {
    let (kind, body) = match encoding {
        Encoding::Protobuf => ("application/x-protobuf", ""),
        Encoding::Json => ("application/json", "{}"),
    };
    ([(header::CONTENT_TYPE, kind)], body).into_response()
}

fn refuse(hub: &Hub, status: StatusCode) -> Response {
    // A wrong bearer or host is not a sender the user set up.
    if !matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        hub.refused.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(status = status.as_u16(), "refused a telemetry export");
    }
    let mut r = status.into_response();
    if status == StatusCode::SERVICE_UNAVAILABLE {
        r.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
    }
    r
}

/// A page that makes its own name resolve to 127.0.0.1 still sends that name.
fn host_allowed(headers: &HeaderMap) -> bool {
    headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(is_loopback_origin)
}

async fn accept(
    state: &AppState,
    signal: Signal,
    headers: &HeaderMap,
    body: Body,
) -> Result<Encoding, StatusCode> {
    let hub = &state.otel;
    if !host_allowed(headers) || !origin_allowed(headers) {
        return Err(StatusCode::FORBIDDEN);
    }
    if !authorized(headers, &state.bearer) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if !hub.enabled() {
        return Err(StatusCode::NOT_FOUND);
    }
    let text = |name| {
        headers
            .get(name)
            .and_then(|v: &HeaderValue| v.to_str().ok())
    };
    let kind = text(header::CONTENT_TYPE).unwrap_or_default();
    let encoding = match kind.split(';').next().unwrap_or_default().trim() {
        "application/x-protobuf" => Encoding::Protobuf,
        "application/json" => Encoding::Json,
        _ => return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE),
    };
    let gzip = match text(header::CONTENT_ENCODING) {
        None | Some("identity") => false,
        Some("gzip") => true,
        Some(_) => return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE),
    };
    let declared = text(header::CONTENT_LENGTH).and_then(|n| n.parse::<usize>().ok());
    if declared.is_some_and(|n| n > MAX_BODY) {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let permit = hub
        .inflight
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let raw = tokio::time::timeout(READ_TIMEOUT, read(body))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)??;

    // Up to 16 MB of parsing would hold an async worker the hooks need.
    let bytes = raw.clone();
    let now = OffsetDateTime::now_utc();
    let work = move || {
        // Held by the work, not the request: a sender that hangs up must not
        // free its place while the work goes on.
        let _permit = permit;
        let unpacked;
        let plain: &[u8] = if gzip {
            unpacked = unpack(&bytes)?;
            &unpacked
        } else {
            &bytes
        };
        let decoded = decode(signal, encoding, plain).map_err(|e| match e {
            DecodeError::Malformed => StatusCode::BAD_REQUEST,
            DecodeError::TooMany => StatusCode::PAYLOAD_TOO_LARGE,
        })?;
        // An original is passed on only if all of it is from a known harness.
        let ours = decoded.known_resources > 0 && decoded.foreign_resources == 0;
        Ok::<_, StatusCode>((reduce(&decoded, now), decoded.known_resources > 0, ours))
    };
    let (reduced, known, ours) = tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)??;

    enqueue(hub, reduced)?;
    if known {
        *super::lock(&hub.last_received) = Some(now);
    }
    if ours {
        forward::originals(state, signal, encoding, gzip, raw);
    }
    Ok(encoding)
}

/// Queue without waiting. A full queue asks the harness to send again.
fn enqueue(hub: &Hub, reduced: Reduced) -> Result<(), StatusCode> {
    if reduced.is_empty() {
        return Ok(());
    }
    hub.tx.try_send(reduced).map_err(|e| match e {
        TrySendError::Full(_) | TrySendError::Closed(_) => StatusCode::SERVICE_UNAVAILABLE,
    })
}

async fn read(body: Body) -> Result<Bytes, StatusCode> {
    let mut stream = body.into_data_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST)?;
        // A chunked body has no declared length to check first.
        if out.len() + chunk.len() > MAX_BODY {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out.into())
}

fn unpack(body: &[u8]) -> Result<Vec<u8>, StatusCode> {
    let mut out = Vec::new();
    flate2::read::MultiGzDecoder::new(body)
        .take(MAX_UNPACKED as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if out.len() > MAX_UNPACKED {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_loopback_host_is_served() {
        for (host, ok) in [
            ("127.0.0.1:8723", true),
            ("localhost:8723", true),
            ("[::1]:8723", true),
            ("attacker.example:8723", false),
            ("127.0.0.1.attacker.example", false),
            ("localhost.attacker.example:8723", false),
        ] {
            let mut h = HeaderMap::new();
            h.insert(header::HOST, host.parse().unwrap());
            assert_eq!(host_allowed(&h), ok, "{host}");
        }
        assert!(!host_allowed(&HeaderMap::new()));
    }
}
