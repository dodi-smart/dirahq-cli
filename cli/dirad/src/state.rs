//! Shared daemon state and the live session registry.
//!
//! The hot path never touches this beyond a non-blocking channel send. All
//! enrichment (git resolution) and DB writes happen in the single writer task
//! that drains the channel, which also keeps the live registry up to date.

use crate::sync::SyncHandle;
use dira_contract::{Harness, SessionKind};
use dira_core::accounting;
use dira_core::model::{EventKind, RawEvent};
use dira_core::signing::DeviceKey;
use dira_core::sync::CachedBillingSummary;
use dira_core::{Config, Store};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use time::{Duration, OffsetDateTime};
use tokio::sync::{mpsc, Notify};

/// A message bound for the writer task.
#[derive(Debug)]
pub enum EventMsg {
    /// A harness hook needing enrichment (project/identity/id) before it's logged.
    Hook {
        norm: dira_sources::Normalized,
        harness: Harness,
        at: OffsetDateTime,
        /// Replayed from the spool: counted in `spool::IN_FLIGHT` until the
        /// writer has finished with it.
        spooled: bool,
    },
    /// A fully-formed event (manual commands resolve their own project off the hot path).
    Raw(Box<RawEvent>),
}

/// Cloneable daemon handle shared by the HTTP and UDS servers.
#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    pub tx: mpsc::Sender<EventMsg>,
    pub sessions: Arc<Mutex<SessionRegistry>>,
    pub config: Config,
    /// Shared `reqwest::Client` for every device→cloud task (heartbeat, sync,
    /// billing, the schema handshake). Built ONCE in `build_state` with a pooled
    /// keep-alive connection so repeat POSTs to the same cloud host reuse the
    /// TCP/TLS connection instead of paying a fresh handshake every tick. Carries
    /// no default timeout — each call site sets its own `RequestBuilder::timeout`
    /// sized to that request (heartbeat/billing/handshake short, sync longer).
    pub http: reqwest::Client,
    /// When this daemon process started, for `dira version` uptime reporting.
    pub started_at: std::time::Instant,
    /// Bearer token required on the loopback HTTP ingress.
    pub bearer: Arc<String>,
    /// Handle to the background cloud-sync task (trigger channel).
    pub sync: SyncHandle,
    /// Handle to the knowledge sync task (M2; consent-gated, own cursors).
    pub knowledge_sync: crate::knowledge_sync::KnowledgeSyncHandle,
    /// This device's signing key, used to sign attestation batches. Loaded
    /// **lazily** off the startup critical path: the key is only needed for
    /// sync/signing, never to answer a control request, and loading it can block
    /// on a keychain unlock prompt. The control socket binds and answers
    /// `Ping`/`Status` long before this resolves. Access via
    /// [`AppState::device_key`].
    ///
    /// A completed key rotation invalidates it, so the next tick signs with the
    /// new key ([`AppState::invalidate_device_key`]).
    pub device_key: Arc<KeySlot>,
    /// Which cloud every sender may talk to (DIRASH-0079).
    pub cloud: crate::cloud::Gate,
    /// Writer/ticker liveness, for the watchdog supervisor (Commit 1).
    pub progress: Arc<ProgressTracker>,
    /// `false` until the background hydrate finishes replaying the recent log into
    /// the registry (Commit 2). The control socket binds and answers before
    /// hydrate runs, so a `status` issued during warm-up reports `hydrating: true`
    /// and an initially-sparse view that fills in within a frame or two.
    pub hydrated: Arc<AtomicBool>,
    /// Last-seen working dir per canonical repo, so the commit-capture poller has
    /// a filesystem path to run `git` in (the idle ticker re-polls these to catch
    /// manual commits even when no agent events are flowing).
    pub repo_dirs: Arc<Mutex<HashMap<String, String>>>,
    /// Latest presence-ack hints stashed by the heartbeat task from the cloud's
    /// [`dira_contract::PresenceAck`]. Wiring only for the future adaptive
    /// heartbeat (Phase 6): the heartbeat task writes these on each 2xx; nothing
    /// reads them yet. Held as atomics so a reader needs no lock.
    pub presence_hints: Arc<PresenceHints>,
    /// The last successfully-fetched cloud billing summary, served on `status`.
    /// Written by the billing task (which also persists it to the store's meta
    /// table); `None` until the first fetch/hydrate — the renderers omit the
    /// billable footer then. Never hold this lock across an await.
    pub billing: Arc<Mutex<Option<CachedBillingSummary>>>,
    /// Poked by the sync task after a successful flush so the billing task
    /// refreshes shortly after new facts land on the cloud.
    pub billing_refresh: Arc<Notify>,
    /// Fired at the same sites that already fire the sync trigger (writer,
    /// control's manual resync, capture's commit-recorded path) so the heartbeat
    /// loop can wake instantly out of a (potentially long, deep-idle) sleep
    /// instead of waiting out its cadence (WP-A3). Uses `notify_waiters` — the
    /// heartbeat loop spends nearly all its time parked in the
    /// `select! { sleep, wake.notified() }`, so an edge fired while it's briefly
    /// off doing a beat is the acceptable, rare miss (the sleep still bounds the
    /// wait to at most one cadence, and jitter already keeps that bounded).
    pub presence_wake: Arc<Notify>,
    /// Fired (at most once, ever) by `control::handle_conn` after it has
    /// written the response to a `Request::Shutdown` — the in-band,
    /// platform-neutral SIGTERM equivalent `dirad::wait_for_shutdown_signal`
    /// also selects on, required on windows where no SIGTERM exists to send.
    /// Deliberately `notify_one`, not `notify_waiters`, at the call site: a
    /// `Notify` only stores a permit for `notify_one`, so a `Shutdown` request
    /// that lands before `run()` reaches its `select!` (e.g. mid-startup)
    /// still wakes it the instant it starts waiting, instead of the
    /// notification being silently dropped for lack of a parked waiter.
    pub shutdown: Arc<Notify>,
    /// Why the loopback hook ingress is not serving, or `None` when it is
    /// healthy. Set when its port cannot be bound — a conflict is survivable
    /// (the control socket is bound first and stays live), so the daemon runs
    /// **degraded** rather than exiting, and a background task retries until
    /// the port frees and clears this. Surfaced over `DaemonInfo` so
    /// `dira daemon status` can say so instead of the daemon silently
    /// capturing nothing. Never hold this lock across an await. See D-0009.
    pub http_ingress_error: Arc<Mutex<Option<String>>>,
    /// Why the control channel is not in its intended state (windows: the pipe's
    /// security descriptor fell back a rung, and/or dirad is running elevated),
    /// or `None`. Reported on `DaemonInfo` for the same reason as
    /// `http_ingress_error` — D-0009: a daemon that cannot do its job must never
    /// look plainly healthy.
    pub control_channel_warning: Arc<Mutex<Option<String>>>,
    /// The single in-flight `dira doctor --probe` capture probe, or `None`.
    ///
    /// A `std::sync::Mutex` like `sessions`/`repo_dirs`: every hold is a field
    /// read or a swap with no `await` inside, and it is taken via
    /// `control::lock_recover` so a poisoned lock degrades to "stale but
    /// serving" rather than killing the control surface.
    pub probe: Arc<Mutex<Option<crate::probe::ProbeSlot>>>,
    /// Harness telemetry: receiver limits, its queue and the forward targets.
    pub otel: Arc<crate::otel::Hub>,
}

/// The cached signing key, and whether it is being loaded.
///
/// The lock is only ever held for a field read or a swap. The keychain is asked
/// with it free, because the answer can take until a person clicks (issue #270).
#[derive(Default)]
pub struct KeySlot {
    slot: Mutex<Slot>,
    /// Fired when a load ends, either way.
    loaded: Notify,
}

#[derive(Default)]
struct Slot {
    key: Option<DeviceKey>,
    /// The load in flight. A load that finds another number here was
    /// invalidated and drops its result.
    loading: Option<u64>,
    loads: u64,
    /// After a failed load: when to ask again. Each attempt can raise a dialog.
    retry_at: Option<std::time::Instant>,
}

/// How long a caller waits for a load. Normally one takes milliseconds.
const KEY_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
/// How long a refused or failed load is left alone.
const KEY_RETRY: std::time::Duration = std::time::Duration::from_secs(300);
/// A keychain call shorter than this is not worth telling anyone about.
const KEY_NOTICE: Duration = Duration::seconds(3);

impl KeySlot {
    fn lock(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    pub fn set(&self, key: DeviceKey) {
        self.lock().key = Some(key);
    }

    #[cfg(test)]
    pub fn cached(&self) -> Option<DeviceKey> {
        self.lock().key.clone()
    }
}

/// Since when dirad has been waiting for the device key, once that is long
/// enough to mean that a person has to answer a dialog. RFC 3339.
pub fn device_key_waiting_since(now: OffsetDateTime) -> Option<String> {
    dira_core::identity::keychain_waiting_since()
        .filter(|since| now - *since >= KEY_NOTICE)
        .map(crate::heartbeat::fmt_rfc3339)
}

impl AppState {
    /// The device signing key, loaded on first use and cached. `None` when it is
    /// not there within a second: the keychain is waiting for the person, or
    /// refused. The caller skips its tick; the load goes on by itself and wakes
    /// the senders when it succeeds.
    pub async fn device_key(&self) -> Option<DeviceKey> {
        let deadline = tokio::time::Instant::now() + KEY_WAIT;
        let loaded = self.device_key.loaded.notified();
        tokio::pin!(loaded);
        // Registered before the slot is read, so a load that ends in between is
        // not missed.
        loaded.as_mut().enable();
        let start = {
            let mut slot = self.device_key.lock();
            if let Some(key) = &slot.key {
                return Some(key.clone());
            }
            if slot.loading.is_some() {
                None
            } else if slot.retry_at.is_some_and(|t| std::time::Instant::now() < t) {
                return None;
            } else {
                slot.loads += 1;
                slot.loading = Some(slot.loads);
                Some(slot.loads)
            }
        };
        if let Some(load) = start {
            tokio::spawn(self.clone().load_device_key(load));
        }
        let _ = tokio::time::timeout_at(deadline, loaded).await;
        self.device_key.lock().key.clone()
    }

