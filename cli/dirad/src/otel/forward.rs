//! Sending telemetry on to the user's own collectors (DIRASH-0092).
//!
//! A lane is one signal to one target, with its own task, backoff and queue, so
//! a dead collector holds up nothing but itself. Reduced data is read from the
//! store behind a cursor and survives a restart. Originals are only ever held in
//! memory, in a queue that drops its oldest. Delivery is at least once: a crash
//! between a send and its cursor write sends that page again.
//!
//! Header values are secrets. They are read from the keychain, go on the
//! request, and appear in no log line, status or error.

use super::{lock, signals};
use crate::heartbeat::fmt_rfc3339 as fmt;
use crate::state::AppState;
use axum::body::Bytes;
use dira_core::otel::config::{
    check_url, cursor_prefix, is_loopback, secret_account, OtelKnobs, Target,
};
use dira_core::otel::decode::Encoding;
use dira_core::otel::{encode, pb, Signal};
use dira_core::protocol::{OtelLaneView, OtelTargetView};
use dira_core::store::OtelCursor;
use dira_core::sync::{parse_retry_after_secs, Backoff};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_ENCODING, CONTENT_TYPE};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use time::OffsetDateTime;
use tokio::sync::Notify;

const BACKOFF: Backoff = Backoff {
    seed: Duration::from_secs(5),
    max: Duration::from_secs(300),
};
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const SEND_TIMEOUT: Duration = Duration::from_secs(15);
/// How often dira's own metrics go out.
const SIGNALS_EVERY: Duration = Duration::from_secs(60);
/// Rows of each kind in one reduced export.
const PAGE: i64 = 500;
/// Originals a lane holds for a target that is not taking them.
const MAX_ORIGINALS: usize = 64;
const MAX_ORIGINAL_BYTES: usize = 32 * 1024 * 1024;
/// Headers are read again this long after a failed attempt at the earliest, and
/// at once on a reload. A keychain the person has refused would ask each time.
const ASK_AGAIN: Duration = Duration::from_secs(300);
/// Largest answer read from a collector.
const MAX_ANSWER: usize = 64 * 1024;

struct Original {
    encoding: Encoding,
    gzip: bool,
    body: Bytes,
}

#[derive(Default)]
struct Originals {
    items: VecDeque<Arc<Original>>,
    bytes: usize,
}

impl Originals {
    /// Returns how many older ones had to go.
    fn push(&mut self, item: Arc<Original>) -> u64 {
        self.bytes += item.body.len();
        self.items.push_back(item);
        let mut dropped = 0;
        while self.items.len() > MAX_ORIGINALS || self.bytes > MAX_ORIGINAL_BYTES {
            let Some(old) = self.items.pop_front() else {
                break;
            };
            self.bytes -= old.body.len();
            dropped += 1;
        }
        dropped
    }

    /// Remove `item` if it is still the oldest; it may have been dropped meanwhile.
    fn pop(&mut self, item: &Arc<Original>) {
        if self.items.front().is_some_and(|f| Arc::ptr_eq(f, item)) {
            self.items.pop_front();
            self.bytes -= item.body.len();
        }
    }
}

#[derive(Default, Clone)]
struct Stats {
    sent: u64,
    dropped: u64,
    last_success: Option<OffsetDateTime>,
    error: Option<String>,
}

struct Lane {
    target: String,
    config: Target,
    signal: Signal,
    url: reqwest::Url,
    client: reqwest::Client,
    originals: Mutex<Originals>,
    wake: Notify,
    /// Cuts a backoff short: the user may just have fixed what was wrong.
    retry: Notify,
    stats: Mutex<Stats>,
    /// Read the headers again before the next send.
    stale_headers: AtomicBool,
}