    async fn load_device_key(self, load: u64) {
        let began = std::time::Instant::now();
        let result = dira_core::identity::load_or_create_unlinked(&self.store).await;
        let found = result.is_ok();
        {
            let mut slot = self.device_key.lock();
            if slot.loading != Some(load) {
                return; // invalidated meanwhile
            }
            slot.loading = None;
            match result {
                Ok(key) => slot.key = Some(key),
                Err(e) => {
                    slot.retry_at = Some(std::time::Instant::now() + KEY_RETRY);
                    tracing::warn!("device key: {e}. Asking again in {KEY_RETRY:?}");
                }
            }
        }
        self.device_key.loaded.notify_waiters();
        if found && began.elapsed() >= KEY_WAIT {
            // Every sender skipped its tick meanwhile.
            tracing::info!("device key: available after {:?}", began.elapsed());
            let _ = self.sync.trigger.try_send(());
            let _ = self.knowledge_sync.trigger.try_send(());
            self.presence_wake.notify_waiters();
        }
    }

    /// Discard the cached device key so the next [`AppState::device_key`] call
    /// reloads it. Call this after promoting a pending rotation key
    /// (`dira_core::identity::promote_pending_key`).
    pub fn invalidate_device_key(&self) {
        let mut slot = self.device_key.lock();
        slot.key = None;
        slot.loading = None;
        slot.retry_at = None;
    }
}

/// Liveness timestamps the watchdog reads to tell a stalled task from a quiet one.
///
/// Each is the unix-epoch second of the last forward progress for that task,
/// stored as an atomic so the supervisor reads it without a lock. `0` means
/// "never progressed yet" (just-started). The writer marks progress on every
/// drained message; the idle ticker marks on every tick.
///
/// `started_at` (set at construction) is the watchdog's fallback baseline for
/// the never-progressed case: a task that has made NO progress since daemon
/// start is measured from `started_at`, so a hang inside a task's very first
/// unit of work is just as detectable as one after years of uptime.
#[derive(Debug)]
pub struct ProgressTracker {
    started_at: AtomicI64,
    writer_at: AtomicI64,
    ticker_at: AtomicI64,
    /// Messages whose processing panicked and were caught + dropped by the
    /// writer's per-message `catch_unwind` (WP-B7). Surfaced on `dira status`:
    /// a nonzero count means the writer is silently shedding bad events even
    /// though accrual for everything else kept running — worth investigating,
    /// not itself an outage.
    writer_panics: AtomicU64,
    /// How many times the watchdog has observed the writer stalled (queue
    /// backed up with no progress past the stall threshold). Distinct from
    /// `writer_panics`: a stall means the writer isn't making progress at
    /// all, not that it caught and recovered from a bad message.
    writer_stalls: AtomicU64,
    /// Sync flush attempts/successes/failures since daemon start (WP-B9),
    /// mirroring the writer-health counters above. An "attempt" is every wake
    /// that reaches `sync::flush` (whether or not it finds anything to send);
    /// `successes + failures <= attempts` (a `Skipped` outcome — not
    /// configured/linked yet — counts as neither).
    flush_attempts: AtomicU64,
    flush_successes: AtomicU64,
    flush_failures: AtomicU64,
    /// Token turns stored with `project = NULL` since daemon start (issue #93).
    /// Under D-0026, repo-less compute is neither counted nor shown, so a
    /// nonzero value is usage that has gone invisible — an operator signal, not
    /// itself an outage (mirrors `writer_panics`).
    unattributed_token_rows: AtomicU64,
}

impl Default for ProgressTracker {
    fn default() -> Self {
        Self {
            started_at: AtomicI64::new(Self::now()),
            writer_at: AtomicI64::new(0),
            ticker_at: AtomicI64::new(0),
            writer_panics: AtomicU64::new(0),
            writer_stalls: AtomicU64::new(0),
            flush_attempts: AtomicU64::new(0),
            flush_successes: AtomicU64::new(0),
            flush_failures: AtomicU64::new(0),
            unattributed_token_rows: AtomicU64::new(0),
        }
    }
}

impl ProgressTracker {
    fn now() -> i64 {
        OffsetDateTime::now_utc().unix_timestamp()
    }
    /// Record that the writer just drained a message.
    pub fn mark_writer(&self) {
        self.writer_at.store(Self::now(), Ordering::Relaxed);
    }
    /// Record that the idle ticker just ran a tick.
    pub fn mark_ticker(&self) {
        self.ticker_at.store(Self::now(), Ordering::Relaxed);
    }
    /// Record that one message's processing panicked and was dropped.
    pub fn mark_writer_panic(&self) {
        self.writer_panics.fetch_add(1, Ordering::Relaxed);
    }
    /// Record that the watchdog observed the writer stalled.
    pub fn mark_writer_stall(&self) {
        self.writer_stalls.fetch_add(1, Ordering::Relaxed);
    }
    /// Seconds since the writer last made progress, or `None` if it never has.
    pub fn writer_idle_secs(&self) -> Option<i64> {
        Self::elapsed(self.writer_at.load(Ordering::Relaxed))
    }
    /// Seconds since the idle ticker last ran, or `None` if it never has.
    pub fn ticker_idle_secs(&self) -> Option<i64> {
        Self::elapsed(self.ticker_at.load(Ordering::Relaxed))
    }
    /// Watchdog baseline: seconds since the writer last made progress, falling
    /// back to seconds since daemon start when it never has — a hang on the
    /// very first message must be as detectable as any later one.
    pub fn writer_idle_or_start_secs(&self) -> i64 {
        self.writer_idle_secs()
            .unwrap_or_else(|| self.since_start_secs())
    }
    /// Watchdog baseline for the idle ticker; see [`Self::writer_idle_or_start_secs`].
    pub fn ticker_idle_or_start_secs(&self) -> i64 {
        self.ticker_idle_secs()
            .unwrap_or_else(|| self.since_start_secs())
    }
    fn since_start_secs(&self) -> i64 {
        (Self::now() - self.started_at.load(Ordering::Relaxed)).max(0)
    }
    /// Test-only: pretend the daemon started `secs` seconds earlier, so stall
    /// thresholds can be crossed without real sleeps.
    #[cfg(test)]
    pub fn backdate_start_for_test(&self, secs: i64) {
        self.started_at.store(Self::now() - secs, Ordering::Relaxed);
    }
    /// Total messages dropped to a caught per-message panic since daemon start.
    pub fn writer_panics(&self) -> u64 {
        self.writer_panics.load(Ordering::Relaxed)
    }
    /// Total times the watchdog has observed the writer stalled since daemon start.
    pub fn writer_stalls(&self) -> u64 {
        self.writer_stalls.load(Ordering::Relaxed)
    }
    /// Record that `n` token turns were stored with no project this capture pass.
    pub fn mark_unattributed_token_rows(&self, n: u64) {
        self.unattributed_token_rows.fetch_add(n, Ordering::Relaxed);
    }
    /// Total token turns stored with no project since daemon start.
    pub fn unattributed_token_rows(&self) -> u64 {
        self.unattributed_token_rows.load(Ordering::Relaxed)
    }
    /// Record that the sync task attempted a flush (WP-B9).
    pub fn mark_flush_attempt(&self) {
        self.flush_attempts.fetch_add(1, Ordering::Relaxed);
    }
    /// Record that a flush attempt fully succeeded (accepted or a no-op tick).
    pub fn mark_flush_success(&self) {
        self.flush_successes.fetch_add(1, Ordering::Relaxed);
    }
    /// Record that a flush attempt failed (any `SyncError` variant).
    pub fn mark_flush_failure(&self) {
        self.flush_failures.fetch_add(1, Ordering::Relaxed);
    }
    /// Total flush attempts since daemon start.
    pub fn flush_attempts(&self) -> u64 {
        self.flush_attempts.load(Ordering::Relaxed)
    }
    /// Total flush attempts that fully succeeded since daemon start.
    pub fn flush_successes(&self) -> u64 {
        self.flush_successes.load(Ordering::Relaxed)
    }
    /// Total flush attempts that failed since daemon start.
    pub fn flush_failures(&self) -> u64 {
        self.flush_failures.load(Ordering::Relaxed)
    }
    fn elapsed(at: i64) -> Option<i64> {
        if at == 0 {
            None
        } else {
            Some((Self::now() - at).max(0))
        }
    }
}

/// Cloud-advertised presence pacing hints, updated on every successful heartbeat.
///
/// `0` is the sentinel for "unset / no hint" on both fields, so a future adaptive
/// heartbeat reads `Relaxed` and falls back to its configured cadence when zero.
/// This is deliberately lock-free and best-effort — a torn read across the two
/// fields is harmless because each is independently advisory.
#[derive(Debug, Default)]
pub struct PresenceHints {
    /// The TTL the cloud last said it will honor for this device, in seconds.
    pub ttl_secs: AtomicU64,
    /// The cloud's last "wait this many seconds before the next beat" hint, or 0.
    pub next_beat_hint_secs: AtomicU64,
}

/// A session currently or recently live, derived as events are observed.
///
/// Phase 6b adds two rolling counters maintained *incrementally* by [`observe`]
/// as each event is folded in, so the heartbeat reads them straight off the
/// registry instead of re-scanning SQLite every tick:
///
/// - `engaged_seconds` — de-duplicated, idle-trimmed human time attributed to this
///   session by the opening-signal policy: each counted gap on the *merged*
///   all-session signal timeline is credited to the session that opened it. So the
///   per-session values sum to the deduped grand total
///   ([`dira_core::accounting::total_human_seconds`]) and match
///   [`dira_core::accounting::per_key_seconds`] keyed by session — a session with a
///   single prompt is still credited for the gap it opens rather than reading 0.
///   Attribution uses registry-level state, so it lives in [`SessionRegistry`].
/// - `active_seconds` — idle-trimmed active wall time over *all* of the session's
///   event timestamps, the per-session analogue of
///   [`dira_core::accounting::active_seconds`].
///
/// Both are computed by the same gap rule the batch scan uses: add `gap = at -
/// <previous timestamp>` to the running counter iff `0 < gap <= idle` — `active`
/// against the session's own previous event, `engaged` against the previous human
/// signal on the merged timeline. Accumulating consecutive in-window gaps telescopes
/// to the same sum a one-shot sort-and-sum produces (events arrive in non-decreasing
/// `at` order on the writer path). The cold-start hydrate replays the recent log
/// through `observe`, so a daemon bounce reconstructs the same totals.
#[derive(Debug, Clone)]
pub struct LiveSession {
    pub session_id: String,
    pub harness: Harness,
    pub kind: SessionKind,
    pub project: Option<String>,
    pub identity_email: Option<String>,
    pub label: Option<String>,
    /// Activity classification + free-text note for manual sessions (surfaced live
    /// in `dira status`/`watch` and on the synced rollup).
    pub activity: Option<String>,
    pub note: Option<String>,
    /// Spec slug the session works under — first non-null across its events
    /// (`dira start --spec`, or a capture-time resolution).
    pub spec: Option<String>,
    pub started_at: OffsetDateTime,
    pub last_event_at: OffsetDateTime,
    pub last_signal_at: Option<OffsetDateTime>,
    pub ended: bool,
    /// Rolling de-duplicated human-engaged seconds attributed to this session by the
    /// opening-signal policy (the gaps this session *opened* on the merged, all-session
    /// timeline). Maintained at the registry level so these per-session values sum to
    /// the deduped grand total — see [`SessionRegistry::observe`].
    pub engaged_seconds: u64,
    /// Rolling idle-trimmed active wall seconds over all this session's events (6b).
    pub active_seconds: u64,
    /// The `at` of the last human-signal event folded in, for the engaged gap math.
    pub last_human_signal_at: Option<OffsetDateTime>,
    /// The `at` of the last event of *any* kind folded in, for the active gap math.
    /// Distinct from `last_event_at` only in intent; kept separate so the gap math
    /// reads from a field the partial-rollup / observe logic never repurposes.
    pub last_active_at: Option<OffsetDateTime>,
    /// Did the event at `last_active_at` open an agent span (a `PreTool`)? The
    /// registry sums gaps incrementally, so it has to remember what opened the
    /// currently-open one to know whether the next gap is a tool call in flight
    /// (credited in full) or an ordinary quiet stretch (clamped).
    pub last_opens_span: bool,
    /// What the last partial rollup we emitted for this session reported:
    /// `active_seconds` and the lineage wire fields, or `None` if none yet.
    /// Used to decide "new activity since the last partial" (6c) and "the
    /// rollup's lineage would differ" (issue #179) without re-scanning.
    pub last_partial: Option<(u64, dira_core::orchestration::LineageWire)>,
    /// Human prompts (`UserPrompt` events) observed so far.
    pub prompts: u64,
    /// The branch the session's work landed on, resolved by the same rule as
    /// the ended rollup (`dira_core::sync::SessionBranch`): latest non-trunk
    /// branch of the session's own repo, not the throwaway start branch.
    /// Refreshed from `branch_tracker` on every observed event.
    pub branch: Option<String>,
    /// Incremental state behind `branch`.
    pub branch_tracker: dira_core::sync::SessionBranch,
    /// Orchestration facts folded from this session's events (role, parent,
    /// repos touched, workspace) — the same accumulator the synced rollup uses.
    pub lineage: dira_core::orchestration::SessionLineage,
    /// `lineage.wire(project)`, cached by `observe` and recomputed only when
    /// the lineage or the project changes, so the partial-candidate scan
    /// compares it under the registry lock without building one per session.
    pub wire: dira_core::orchestration::LineageWire,
    /// Has this session ever shown a *real* signal — a human signal or agent
    /// activity — as opposed to nothing but lifecycle noise (issue #74)?
    ///
    /// Sticky for the entry's lifetime: once a session has done something it stays
    /// real, so Claude Code's mid-conversation compaction `SessionEnd` can never
    /// make a working session look degenerate. False means the session is made of
    /// `SessionStart`/`SessionEnd`/`CwdChanged` and nothing else — no observable
    /// work by any measure the daemon has.
    ///
    /// Deliberately the UNION of `is_human_signal` and `is_agent_activity`, so an
    /// agent-only session (tool calls, no prompt — e.g. a headless run) counts as
    /// real on its very first tool call.
    pub had_signal: bool,
}

impl LiveSession {
    /// The partial rollup this live session ships as.
    pub fn into_partial(self) -> dira_core::sync::PartialSession {
        dira_core::sync::PartialSession {
            session_id: self.session_id,
            harness: self.harness,
            kind: self.kind,
            repo_canonical: self.project,
            identity_email: self.identity_email,
            started_at: self.started_at,
            active_seconds: self.active_seconds,
            // The live registry now tracks both prompts and the last-resolved
            // branch per session (issue #40), so a partial carries them straight
            // through. `Some(0)` for a session with no prompts yet is deliberate —
            // consistent with the ended path's `Some(a.prompts)` in `build_sessions`.
            prompts: Some(self.prompts),
            branch: self.branch,
            note: self.note,
            label: self.label,
            spec: self.spec,
            lineage: self.lineage,
        }
    }

    /// A session is idle if no human signal has arrived within the idle window.
    pub fn is_idle(&self, now: OffsetDateTime, idle: time::Duration) -> bool {
        match self.last_signal_at {
            Some(t) => now - t > idle,
            None => true,
        }
    }

    /// A session is *stale* once no event of any kind has arrived for `after`.
    ///
    /// Distinct from [`Self::is_idle`], which is about human attention within a live
    /// session. Staleness is about the harness process being gone: not every session
    /// gets a `SessionEnd` (a crashed or force-quit harness never sends one), and
    /// `ended` is not a latch, so without this bound such a session is reported as
    /// live forever — observed in production as sessions idle for 10–31 hours still
    /// listed under "Right now" (issue #74).
    ///
    /// This only gates *reporting*: the entry stays in the registry, so if events
    /// resume, [`SessionRegistry::observe`] finds it again with `started_at` and every
    /// counter intact.
    pub fn is_stale(&self, now: OffsetDateTime, after: time::Duration) -> bool {
        now - self.last_event_at > after
    }

    /// Short, user-facing handle (the ULID tail for manual sessions).
    pub fn handle(&self) -> String {
        let s = &self.session_id;
        if s.len() > 6 {
            s[s.len() - 6..].to_string()
        } else {
            s.clone()
        }
    }
}

/// The set of concurrently-tracked sessions.
#[derive(Debug, Default)]
pub struct SessionRegistry {
    sessions: HashMap<String, LiveSession>,
    /// `at` of the most recent human signal across *all* sessions, and the session
    /// that fired it. Together they drive the de-duplicated, opening-signal
    /// attribution of `engaged_seconds` (below): each counted gap is credited to the
    /// session that *opened* it, so the per-session counters sum to the deduped grand
    /// total instead of each counting its own signals in isolation.
    last_human_signal_at: Option<OffsetDateTime>,
    last_human_signal_session: Option<String>,
    /// Ceilings for agent wall-clock. Held on the registry rather than passed per
    /// event because it is configuration, not a property of an event — and
    /// because `observe` is called from a dozen places that would otherwise all
    /// have to thread it through. `Default` matches `Config`'s defaults, so a
    /// registry built without one still behaves exactly like a shipped daemon.
    agent: accounting::AgentPolicy,
}

impl SessionRegistry {
    /// A registry using `agent` for wall-clock ceilings. `build_state` passes
    /// `Config::agent_policy()`; `Default` is for tests.
    pub fn with_agent_policy(agent: accounting::AgentPolicy) -> Self {
        Self {
            agent,
            ..Self::default()
        }
    }