/// A lane and its task. Dropping it stops the task.
pub struct Running {
    lane: Arc<Lane>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Why an attempt failed. `what` is shown to the user.
struct Failed {
    what: String,
    retry_after: Option<Duration>,
}

impl Failed {
    fn new(what: impl Into<String>) -> Self {
        Self {
            what: what.into(),
            retry_after: None,
        }
    }
}

enum Sent {
    /// Taken, except for this many records.
    Taken(u64),
    /// The collector will never take this body.
    Refused,
    TooLarge,
}

/// Make the running lanes match `knobs`. An unchanged lane keeps its queue and
/// reads its headers again, at once.
pub async fn apply(state: &AppState, knobs: &OtelKnobs) {
    let mut wanted = Vec::new();
    if knobs.enabled {
        for (name, target) in &knobs.targets {
            for signal in Signal::ALL {
                let Some(raw) = target.url(signal) else {
                    continue;
                };
                match check_url(raw, state.config.http_port) {
                    Ok(url) => wanted.push((name.clone(), target.clone(), signal, url)),
                    Err(e) => tracing::warn!(target_name = %name, "forward target ignored: {e}"),
                }
            }
        }
    }
    // Set before a lane exists, so rows that arrive from here on are sent.
    let head = state.store.otel_head().await.unwrap_or_default();
    for (name, target, signal, _) in &wanted {
        let key = format!("{}{}", cursor_prefix(name), signal.as_str());
        if !target.original && matches!(state.store.meta_get(&key).await, Ok(None)) {
            save_cursor(state, &key, head).await;
        }
    }
    let mut lanes = lock(&state.otel.lanes);
    let mut old = std::mem::take(&mut *lanes);
    for (name, config, signal, url) in wanted {
        let same = old.iter().position(|r| {
            r.lane.target == name && r.lane.signal == signal && r.lane.config == config
        });
        if let Some(i) = same {
            let kept = old.swap_remove(i);
            kept.lane.stale_headers.store(true, Ordering::Relaxed);
            kept.lane.retry.notify_one();
            lanes.push(kept);
            continue;
        }
        let client = match client(&url) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(target_name = %name, "forward target ignored: {e}");
                continue;
            }
        };
        let lane = Arc::new(Lane {
            target: name,
            config,
            signal,
            url,
            client,
            originals: Mutex::default(),
            wake: Notify::new(),
            retry: Notify::new(),
            stats: Mutex::default(),
            stale_headers: AtomicBool::new(true),
        });
        let task = tokio::spawn(run(state.clone(), lane.clone()));
        lanes.push(Running { lane, task });
    }
}

fn client(url: &reqwest::Url) -> Result<reqwest::Client, reqwest::Error> {
    let builder = dira_core::httpclient::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(SEND_TIMEOUT)
        // Following one would hand the headers to whoever it names.
        .redirect(reqwest::redirect::Policy::none());
    if is_loopback(url) {
        builder.no_proxy().build()
    } else {
        builder.build()
    }
}

/// New rows are in the store.
pub fn wake(state: &AppState) {
    for r in lock(&state.otel.lanes).iter() {
        r.lane.wake.notify_one();
    }
}

/// Queue an accepted export for the lanes that asked for originals. In memory
/// only, and never waits.
pub fn originals(state: &AppState, signal: Signal, encoding: Encoding, gzip: bool, body: Bytes) {
    let item = Arc::new(Original {
        encoding,
        gzip,
        body,
    });
    for r in lock(&state.otel.lanes).iter() {
        if r.lane.config.original && r.lane.signal == signal {
            let dropped = lock(&r.lane.originals).push(item.clone());
            lock(&r.lane.stats).dropped += dropped;
            r.lane.wake.notify_one();
        }
    }
}

pub async fn views(state: &AppState) -> Vec<OtelTargetView> {
    let lanes: Vec<Arc<Lane>> = lock(&state.otel.lanes)
        .iter()
        .map(|r| r.lane.clone())
        .collect();
    let mut out: BTreeMap<String, OtelTargetView> = BTreeMap::new();
    for lane in lanes {
        let waiting = if lane.config.original {
            lock(&lane.originals).items.len() as u64
        } else {
            let (events, points) = state
                .store
                .otel_backlog(lane.cursor(state).await)
                .await
                .unwrap_or_default();
            match lane.signal {
                Signal::Logs => events,
                Signal::Metrics => points,
                Signal::Traces => 0,
            }
        };
        let stats = lock(&lane.stats).clone();
        out.entry(lane.target.clone())
            .or_insert_with(|| OtelTargetView {
                name: lane.target.clone(),
                original: lane.config.original,
                dira_signals: lane.config.dira_signals,
                signals: Vec::new(),
            })
            .signals
            .push(OtelLaneView {
                signal: lane.signal,
                host: lane.url.host_str().unwrap_or_default().to_string(),
                sent: stats.sent,
                dropped: stats.dropped,
                waiting,
                last_success_at: stats.last_success.map(fmt),
                error: stats.error,
            });
    }
    out.into_values().collect()
}

async fn save_cursor(state: &AppState, key: &str, cursor: OtelCursor) {
    let json = serde_json::to_string(&cursor).unwrap_or_default();
    if let Err(e) = state.store.meta_set(key, &json).await {
        tracing::warn!("forward cursor not saved: {e}");
    }
}

fn no_headers() -> Failed {
    Failed::new("its headers are not in the keychain")
}

/// What a lane knows of its headers.
#[derive(Default)]
struct Headers {
    values: Option<HeaderMap>,
    asked: Option<Instant>,
    /// The last attempt failed, and the key may be why.
    doubted: bool,
}