    /// Fold an appended event into the live registry, maintaining the rolling
    /// `engaged_seconds` / `active_seconds` counters with `idle` as the gap
    /// threshold (Phase 6b). Pass the same `idle` the accounting core uses
    /// (`Config::idle()`); see [`LiveSession`] for why the incremental sum equals
    /// the one-shot accounting scan.
    pub fn observe(&mut self, ev: &RawEvent, idle: Duration) {
        // A `dira doctor --probe` row is a transport test, not a session, and
        // the registry is not backed by SQL — `partial_rollups` ships straight
        // from here and `build_session_views` renders from here, so the store's
        // prefix filters cannot reach either. Refusing it at the single entry
        // point covers both the writer's live fold and hydrate's replay.
        //
        // The writer already returns early for probe rows; this is the guard
        // that makes the property hold rather than depend on that.
        if dira_core::model::is_probe_session(&ev.session_id) {
            return;
        }
        let kind = match ev.kind {
            EventKind::ManualStart | EventKind::ManualStop | EventKind::ManualTick => {
                SessionKind::Manual
            }
            _ => SessionKind::Agent,
        };
        let entry = self
            .sessions
            .entry(ev.session_id.clone())
            .or_insert_with(|| LiveSession {
                session_id: ev.session_id.clone(),
                harness: ev.harness,
                kind,
                // Set below like any later event's, so the wire cache sees it.
                project: None,
                identity_email: ev.identity_email.clone(),
                label: ev.label.clone(),
                activity: ev.activity.clone(),
                note: ev.note.clone(),
                spec: ev.spec.clone(),
                started_at: ev.at,
                last_event_at: ev.at,
                last_signal_at: None,
                ended: false,
                engaged_seconds: 0,
                active_seconds: 0,
                last_human_signal_at: None,
                last_active_at: None,
                last_opens_span: false,
                last_partial: None,
                prompts: 0,
                branch: None,
                branch_tracker: Default::default(),
                lineage: Default::default(),
                wire: Default::default(),
                had_signal: false,
            });
        let had_project = entry.project.is_some();
        let lineage_changed = entry.lineage.observe(ev);
        // A hook replayed from the spool (DIRASH-0049) can be older than what
        // this session already folded. It still counts (a prompt, a project,
        // lineage) but it must not move time backwards: crediting it as a
        // gap from a later event, then crediting the next live event again
        // from it, double-counts agent time; and it must never reopen a session
        // a later event ended. The synced rollups are rebuilt from the store in
        // `at` order, so they see it in place.
        let late = entry.last_active_at.is_some_and(|t| ev.at < t);

        // Sticky, and set before anything else can early-return: the first real
        // signal promotes the session out of "lifecycle noise" for good (issue #74).
        if ev.kind.is_human_signal() || ev.kind.is_agent_activity() {
            entry.had_signal = true;
        }

        // Agent wall-clock gap (all events): credit the gap from the previous
        // event under exactly the rule `accounting::agent_active_seconds` applies
        // in one shot, so the incremental sum here and the batch scan agree.
        // A gap opened by a `PreTool` is a tool call in flight and is credited in
        // full; any other gap is clamped. Neither is discarded — dropping
        // over-idle gaps is what used to zero a whole two-hour build.
        if !late {
            if let Some(prev) = entry.last_active_at {
                entry.active_seconds +=
                    accounting::agent_gap_seconds(ev.at - prev, entry.last_opens_span, self.agent)
                        as u64;
            }
            entry.last_active_at = Some(ev.at);
            entry.last_opens_span = ev.kind.opens_agent_span();
            entry.last_event_at = ev.at;
        }
        if entry.project.is_none() && ev.project.is_some() {
            entry.project = ev.project.clone();
        }
        // The lineage owns the rule (no single repo for an orchestrator), the
        // same one the synced rollup applies; it clears a project seen before
        // the role was learned (a later `start_session`).
        entry.project = entry.lineage.repo_canonical(entry.project.take());
        // The project is sticky once set and only ever cleared by an
        // orchestrator verdict, so its presence is all that can change.
        if lineage_changed || entry.project.is_some() != had_project {
            entry.wire = entry.lineage.wire(entry.project.clone());
        }
        if entry.label.is_none() && ev.label.is_some() {
            entry.label = ev.label.clone();
        }
        if entry.activity.is_none() && ev.activity.is_some() {
            entry.activity = ev.activity.clone();
        }
        if entry.note.is_none() && ev.note.is_some() {
            entry.note = ev.note.clone();
        }
        if entry.spec.is_none() && ev.spec.is_some() {
            entry.spec = ev.spec.clone();
        }
        entry.branch_tracker.observe(ev);
        entry.branch = entry.branch_tracker.resolve();
        if matches!(ev.kind, EventKind::UserPrompt) {
            entry.prompts += 1;
        }
        if ev.kind.is_human_signal() && !late {
            entry.last_human_signal_at = Some(ev.at);
            entry.last_signal_at = Some(ev.at);
        }
        // `ended` follows the latest lifecycle signal, not a one-way latch: a
        // terminal event ends the session, but any later event (a SessionStart on
        // resume, or a tool/prompt) reactivates it. Claude Code emits SessionEnd
        // on compaction mid-conversation, so a long session would otherwise vanish
        // from `active` even while it keeps working.
        if !late {
            entry.ended = matches!(ev.kind, EventKind::SessionEnd | EventKind::ManualStop);
        }

        // Engaged gap — de-duplicated across ALL sessions and attributed to the
        // session that *opens* the gap (the v1 opening-signal policy, identical to
        // `accounting::per_key_seconds` keyed by session). Maintained at the registry
        // level (not per session) so the per-session `engaged_seconds` counters sum to
        // the deduped grand total: a session with a single prompt still gets credited
        // for the gap it opens, instead of reading 0 because it has no *second* signal
        // of its own. Done in a fresh borrow so we can credit a different session than
        // the one this event belongs to.
        if ev.kind.is_human_signal() && self.last_human_signal_at.is_none_or(|t| ev.at >= t) {
            let prev = self.last_human_signal_at;
            let opener = self.last_human_signal_session.clone();
            if let (Some(prev_at), Some(opener)) = (prev, opener) {
                let gap = ev.at - prev_at;
                if gap > Duration::ZERO && gap <= idle {
                    if let Some(op) = self.sessions.get_mut(&opener) {
                        op.engaged_seconds += gap.whole_seconds() as u64;
                    }
                }
            }
            self.last_human_signal_at = Some(ev.at);
            self.last_human_signal_session = Some(ev.session_id.clone());
        }
    }

    /// Drop all live sessions. Called on `nuke` so the registry doesn't keep
    /// showing "active" sessions whose backing events were just wiped.
    pub fn clear(&mut self) {
        self.sessions.clear();
        self.last_human_signal_at = None;
        self.last_human_signal_session = None;
    }

    /// The newest event timestamp observed across ALL known sessions (active or
    /// ended), or `None` if the registry has never observed a single event.
    /// Used by the heartbeat's deep-idle predicate (WP-A3) as "the newest
    /// activity" — a session that just ended still counts, so the daemon doesn't
    /// snap to deep idle the instant the last session's final event lands.
    pub fn last_activity_at(&self) -> Option<OffsetDateTime> {
        self.sessions.values().map(|s| s.last_event_at).max()
    }

    /// The sessions that are genuinely live right now: not ended, not lifecycle
    /// noise, and not stale.
    ///
    /// `!ended` alone is not enough (issue #74). Two things masquerade as live:
    ///
    /// - **Lifecycle noise** — a bare `SessionStart` with nothing after it. The
    ///   desktop app spawns short-lived Claude Code processes that each get a fresh
    ///   session id; on one observed day 113 of 126 sessions carried no signal at
    ///   all. `had_signal` drops them. Agent-only sessions are unaffected: a tool
    ///   call is a signal.
    /// - **Stale sessions** — a session that did real work and never received a
    ///   `SessionEnd` (crashed or force-quit harness). `ended` is not a latch, so
    ///   these are otherwise reported as live indefinitely; four such sessions were
    ///   found idle for 10–31 hours while still being broadcast to the cloud's
    ///   "Right now" panel. [`LiveSession::is_stale`] bounds them.
    ///
    /// Neither filter removes anything: the entries stay in the registry, so a
    /// session that resumes is reported again with its full history.
    pub fn active(&self, now: OffsetDateTime, stale_after: time::Duration) -> Vec<LiveSession> {
        self.snapshot(|s| !s.ended && s.had_signal && !s.is_stale(now, stale_after))
    }

    /// Sessions matching `keep`, oldest-started first — the shape every
    /// live-session view returns. Private so the predicate stays the only thing
    /// that differs between them.
    fn snapshot(&self, keep: impl Fn(&LiveSession) -> bool) -> Vec<LiveSession> {
        let mut v: Vec<LiveSession> = self
            .sessions
            .values()
            .filter(|s| keep(s))
            .cloned()
            .collect();
        v.sort_by_key(|s| s.started_at);
        v
    }

    /// The descendants of `listed` that are no longer listed but did something
    /// since `since`, oldest-started first — a listed run's ended children
    /// (#182). `runs::group` only sees the sessions it is handed, so without
    /// these a run whose children had ended showed only its direct repos.
    /// Lifecycle-only sessions stay out, as they do from [`Self::active`] (#74).
    ///
    /// Walks the registry by reference and clones only what it returns: this
    /// runs under the registry lock on every `status` poll.
    pub fn run_children(&self, listed: &[LiveSession], since: OffsetDateTime) -> Vec<LiveSession> {
        let mut ids: std::collections::HashSet<&str> =
            listed.iter().map(|s| s.session_id.as_str()).collect();
        let mut pool: Vec<&LiveSession> = self
            .sessions
            .values()
            .filter(|s| {
                s.had_signal && s.last_event_at >= since && !ids.contains(s.session_id.as_str())
            })
            .collect();
        let mut out: Vec<&LiveSession> = Vec::new();
        // The same depth cut `runs::group` makes against a corrupt parent cycle.
        for _ in 0..dira_core::runs::MAX_DEPTH {
            let (joined, rest): (Vec<_>, Vec<_>) = pool.into_iter().partition(|s| {
                s.lineage
                    .parent_session
                    .as_deref()
                    .is_some_and(|p| ids.contains(p))
            });
            pool = rest;
            if joined.is_empty() {
                break;
            }
            ids.extend(joined.iter().map(|s| s.session_id.as_str()));
            out.extend(joined);
        }
        out.sort_by_key(|s| s.started_at);
        out.into_iter().cloned().collect()
    }

    /// All sessions, active first then recent, newest-started first.
    pub fn all(&self) -> Vec<LiveSession> {
        let mut v: Vec<LiveSession> = self.sessions.values().cloned().collect();
        v.sort_by_key(|s| std::cmp::Reverse(s.started_at));
        v
    }

    /// Active manual sessions (for the idle ticker and `stop --auto`).
    ///
    /// Deliberately NOT routed through [`Self::active`]: a manual session is an
    /// explicit `dira start` and must keep accruing while the user is away from the
    /// keyboard, so neither the signal nor the staleness filter may touch it. (In
    /// practice `ManualTick` keeps it fresh every 30s and `ManualStart` is itself a
    /// human signal, so both filters would pass anyway — but the ticker is what
    /// *produces* those ticks, and gating it on them would be a self-starving loop.)
    pub fn active_manual(&self) -> Vec<LiveSession> {
        self.snapshot(|s| !s.ended && s.kind == SessionKind::Manual)
    }

    /// Whether this session is *known* to the registry and has never shown a real
    /// signal — i.e. its whole life so far is lifecycle noise (issue #74).
    ///
    /// `false` for an unknown session on purpose: the registry hydrates from only
    /// the last day of the log, so "not in the registry" means "no opinion", never
    /// "degenerate". A caller acting on this must treat absence as a reason to leave
    /// the session alone.
    pub fn is_degenerate(&self, session_id: &str) -> bool {
        self.sessions.get(session_id).is_some_and(|s| !s.had_signal)
    }

    /// The spec slug a live session works under, if known.
    pub fn spec_of(&self, session_id: &str) -> Option<String> {
        self.sessions.get(session_id).and_then(|s| s.spec.clone())
    }

    /// The trigger (and verified task slug) a live session is known to have been
    /// started by (DIRASH-0046).
    pub fn trigger_of(
        &self,
        session_id: &str,
    ) -> (Option<dira_contract::SessionTrigger>, Option<String>) {
        self.sessions.get(session_id).map_or((None, None), |s| {
            (s.lineage.trigger, s.lineage.trigger_name.clone())
        })
    }

    /// Fold a trigger found by the transcript pass (after the hook's event was
    /// already observed). Refreshes the cached wire so the next partial-rollup
    /// scan sees the change. An unknown session is ignored.
    pub fn observe_trigger(
        &mut self,
        session_id: &str,
        trigger: Option<dira_contract::SessionTrigger>,
        name: Option<&str>,
    ) {
        if let Some(s) = self.sessions.get_mut(session_id) {
            if s.lineage.observe_trigger(trigger, name) {
                s.wire = s.lineage.wire(s.project.clone());
            }
        }
    }

    /// Whether the registry has seen this session end (`SessionEnd` /
    /// `ManualStop`). Absence is "no opinion", not "ended".
    pub fn is_ended(&self, session_id: &str) -> bool {
        self.sessions.get(session_id).is_some_and(|s| s.ended)
    }

    /// Bind a session to a spec unless it already has one (an explicit
    /// `--spec` is never overridden by a capture-time resolution).
    pub fn set_spec_if_none(&mut self, session_id: &str, spec: &str) {
        if let Some(s) = self.sessions.get_mut(session_id) {
            if s.spec.is_none() {
                s.spec = Some(spec.to_string());
            }
        }
    }

    /// Forget a session entirely — used when the writer prunes a degenerate
    /// session's events from the log (issue #74), so the registry doesn't keep
    /// reporting a session whose backing rows no longer exist.
    pub fn forget(&mut self, session_id: &str) {
        self.sessions.remove(session_id);
        if self.last_human_signal_session.as_deref() == Some(session_id) {
            // The pruned session can't have opened a counted gap (it had no human
            // signal, or it wouldn't be degenerate), but clear the attribution
            // anyway so a later signal can't be credited to a session that's gone.
            self.last_human_signal_session = None;
            self.last_human_signal_at = None;
        }
    }

    /// Snapshot of not-yet-ended sessions with positive active time that are
    /// eligible for a *partial* rollup (Phase 6c). A session qualifies when
    /// either:
    ///
    /// - its lineage wire fields differ from the last ones shipped — first
    ///   sight included — whatever its age (issue #179), so the cloud has a
    ///   sessions row with the right role and repos while the session runs; or
    /// - it started before `now - older_than` and has *new* active time since
    ///   the last partial shipped for it.
    ///
    /// Read-only — the caller marks them sent via [`mark_partials_sent`] only
    /// after the cloud accepts the batch, so a failed flush re-offers the same
    /// candidates next time. `older_than <= 0` disables partials altogether.
    pub fn partial_rollup_candidates(
        &self,
        now: OffsetDateTime,
        older_than: Duration,
    ) -> Vec<LiveSession> {
        if older_than <= Duration::ZERO {
            return Vec::new(); // partial rollups disabled
        }
        let cutoff = now - older_than;
        self.sessions
            .values()
            .filter(|s| !s.ended)
            .filter(|s| s.active_seconds > 0)
            .filter(|s| match &s.last_partial {
                None => true,
                Some((active, wire)) => {
                    *wire != s.wire || (s.started_at <= cutoff && *active != s.active_seconds)
                }
            })
            .cloned()
            .collect()
    }

    /// Record that the partial rollups in `sent` were shipped, pinning each
    /// session's `last_partial` watermark to what that partial reported — not
    /// to the registry now, so a change that landed mid-flush is offered on the
    /// next one (D-0020). The next partial is then only offered once the
    /// lineage changes or the counter grows again, so an idle long session
    /// doesn't re-ship an identical rollup every flush.
    pub fn mark_partials_sent(&mut self, sent: &[dira_core::sync::PartialSession]) {
        for p in sent {
            if let Some(s) = self.sessions.get_mut(&p.session_id) {
                s.last_partial = Some((p.active_seconds, p.lineage.wire(p.repo_canonical.clone())));
            }
        }
    }

    /// The single non-ended session observed for `repo`, or `None` when zero or
    /// more than one match. Used to attribute an observed commit to the session
    /// that produced it — we never guess, so an ambiguous (concurrent) or absent
    /// match yields `None` and the cloud falls back to author + time.
    pub fn session_for_repo(&self, repo: &str) -> Option<String> {
        let mut matches = self
            .sessions
            .values()
            .filter(|s| !s.ended && s.project.as_deref() == Some(repo));
        let first = matches.next()?;
        match matches.next() {
            Some(_) => None, // more than one active session for this repo
            None => Some(first.session_id.clone()),
        }
    }

    /// This session's sticky project, if the registry has seen one. The
    /// last-known-good fallback for token attribution (issue #93): `observe`
    /// sets `project` first-non-null and never clears it, so this is the
    /// registry's best answer even when the session's LATEST event carries no
    /// project (or none at all, as in a session the registry hasn't hydrated).
    pub fn project_for(&self, session_id: &str) -> Option<String> {
        self.sessions.get(session_id)?.project.clone()
    }

    /// The orchestrator this session was linked to, if the registry has seen
    /// the link (first non-null `parent_session` across its events).
    pub fn parent_of(&self, session_id: &str) -> Option<String> {
        self.sessions
            .get(session_id)?
            .lineage
            .parent_session
            .clone()
    }