async fn run(state: AppState, lane: Arc<Lane>) {
    let mut wait = Duration::ZERO;
    let mut headers = Headers::default();
    let mut signals_due = Instant::now();
    loop {
        match lane.drain(&state, &mut headers, &mut signals_due).await {
            Ok(()) => {
                wait = Duration::ZERO;
                let own = lane.signal == Signal::Metrics && lane.config.dira_signals;
                tokio::select! {
                    _ = lane.wake.notified() => {}
                    _ = tokio::time::sleep_until(signals_due.into()), if own => {}
                }
            }
            Err(e) => {
                wait = BACKOFF.transient_wait(e.retry_after, wait);
                let first = lock(&lane.stats).error.replace(e.what.clone()).is_none();
                if first {
                    tracing::warn!(target_name = %lane.target, signal = lane.signal.as_str(),
                        "telemetry forward failed, retrying: {}", e.what);
                }
                headers.doubted = true;
                let pause = crate::jitter::jittered(wait, crate::jitter::DEFAULT_FRAC);
                tokio::select! {
                    _ = tokio::time::sleep(pause) => {}
                    _ = lane.retry.notified() => {}
                }
            }
        }
    }
}

impl Lane {
    fn cursor_key(&self) -> String {
        format!("{}{}", cursor_prefix(&self.target), self.signal.as_str())
    }

    async fn cursor(&self, state: &AppState) -> OtelCursor {
        let saved = state.store.meta_get(&self.cursor_key()).await;
        match saved
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
        {
            Some(c) => c,
            None => state.store.otel_head().await.unwrap_or_default(),
        }
    }

    /// Send all there is to send.
    async fn drain(
        &self,
        state: &AppState,
        headers: &mut Headers,
        signals_due: &mut Instant,
    ) -> Result<(), Failed> {
        let reloaded = self.stale_headers.swap(false, Ordering::Relaxed);
        let long_ago = headers.asked.is_none_or(|t| t.elapsed() >= ASK_AGAIN);
        if reloaded || (long_ago && (headers.doubted || headers.values.is_none())) {
            headers.asked = Some(Instant::now());
            headers.doubted = false;
            headers.values = None;
            headers.values = Some(self.load_headers(state).await?);
        }
        let headers = headers.values.as_ref().ok_or_else(no_headers)?;
        if self.config.original {
            self.drain_originals(headers).await?;
        } else {
            self.drain_rows(state, headers).await?;
        }
        if self.signal == Signal::Metrics
            && self.config.dira_signals
            && Instant::now() >= *signals_due
        {
            let body = signals::export(state, self.config.project_names).await;
            if let Some(body) = body {
                self.settle(
                    self.send(headers, "application/x-protobuf", false, body.into())
                        .await?,
                    1,
                );
            }
            *signals_due = Instant::now() + SIGNALS_EVERY;
        }
        Ok(())
    }

    async fn drain_originals(&self, headers: &HeaderMap) -> Result<(), Failed> {
        loop {
            let Some(item) = lock(&self.originals).items.front().cloned() else {
                return Ok(());
            };
            let kind = match item.encoding {
                Encoding::Protobuf => "application/x-protobuf",
                Encoding::Json => "application/json",
            };
            let sent = self
                .send(headers, kind, item.gzip, item.body.clone())
                .await?;
            lock(&self.originals).pop(&item);
            self.settle(sent, 1);
        }
    }

    async fn drain_rows(&self, state: &AppState, headers: &HeaderMap) -> Result<(), Failed> {
        let store_failed = |_| Failed::new("the local store could not be read");
        let mut page = PAGE;
        loop {
            let mut cursor = self.cursor(state).await;
            let (body, rows) = match self.signal {
                Signal::Logs => {
                    let (next, requests, tools) = state
                        .store
                        .otel_events_after(cursor, page)
                        .await
                        .map_err(store_failed)?;
                    cursor = next;
                    let rows = requests.len() + tools.len();
                    (encode::logs(&requests, &tools), rows)
                }
                Signal::Metrics => {
                    let points = state.store.otel_points_after(cursor.points, page).await;
                    let (seqs, points): (Vec<_>, Vec<_>) =
                        points.map_err(store_failed)?.into_iter().unzip();
                    cursor.points = seqs.last().copied().unwrap_or(cursor.points);
                    (encode::metrics(&points), points.len())
                }
                // Spans have no reduced form.
                Signal::Traces => return Ok(()),
            };
            if rows == 0 {
                return Ok(());
            }
            let sent = self
                .send(headers, "application/x-protobuf", false, body.into())
                .await?;
            if matches!(sent, Sent::TooLarge) && page > 1 {
                page = (page / 4).max(1);
                continue;
            }
            save_cursor(state, &self.cursor_key(), cursor).await;
            self.settle(sent, rows as u64);
        }
    }

    /// Count a send the collector has answered for good.
    fn settle(&self, sent: Sent, records: u64) {
        let mut stats = lock(&self.stats);
        match sent {
            Sent::Taken(rejected) => {
                stats.sent += 1;
                stats.dropped += rejected;
                stats.last_success = Some(OffsetDateTime::now_utc());
                stats.error = None;
            }
            Sent::Refused | Sent::TooLarge => {
                stats.dropped += records;
                stats.error = Some("the collector refused the data".into());
            }
        }
    }

    async fn load_headers(&self, state: &AppState) -> Result<HeaderMap, Failed> {
        let mut out = HeaderMap::new();
        if self.config.headers.is_empty() {
            return Ok(out);
        }
        // Never send without them: the collector would only refuse.
        let json =
            dira_core::identity::named_secret_get(&state.store, &secret_account(&self.target))
                .await
                .ok()
                .flatten()
                .ok_or_else(no_headers)?;
        let values: BTreeMap<String, String> =
            serde_json::from_str(&json).map_err(|_| no_headers())?;
        for name in &self.config.headers {
            let value = values.get(name).ok_or_else(no_headers)?;
            let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| no_headers())?;
            let mut value = HeaderValue::from_str(value).map_err(|_| no_headers())?;
            value.set_sensitive(true);
            out.insert(name, value);
        }
        Ok(out)
    }

    async fn send(
        &self,
        headers: &HeaderMap,
        kind: &'static str,
        gzip: bool,
        body: Bytes,
    ) -> Result<Sent, Failed> {
        let mut request = self
            .client
            .post(self.url.clone())
            .headers(headers.clone())
            .header(CONTENT_TYPE, kind);
        if gzip {
            request = request.header(CONTENT_ENCODING, "gzip");
        }
        // Never the error itself: it names the URL.
        let mut answer = request.body(body).send().await.map_err(|e| {
            Failed::new(match () {
                () if e.is_timeout() => "it did not answer in time",
                () if e.is_connect() => "it could not be reached",
                () => "the request failed",
            })
        })?;
        let status = answer.status().as_u16();
        match status {
            200..=299 => {}
            400 | 422 => return Ok(Sent::Refused),
            413 => return Ok(Sent::TooLarge),
            // Anything else can be put right without changing the data: a key,
            // a path, a busy server. Reduced rows wait for it.
            _ => {
                let retry_after = answer
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_retry_after_secs)
                    .map(Duration::from_secs);
                return Err(Failed {
                    what: format!("http {status}"),
                    retry_after,
                });
            }
        }
        let mut body = Vec::new();
        while let Ok(Some(chunk)) = answer.chunk().await {
            if body.len() + chunk.len() > MAX_ANSWER {
                break;
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Sent::Taken(rejected_records(&body)))
    }
}

/// `partial_success.rejected_*` of a protobuf answer. Zero for anything else.
fn rejected_records(answer: &[u8]) -> u64 {
    let field_one = |message| {
        pb::Fields::new(message)
            .map_while(Result::ok)
            .find(|(n, _)| *n == 1)
            .map(|(_, v)| v)
    };
    field_one(answer)
        .and_then(|v| v.bytes().ok())
        .and_then(field_one)
        .and_then(|v| v.varint().ok())
        .filter(|n| *n <= PAGE as u64 * 2)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn original(n: usize) -> Arc<Original> {
        Arc::new(Original {
            encoding: Encoding::Json,
            gzip: false,
            body: vec![0; n].into(),
        })
    }

    #[test]
    fn the_queue_of_originals_is_bounded_and_drops_its_oldest() {
        let mut q = Originals::default();
        let first = original(1);
        assert_eq!(q.push(first.clone()), 0);
        let dropped: u64 = (0..MAX_ORIGINALS).map(|_| q.push(original(1))).sum();
        assert_eq!((dropped, q.items.len()), (1, MAX_ORIGINALS));
        // The one being sent was dropped meanwhile: finishing it removes nothing else.
        q.pop(&first);
        assert_eq!(q.items.len(), MAX_ORIGINALS);
        q.push(original(MAX_ORIGINAL_BYTES));
        assert_eq!((q.items.len(), q.bytes), (1, MAX_ORIGINAL_BYTES));
    }

    #[test]
    fn a_partial_success_is_counted() {
        let mut w = pb::Writer::default();
        w.message(1, |p| {
            p.varint(1, 3);
            p.text(2, "no");
        });
        assert_eq!(rejected_records(&w.finish()), 3);
        for other in [&b""[..], b"{}", b"<html>"] {
            assert_eq!(rejected_records(other), 0);
        }
    }
}