    /// Resolve a stop selector to the session ids to close.
    pub fn select_manual(
        &self,
        by_handle: Option<&str>,
        by_label: Option<&str>,
        all: bool,
    ) -> Vec<String> {
        self.active_manual()
            .into_iter()
            .filter(|s| {
                if all {
                    true
                } else if let Some(h) = by_handle {
                    s.handle() == h || s.session_id == h
                } else if let Some(l) = by_label {
                    s.label.as_deref() == Some(l)
                } else {
                    false
                }
            })
            .map(|s| s.session_id)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dira_core::accounting::{self, Signal};

    /// WP-B1b: `device_key()` caches on first load, and
    /// `invalidate_device_key()` forces the NEXT call to reload rather than
    /// keep serving the stale cached key — the mechanism `sync.rs`'s
    /// `try_pending_key_flush` relies on after promoting a rotation.
    ///
    /// Uses `DIRA_DEVICE_SECRET` (never touches the OS keychain) so this is
    /// safe to run in any environment; this is the only test in this binary
    /// that calls `device_key()` without an explicit override, so the
    /// process-global env var can't race a concurrent test.
    #[tokio::test]
    async fn device_key_reloads_after_invalidation() {
        struct ClearEnv;
        impl Drop for ClearEnv {
            fn drop(&mut self) {
                std::env::remove_var(dira_core::identity::ENV_DEVICE_SECRET);
            }
        }
        let _clear = ClearEnv;

        let first = dira_core::signing::DeviceKey::generate();
        std::env::set_var(
            dira_core::identity::ENV_DEVICE_SECRET,
            first.secret_base64(),
        );

        let store = dira_core::Store::open_in_memory().await.unwrap();
        let config = dira_core::Config::default();
        let (state, _rx, _sync_rx, _knowledge_rx) =
            crate::build_state(store, config).await.unwrap();

        let loaded = state.device_key().await.expect("loads via env seed");
        assert_eq!(loaded.public_base64(), first.public_base64());
        // Cached: a second call returns the same key without re-reading env
        // (env doesn't change between calls here, so this mainly proves the
        // fast path doesn't error).
        let cached = state.device_key().await.expect("cached read");
        assert_eq!(cached.public_base64(), first.public_base64());

        // Swap the env seed and invalidate — the NEXT call must pick up the
        // NEW key, proving the cache doesn't silently keep serving the old one.
        let second = dira_core::signing::DeviceKey::generate();
        assert_ne!(first.public_base64(), second.public_base64());
        std::env::set_var(
            dira_core::identity::ENV_DEVICE_SECRET,
            second.secret_base64(),
        );
        state.invalidate_device_key();

        let reloaded = state
            .device_key()
            .await
            .expect("reloads after invalidation");
        assert_eq!(reloaded.public_base64(), second.public_base64());
    }

    /// Issue #270: nobody has answered the keychain dialog. Callers get their
    /// answer anyway, nothing holds the slot, and the key arrives by itself.
    #[tokio::test]
    async fn a_blocked_keychain_holds_no_lock_and_is_reported() {
        let _lock = dira_testkit::keychain_lock().await;
        dira_testkit::use_mock_keychain();
        let store = dira_core::Store::open_in_memory().await.unwrap();
        let (state, _rx, mut sync_rx, _k) = crate::build_state(store, dira_core::Config::default())
            .await
            .unwrap();
        let dialog = dira_testkit::block_keychain();

        let began = std::time::Instant::now();
        let (a, b) = tokio::join!(state.device_key(), state.device_key());
        assert!(a.is_none() && b.is_none());
        assert!(began.elapsed() < KEY_WAIT * 3, "{:?}", began.elapsed());
        assert_eq!(state.device_key.lock().loads, 1, "one dialog, not two");

        let now = OffsetDateTime::now_utc();
        assert_eq!(device_key_waiting_since(now), None, "too soon to bother");
        let since = device_key_waiting_since(now + KEY_NOTICE).expect("reported");
        assert!(since.starts_with(&now.year().to_string()));

        dialog.answer();
        tokio::time::timeout(std::time::Duration::from_secs(5), sync_rx.recv())
            .await
            .expect("the late key wakes the sync task");
        assert!(state.device_key().await.is_some());
        assert_eq!(device_key_waiting_since(now + KEY_NOTICE), None);
    }

    /// A person who clicks "Deny" must not cost the device its identity.
    #[tokio::test]
    async fn a_refused_keychain_never_replaces_the_key_of_a_linked_device() {
        let _lock = dira_testkit::keychain_lock().await;
        dira_testkit::use_mock_keychain();
        let store = dira_core::Store::open_in_memory().await.unwrap();
        dira_core::identity::load_or_create_unlinked(&store)
            .await
            .unwrap();
        dira_core::identity::bind_device(&store, "d", dira_testkit::GENERATION)
            .await
            .unwrap();
        let known = store
            .meta_get(dira_core::identity::META_PUBKEY)
            .await
            .unwrap();
        // The entry is there and cannot be read: the same as an empty one here.
        dira_testkit::use_mock_keychain();
        let (state, _rx, _s, _k) = crate::build_state(store.clone(), dira_core::Config::default())
            .await
            .unwrap();
        assert!(state.device_key().await.is_none());
        assert_eq!(
            store
                .meta_get(dira_core::identity::META_PUBKEY)
                .await
                .unwrap(),
            known
        );
        // And it does not ask again on every tick.
        assert!(state.device_key().await.is_none());
        assert_eq!(state.device_key.lock().loads, 1);
    }

    const IDLE: Duration = Duration::minutes(5);

    fn ev(session: &str, kind: EventKind, project: Option<&str>) -> RawEvent {
        ev_at(session, kind, project, 0)
    }

    /// An event at `OffsetDateTime::UNIX_EPOCH + secs`.
    fn ev_at(session: &str, kind: EventKind, project: Option<&str>, secs: i64) -> RawEvent {
        RawEvent {
            id: format!("{session}-{:?}-{secs:08}", kind),
            at: OffsetDateTime::UNIX_EPOCH + Duration::seconds(secs),
            session_id: session.to_string(),
            harness: Harness::ClaudeCode,
            kind,
            cwd: None,
            project: project.map(str::to_string),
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

    /// Like `ev_at`, but carries a `branch` — for the last-wins branch tracking
    /// tests, which need events that actually set it.
    fn ev_at_branch(
        session: &str,
        kind: EventKind,
        project: Option<&str>,
        secs: i64,
        branch: Option<&str>,
    ) -> RawEvent {
        RawEvent {
            branch: branch.map(str::to_string),
            ..ev_at(session, kind, project, secs)
        }
    }

    #[test]
    fn last_activity_at_tracks_the_newest_event_including_ended_sessions() {
        let repo = "github.com/acme/api";
        let mut reg = SessionRegistry::default();
        assert_eq!(
            reg.last_activity_at(),
            None,
            "empty registry ⇒ no activity yet"
        );

        reg.observe(&ev_at("s1", EventKind::SessionStart, Some(repo), 0), IDLE);
        assert_eq!(reg.last_activity_at(), Some(OffsetDateTime::UNIX_EPOCH));

        // A later event on a second session moves the newest-activity mark.
        reg.observe(&ev_at("s2", EventKind::SessionStart, Some(repo), 100), IDLE);
        assert_eq!(
            reg.last_activity_at(),
            Some(OffsetDateTime::UNIX_EPOCH + Duration::seconds(100))
        );

        // Ending s2 still counts as the newest activity — a just-ended session
        // must not make the registry look older than it is.
        reg.observe(&ev_at("s2", EventKind::SessionEnd, Some(repo), 150), IDLE);
        assert_eq!(
            reg.last_activity_at(),
            Some(OffsetDateTime::UNIX_EPOCH + Duration::seconds(150))
        );
    }

    /// The spec binding is first-non-null and sticky: a later event cannot
    /// replace it, a capture-time resolution only fills a gap, and a replayed
    /// log (hydrate) reproduces it.
    #[test]
    fn a_sessions_spec_is_first_non_null_and_never_overridden() {
        let p = Some("github.com/acme/api");
        let mut reg = SessionRegistry::default();
        reg.observe(&ev("s1", EventKind::SessionStart, p), IDLE);
        assert_eq!(reg.spec_of("s1"), None);
        // A resolution fills the gap...
        reg.set_spec_if_none("s1", "openspec:a");
        assert_eq!(reg.spec_of("s1").as_deref(), Some("openspec:a"));
        // ...and neither a second resolution nor a stamped event replaces it.
        reg.set_spec_if_none("s1", "openspec:b");
        let mut stamped = ev("s1", EventKind::UserPrompt, p);
        stamped.spec = Some("openspec:c".into());
        reg.observe(&stamped, IDLE);
        assert_eq!(reg.spec_of("s1").as_deref(), Some("openspec:a"));

        // An explicit spec on the opening event wins from the start, and a
        // fresh registry replaying the log reproduces it.
        let mut opening = ev("s2", EventKind::ManualStart, p);
        opening.spec = Some("capture-pipeline".into());
        let mut replay = SessionRegistry::default();
        replay.observe(&opening, IDLE);
        replay.set_spec_if_none("s2", "openspec:z");
        assert_eq!(replay.spec_of("s2").as_deref(), Some("capture-pipeline"));
        // Unknown session: no panic, no spec.
        replay.set_spec_if_none("nope", "x");
        assert_eq!(replay.spec_of("nope"), None);
    }

    #[test]
    fn session_for_repo_resolves_only_a_unique_active_match() {
        let repo = "github.com/acme/api";
        let mut reg = SessionRegistry::default();

        // Zero active sessions for the repo ⇒ None.
        assert_eq!(reg.session_for_repo(repo), None);

        // Exactly one active session ⇒ Some(its id).
        reg.observe(&ev("s1", EventKind::SessionStart, Some(repo)), IDLE);
        assert_eq!(reg.session_for_repo(repo).as_deref(), Some("s1"));

        // A second active session on the same repo ⇒ ambiguous ⇒ None.
        reg.observe(&ev("s2", EventKind::SessionStart, Some(repo)), IDLE);
        assert_eq!(reg.session_for_repo(repo), None);

        // End s2; s1 is again the unique active match.
        reg.observe(&ev("s2", EventKind::SessionEnd, Some(repo)), IDLE);
        assert_eq!(reg.session_for_repo(repo).as_deref(), Some("s1"));

        // A different repo with no active session ⇒ None.
        assert_eq!(reg.session_for_repo("github.com/acme/other"), None);
    }

    /// Test `now`, far enough past the fixture events that nothing is stale.
    const NOW: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;
    /// Test staleness bound — generous, so only tests that *mean* to go stale do.
    const STALE: Duration = Duration::hours(4);

    /// `active()` at the fixture clock. Every test that predates the signal +
    /// staleness filters (issue #74) reads through here.
    fn live(reg: &SessionRegistry) -> Vec<LiveSession> {
        reg.active(NOW, STALE)
    }

    #[test]
    fn session_reactivates_after_end_when_activity_resumes() {
        let repo = "github.com/acme/api";
        let mut reg = SessionRegistry::default();

        // A tool call makes the session real; without one it is lifecycle noise
        // and `active` would (correctly, per issue #74) never report it at all.
        reg.observe(&ev("s1", EventKind::SessionStart, Some(repo)), IDLE);
        reg.observe(&ev("s1", EventKind::PostTool, Some(repo)), IDLE);
        // SessionEnd (e.g. Claude Code compaction) ends it.
        reg.observe(&ev("s1", EventKind::SessionEnd, Some(repo)), IDLE);
        assert!(live(&reg).is_empty(), "ended session is not active");

        // Activity resumes on the same id — it must come back as active.
        reg.observe(&ev("s1", EventKind::SessionStart, Some(repo)), IDLE);
        assert_eq!(live(&reg).len(), 1, "SessionStart reactivates");

        reg.observe(&ev("s1", EventKind::SessionEnd, Some(repo)), IDLE);
        reg.observe(&ev("s1", EventKind::PostTool, Some(repo)), IDLE);
        assert_eq!(live(&reg).len(), 1, "a tool event after end reactivates");
    }

    /// Issue #74's core claim: a session whose whole life is lifecycle events did
    /// no observable work and must not be reported as live.
    #[test]
    fn a_bare_session_start_is_never_reported_as_live() {
        let mut reg = SessionRegistry::default();
        reg.observe(&ev("phantom", EventKind::SessionStart, None), IDLE);

        assert!(live(&reg).is_empty(), "a bare SessionStart is not live");
        assert!(
            reg.is_degenerate("phantom"),
            "and the writer can recognise it as prunable"
        );
    }

    /// The signal predicate is the UNION of human signal and agent activity, so a
    /// headless run that never submits a prompt is still fully real. This is the
    /// regression that would silently delete legitimate agent-only work.
    #[test]
    fn an_agent_only_session_is_live_from_its_first_tool_call() {
        let mut reg = SessionRegistry::default();
        reg.observe(&ev("agent", EventKind::SessionStart, None), IDLE);
        reg.observe(&ev_at("agent", EventKind::PreTool, None, 1), IDLE);

        assert_eq!(live(&reg).len(), 1, "a tool call alone makes it live");
        assert!(
            !reg.is_degenerate("agent"),
            "and it must never be prunable — no prompt is not the same as no work"
        );
    }

    /// An unknown session is "no opinion", not "degenerate": the hydrate replay
    /// only covers the last day, so absence must never authorise a prune.
    #[test]
    fn an_unknown_session_is_not_degenerate() {
        let reg = SessionRegistry::default();
        assert!(!reg.is_degenerate("never-seen"));
    }

    /// A session that did real work but never received a `SessionEnd` (crashed or
    /// force-quit harness) must stop being reported as live once it goes quiet —
    /// four such sessions were found in production still broadcast as "Right now"
    /// after 10–31 hours idle.
    #[test]
    fn a_real_session_that_never_ended_goes_quiet_once_stale() {
        let mut reg = SessionRegistry::default();
        reg.observe(&ev("zombie", EventKind::SessionStart, None), IDLE);
        reg.observe(&ev_at("zombie", EventKind::Stop, None, 60), IDLE);

        let last_event = OffsetDateTime::UNIX_EPOCH + Duration::seconds(60);
        assert_eq!(
            reg.active(last_event + Duration::hours(1), STALE).len(),
            1,
            "an hour of quiet is an ordinary pause, not a dead session"
        );
        assert!(
            reg.active(last_event + Duration::hours(5), STALE)
                .is_empty(),
            "past the staleness bound it is no longer 'right now'"
        );

        // Nothing was evicted: if the harness comes back, so does the session,
        // with its history intact.
        reg.observe(&ev_at("zombie", EventKind::PostTool, None, 40_000), IDLE);
        let resumed = reg.active(last_event + Duration::hours(12), STALE);
        assert_eq!(resumed.len(), 1, "a resumed session is reported again");
        assert_eq!(
            resumed[0].started_at,
            OffsetDateTime::UNIX_EPOCH,
            "and keeps its original start, so accounting is unaffected"
        );
    }

    /// A manual `dira start` must keep accruing while the user is away from the
    /// keyboard, so the idle ticker's view is deliberately unfiltered.
    #[test]
    fn a_manual_session_is_never_hidden_by_the_staleness_bound() {
        let mut reg = SessionRegistry::default();
        reg.observe(&ev("manual", EventKind::ManualStart, None), IDLE);

        assert_eq!(
            reg.active_manual().len(),
            1,
            "the ticker still sees it — it is what keeps the session fresh"
        );
    }

    /// Phase 6b: the incrementally-maintained `active_seconds` /
    /// `engaged_seconds` on a `LiveSession` must equal the one-shot
    /// accounting-core scan over the identical event sequence. This is the
    /// equivalence the heartbeat relies on to read the registry instead of
    /// re-scanning SQLite each tick.
    fn registry_counter_equals_accounting(seq: &[(EventKind, i64)]) {
        let p = Some("github.com/acme/api");
        let mut reg = SessionRegistry::default();
        for (kind, secs) in seq {
            reg.observe(&ev_at("s1", *kind, p, *secs), IDLE);
        }
        let s = reg.sessions.get("s1").expect("session present in registry");

        // Agent wall-clock over *all* events, under the same policy the registry
        // used. This is the guard that keeps the registry's incremental sum and
        // the one-shot batch scan from ever disagreeing — the two numbers a user
        // sees as "live" and "reported".
        let all_samples: Vec<accounting::AgentSample> = seq
            .iter()
            .map(|(kind, secs)| accounting::AgentSample {
                at: OffsetDateTime::UNIX_EPOCH + Duration::seconds(*secs),
                opens_span: kind.opens_agent_span(),
            })
            .collect();
        let expect_active = accounting::agent_active_seconds(&all_samples, reg.agent).max(0) as u64;
        assert_eq!(
            s.active_seconds, expect_active,
            "incremental active_seconds must equal accounting::agent_active_seconds for {seq:?}"
        );

        // engaged_seconds over human signals only.
        let signals: Vec<Signal> = seq
            .iter()
            .filter(|(k, _)| k.is_human_signal())
            .map(|(_, secs)| Signal {
                at: OffsetDateTime::UNIX_EPOCH + Duration::seconds(*secs),
                project: p.map(str::to_string),
            })
            .collect();
        let expect_engaged = accounting::total_human_seconds(&signals, IDLE).max(0) as u64;
        assert_eq!(
            s.engaged_seconds, expect_engaged,
            "incremental engaged_seconds must equal accounting::total_human_seconds for {seq:?}"
        );
    }

    #[test]
    fn partial_rollup_candidates_respect_age_growth_and_watermark() {
        let p = Some("github.com/acme/api");
        let mut reg = SessionRegistry::default();
        // A session that started "now" with some activity.
        reg.observe(&ev_at("s1", EventKind::SessionStart, p, 0), IDLE);
        reg.observe(&ev_at("s1", EventKind::PreTool, p, 30), IDLE);

        let start = OffsetDateTime::UNIX_EPOCH;
        // Too young (threshold 1h, only 30s old), but never shipped ⇒ first sight
        // is a candidate whatever its age (issue #179).
        let young_at = start + Duration::seconds(30);
        let young = reg.partial_rollup_candidates(young_at, Duration::hours(1));
        assert_eq!(young.len(), 1, "first sight ships a partial at once");
        send(&mut reg, young_at);

        // Growth on a young session waits for the age threshold.
        reg.observe(&ev_at("s1", EventKind::PostTool, p, 45), IDLE);
        assert!(
            reg.partial_rollup_candidates(young_at, Duration::hours(1))
                .is_empty(),
            "a young session's growth alone is not a re-send"
        );

        // Old enough now ⇒ eligible (new active time since the last partial).
        let now = start + Duration::hours(2);
        let cands = reg.partial_rollup_candidates(now, Duration::hours(1));
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].session_id, "s1");
        assert_eq!(cands[0].active_seconds, 45);

        // Mark it sent: the same active_seconds must no longer be offered.
        send(&mut reg, now);
        let after = reg.partial_rollup_candidates(now, Duration::hours(1));
        assert!(after.is_empty(), "no new activity since last partial");

        // New activity within idle of the prior event grows active_seconds (gap
        // 30s→60s is within the 5min idle) ⇒ eligible again.
        reg.observe(&ev_at("s1", EventKind::PostTool, p, 60), IDLE);
        let grown = reg
            .sessions
            .get("s1")
            .map(|s| s.active_seconds)
            .unwrap_or(0);
        assert_eq!(grown, 60, "active grew from 45 to 60");
        let grown = reg.partial_rollup_candidates(now, Duration::hours(1));
        assert_eq!(grown.len(), 1, "growth re-offers the partial");

        // A disabled threshold (0) never offers candidates.
        assert!(reg
            .partial_rollup_candidates(now, Duration::ZERO)
            .is_empty());
    }

    /// Ship whatever is a candidate at `now` (1h threshold), as an acked flush
    /// does, and return the ids that went out.
    fn send(reg: &mut SessionRegistry, now: OffsetDateTime) -> Vec<String> {
        let sent: Vec<_> = reg
            .partial_rollup_candidates(now, Duration::hours(1))
            .into_iter()
            .map(LiveSession::into_partial)
            .collect();
        reg.mark_partials_sent(&sent);
        let mut ids: Vec<String> = sent.into_iter().map(|p| p.session_id).collect();
        ids.sort();
        ids
    }

    /// An event in (or below) a Claude Desktop scratch workspace.
    fn scratch_ev(session: &str, kind: EventKind, secs: i64) -> RawEvent {
        RawEvent {
            cwd: Some("/u/Claude/scratch-workspaces/acct/org/scratch-x".into()),
            lineage: dira_core::model::Lineage {
                workspace: Some("ws".into()),
                ..Default::default()
            },
            ..ev_at(session, kind, None, secs)
        }
    }

    /// Issue #179: each lineage change ships exactly one partial right away —
    /// first sight, a spawn, a parent link and a verdict flip — however young
    /// the session is, and nothing re-ships while the lineage holds still.
    #[test]
    fn lineage_changes_ship_one_partial_each_whatever_the_age() {
        let p = Some("github.com/acme/api");
        let t = |secs| OffsetDateTime::UNIX_EPOCH + Duration::seconds(secs);
        let mut reg = SessionRegistry::default();

        // First sight: one partial, then quiet.
        reg.observe(&ev_at("s1", EventKind::UserPrompt, p, 0), IDLE);
        reg.observe(&ev_at("s1", EventKind::PreTool, p, 10), IDLE);
        assert_eq!(send(&mut reg, t(10)), ["s1"], "first sight");
        assert!(send(&mut reg, t(10)).is_empty(), "first sight ships once");

        // A spawn: the session becomes a run head.
        reg.observe(
            &RawEvent {
                lineage: dira_core::model::Lineage {
                    spawned: Some("local_child".into()),
                    ..Default::default()
                },
                ..ev_at("s1", EventKind::PostTool, p, 20)
            },
            IDLE,
        );
        assert_eq!(send(&mut reg, t(20)), ["s1"], "a spawn");
        assert!(send(&mut reg, t(20)).is_empty(), "a spawn ships once");

        // A parent link on a child already shipped without one.
        reg.observe(&ev_at("c1", EventKind::UserPrompt, p, 30), IDLE);
        reg.observe(&ev_at("c1", EventKind::PreTool, p, 40), IDLE);
        assert_eq!(send(&mut reg, t(40)), ["c1"], "the child's first sight");
        reg.observe(
            &RawEvent {
                lineage: dira_core::model::Lineage {
                    parent_session: Some("s1".into()),
                    ..Default::default()
                },
                ..ev_at("c1", EventKind::PostTool, p, 50)
            },
            IDLE,
        );
        assert_eq!(send(&mut reg, t(50)), ["c1"], "a parent link");
        assert!(send(&mut reg, t(50)).is_empty(), "a parent link ships once");

        // A verdict flip: a scratch session that spawns is an orchestrator,
        // then a repo resolved outside the scratch dir retracts the verdict.
        reg.observe(&scratch_ev("o1", EventKind::UserPrompt, 60), IDLE);
        reg.observe(
            &RawEvent {
                lineage: dira_core::model::Lineage {
                    workspace: Some("ws".into()),
                    spawned: Some("local_kid".into()),
                    ..Default::default()
                },
                ..scratch_ev("o1", EventKind::PreTool, 70)
            },
            IDLE,
        );
        assert!(reg.sessions["o1"].lineage.orchestrator);
        assert_eq!(send(&mut reg, t(70)), ["o1"], "first sight as orchestrator");
        reg.observe(
            &RawEvent {
                cwd: Some("/u/src/api".into()),
                ..ev_at("o1", EventKind::PostTool, p, 80)
            },
            IDLE,
        );
        assert!(
            !reg.sessions["o1"].lineage.orchestrator,
            "the verdict flipped"
        );
        assert_eq!(send(&mut reg, t(80)), ["o1"], "a verdict flip");
        assert!(
            send(&mut reg, t(80)).is_empty(),
            "a verdict flip ships once"
        );
    }

    /// A scratch session that spawns nothing and resolves no repo (a scheduled
    /// dashboard refresh) is an ordinary session on the wire: no role, no
    /// workspace ref, no repos (DIRASH-0044).
    #[test]
    fn a_repo_less_scratch_session_ships_no_orchestration_lineage() {
        let t = |secs| OffsetDateTime::UNIX_EPOCH + Duration::seconds(secs);
        let mut reg = SessionRegistry::default();
        reg.observe(&scratch_ev("cron", EventKind::UserPrompt, 0), IDLE);
        reg.observe(&scratch_ev("cron", EventKind::PreTool, 10), IDLE);
        let live = &reg.sessions["cron"];
        assert!(!live.lineage.orchestrator);
        assert_eq!(live.wire.role, None);
        assert_eq!(live.wire.workspace_ref, None);
        assert_eq!(live.wire.repos, None);
        assert_eq!(send(&mut reg, t(10)), ["cron"], "first sight still ships");
    }

    /// A trigger the transcript pass finds after the hook's event was folded
    /// changes the wire, so a live scheduled session ships it on the next flush
    /// even with no new active time (DIRASH-0046); and a repeat is not a change.
    #[test]
    fn a_newly_seen_trigger_is_offered_as_a_partial_once() {
        use dira_contract::SessionTrigger;
        let t = |secs| OffsetDateTime::UNIX_EPOCH + Duration::seconds(secs);
        let mut reg = SessionRegistry::default();
        reg.observe(&scratch_ev("cron", EventKind::UserPrompt, 0), IDLE);
        reg.observe(&scratch_ev("cron", EventKind::PreTool, 10), IDLE);
        assert_eq!(send(&mut reg, t(10)), ["cron"]);
        assert!(send(&mut reg, t(10)).is_empty(), "nothing changed");

        reg.observe_trigger("cron", Some(SessionTrigger::Scheduled), None);
        assert_eq!(send(&mut reg, t(10)), ["cron"], "the trigger ships");
        // The slug arriving later is a second change, then it is quiet.
        reg.observe_trigger("cron", Some(SessionTrigger::Scheduled), Some("nightly"));
        assert_eq!(send(&mut reg, t(10)), ["cron"]);
        reg.observe_trigger("cron", Some(SessionTrigger::Scheduled), Some("other"));
        assert!(send(&mut reg, t(10)).is_empty(), "first non-null wins");
        let live = &reg.sessions["cron"];
        assert_eq!(live.wire.trigger_name.as_deref(), Some("nightly"));
        assert_eq!(
            reg.trigger_of("cron"),
            (Some(SessionTrigger::Scheduled), Some("nightly".into()))
        );
        // An unknown session is ignored, never created.
        reg.observe_trigger("ghost", Some(SessionTrigger::Scheduled), None);
        assert_eq!(reg.trigger_of("ghost"), (None, None));
    }

    /// The marks pin what was *sent*: a lineage change landing between the
    /// snapshot and the ack is still offered on the next flush.
    #[test]
    fn a_lineage_change_mid_flush_is_offered_next_flush() {
        let p = Some("github.com/acme/api");
        let now = OffsetDateTime::UNIX_EPOCH + Duration::seconds(20);
        let mut reg = SessionRegistry::default();
        reg.observe(&ev_at("s1", EventKind::UserPrompt, p, 0), IDLE);
        reg.observe(&ev_at("s1", EventKind::PreTool, p, 10), IDLE);
        let sent: Vec<_> = reg
            .partial_rollup_candidates(now, Duration::hours(1))
            .into_iter()
            .map(LiveSession::into_partial)
            .collect();
        // The session spawns a child while that flush is in flight.
        reg.observe(
            &RawEvent {
                lineage: dira_core::model::Lineage {
                    spawned: Some("local_child".into()),
                    ..Default::default()
                },
                ..ev_at("s1", EventKind::PostTool, p, 20)
            },
            IDLE,
        );
        reg.mark_partials_sent(&sent);
        assert_eq!(send(&mut reg, now), ["s1"], "the spawn is not lost");
    }

    /// The watermark is what the rollup would carry, not the raw lineage: a
    /// plain session reaching a second repo changes nothing on its wire (its
    /// `repos` stays absent, its `repoCanonical` first-seen), so nothing ships.
    #[test]
    fn a_plain_session_reaching_another_repo_ships_nothing_new() {
        let now = OffsetDateTime::UNIX_EPOCH + Duration::seconds(20);
        let mut reg = SessionRegistry::default();
        reg.observe(
            &ev_at("s1", EventKind::UserPrompt, Some("github.com/acme/api"), 0),
            IDLE,
        );
        reg.observe(
            &ev_at("s1", EventKind::PreTool, Some("github.com/acme/api"), 10),
            IDLE,
        );
        assert_eq!(send(&mut reg, now), ["s1"], "first sight");
        reg.observe(
            &ev_at("s1", EventKind::PostTool, Some("github.com/acme/web"), 20),
            IDLE,
        );
        assert!(send(&mut reg, now).is_empty(), "the wire did not change");
    }

    #[test]
    fn ended_session_is_not_a_partial_candidate() {
        let p = Some("github.com/acme/api");
        let mut reg = SessionRegistry::default();
        reg.observe(&ev_at("s1", EventKind::SessionStart, p, 0), IDLE);
        reg.observe(&ev_at("s1", EventKind::PreTool, p, 30), IDLE);
        reg.observe(&ev_at("s1", EventKind::SessionEnd, p, 40), IDLE);
        let now = OffsetDateTime::UNIX_EPOCH + Duration::hours(2);
        assert!(
            reg.partial_rollup_candidates(now, Duration::hours(1))
                .is_empty(),
            "an ended session ships via the normal ended rollup, not a partial"
        );
    }

    #[test]
    fn incremental_counters_equal_accounting_core() {
        use EventKind::*;
        // Dense activity, all gaps within idle.
        registry_counter_equals_accounting(&[
            (SessionStart, 0),
            (UserPrompt, 10),
            (PreTool, 30),
            (PostTool, 60),
            (UserPrompt, 90),
            (Stop, 120),
            (SessionEnd, 150),
        ]);
        // A wide idle gap in the middle must be trimmed from both counters.
        registry_counter_equals_accounting(&[
            (SessionStart, 0),
            (UserPrompt, 30),
            // > 5min idle gap here, excluded:
            (UserPrompt, 30 + 600),
            (PreTool, 30 + 600 + 20),
            (UserPrompt, 30 + 600 + 50),
        ]);
        // Activity-only session (no human signals) ⇒ engaged stays 0.
        registry_counter_equals_accounting(&[
            (SessionStart, 0),
            (PreTool, 5),
            (PostTool, 25),
            (PreTool, 40),
        ]);
        // A single event ⇒ both zero.
        registry_counter_equals_accounting(&[(SessionStart, 0)]);
    }

    #[test]
    fn engaged_seconds_are_deduped_and_attributed_across_sessions() {
        // The parallel-supervision case: two sessions, ONE prompt each, interleaved.
        // In isolation each session has a single signal, so the old per-session
        // counter read 0 for both. With registry-level opening-signal attribution,
        // each counted gap is credited to the session that opened it, so the
        // per-session counters are non-zero and sum to the deduped grand total.
        let p = Some("github.com/acme/api");
        let mut reg = SessionRegistry::default();
        reg.observe(&ev_at("s1", EventKind::UserPrompt, p, 0), IDLE); // opens 0..60
        reg.observe(&ev_at("s2", EventKind::UserPrompt, p, 60), IDLE); // opens 60..120
        reg.observe(&ev_at("s1", EventKind::UserPrompt, p, 120), IDLE); // last signal

        let s1 = reg.sessions.get("s1").unwrap().engaged_seconds;
        let s2 = reg.sessions.get("s2").unwrap().engaged_seconds;

        // Cross-check against the one-shot accounting core: per-session values must
        // equal per_key_seconds keyed by session, and sum to total_human_seconds.
        let keyed: Vec<(OffsetDateTime, &str)> = [(0, "s1"), (60, "s2"), (120, "s1")]
            .into_iter()
            .map(|(secs, sid)| (OffsetDateTime::UNIX_EPOCH + Duration::seconds(secs), sid))
            .collect();
        let by = accounting::per_key_seconds(&keyed, IDLE);
        assert_eq!(s1 as i64, by[&"s1"]); // gap 0..60
        assert_eq!(s2 as i64, by[&"s2"]); // gap 60..120
        assert_eq!(s1, 60);
        assert_eq!(s2, 60);

        let signals: Vec<Signal> = [0i64, 60, 120]
            .into_iter()
            .map(|secs| Signal {
                at: OffsetDateTime::UNIX_EPOCH + Duration::seconds(secs),
                project: p.map(str::to_string),
            })
            .collect();
        assert_eq!(
            s1 + s2,
            accounting::total_human_seconds(&signals, IDLE) as u64,
            "per-session engaged must sum to the deduped grand total",
        );
    }

    /// Issue #40: a partial rollup for a still-live session needs `prompts` and
    /// `branch` filled in instead of `None`/0. `prompts` counts `UserPrompt`
    /// events; `branch` is last-wins over any event that carries one, and a
    /// branchless event must never clear a previously-resolved branch.
    #[test]
    fn observe_counts_prompts_and_tracks_last_branch() {
        let p = Some("github.com/acme/api");
        let mut reg = SessionRegistry::default();

        reg.observe(
            &ev_at_branch("s1", EventKind::SessionStart, p, 0, Some("main")),
            IDLE,
        );
        reg.observe(
            &ev_at_branch("s1", EventKind::UserPrompt, p, 10, Some("main")),
            IDLE,
        );
        reg.observe(&ev_at("s1", EventKind::PreTool, p, 20), IDLE);
        reg.observe(&ev_at("s1", EventKind::PostTool, p, 30), IDLE);
        // Branch flips mid-session.
        reg.observe(
            &ev_at_branch("s1", EventKind::UserPrompt, p, 40, Some("feat/x")),
            IDLE,
        );
        // A branchless event must NOT clear the resolved branch.
        reg.observe(&ev_at("s1", EventKind::PostTool, p, 50), IDLE);

        let s1 = reg.sessions.get("s1").expect("session present");
        assert_eq!(s1.prompts, 2, "two UserPrompt events observed");
        assert_eq!(
            s1.branch.as_deref(),
            Some("feat/x"),
            "last non-null branch wins, and a later branchless event doesn't clear it"
        );

        // Replay-equivalence: a fresh registry fed the identical sequence
        // reproduces the same (prompts, branch) — the guarantee `hydrate` relies
        // on to reconstruct live state after a daemon restart.
        let seq = [
            ev_at_branch("s1", EventKind::SessionStart, p, 0, Some("main")),
            ev_at_branch("s1", EventKind::UserPrompt, p, 10, Some("main")),
            ev_at("s1", EventKind::PreTool, p, 20),
            ev_at("s1", EventKind::PostTool, p, 30),
            ev_at_branch("s1", EventKind::UserPrompt, p, 40, Some("feat/x")),
            ev_at("s1", EventKind::PostTool, p, 50),
        ];
        let mut replay = SessionRegistry::default();
        for ev in &seq {
            replay.observe(ev, IDLE);
        }
        let replayed = replay.sessions.get("s1").expect("session present");
        assert_eq!(replayed.prompts, s1.prompts);
        assert_eq!(replayed.branch, s1.branch);
    }

    #[test]
    fn a_late_event_neither_double_credits_nor_reopens_an_ended_session() {
        let mut reg = SessionRegistry::default();
        for (kind, secs) in [
            (EventKind::PreTool, 0),
            (EventKind::PostTool, 240),
            // Replayed from the spool: older than what was already folded.
            (EventKind::PostTool, 60),
            (EventKind::PostTool, 300),
        ] {
            reg.observe(&ev_at("s1", kind, None, secs), IDLE);
        }
        let credited = reg.sessions["s1"].active_seconds;
        assert!(
            credited <= 300,
            "a late event must not re-credit a gap: {credited}"
        );

        reg.observe(&ev_at("s1", EventKind::SessionEnd, None, 400), IDLE);
        reg.observe(&ev_at("s1", EventKind::UserPrompt, None, 350), IDLE);
        assert!(
            reg.sessions["s1"].ended,
            "a late event never reopens an ended session"
        );
        assert_eq!(reg.sessions["s1"].prompts, 1, "but it still counts");
    }
}
