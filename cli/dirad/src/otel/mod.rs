//! Harness telemetry in the daemon.
//!
//! [`receive`] accepts OTLP on the loopback ingress and hands on what is left
//! after reduction. One task here writes it to the store, apart from the capture
//! writer, so telemetry can never hold up a hook. [`forward`] sends it to the
//! user's own collectors, and [`signals`] adds dira's own metrics.
//!
//! Nothing in here talks to the dira cloud, and no sync code reads what it
//! stores (DIRASH-0090).

pub mod forward;
pub mod receive;
pub mod signals;

use crate::heartbeat::fmt_rfc3339 as fmt;
use crate::state::AppState;
use dira_core::otel::compare::{compare, ActiveTime};
use dira_core::otel::config::OtelKnobs;
use dira_core::otel::reduce::{DecisionSource, Reduced};
use dira_core::protocol::{OtelAction, OtelView, Response};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use time::OffsetDateTime;
use tokio::sync::{mpsc, Semaphore};

/// `meta` key: when a usable export last arrived.
const META_LAST_RECEIVED: &str = "otel_last_received_at";

/// Reduced exports waiting for the store. Beyond it the harness is asked to
/// send again later.
const QUEUE: usize = 64;

pub struct Hub {
    knobs: RwLock<OtelKnobs>,
    tx: mpsc::Sender<Reduced>,
    /// Taken by [`spawn`].
    rx: Mutex<Option<mpsc::Receiver<Reduced>>>,
    inflight: Arc<Semaphore>,
    lanes: Mutex<Vec<forward::Running>>,
    last_received: Mutex<Option<OffsetDateTime>>,
    refused: AtomicU64,
    lost: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    crate::control::lock_recover(m)
}

impl Hub {
    pub fn new(knobs: OtelKnobs) -> Self {
        let (tx, rx) = mpsc::channel(QUEUE);
        Self {
            knobs: RwLock::new(knobs),
            tx,
            rx: Mutex::new(Some(rx)),
            inflight: Arc::new(Semaphore::new(receive::MAX_INFLIGHT)),
            lanes: Mutex::new(Vec::new()),
            last_received: Mutex::new(None),
            refused: AtomicU64::new(0),
            lost: AtomicU64::new(0),
        }
    }

    fn knobs(&self) -> OtelKnobs {
        self.knobs
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn enabled(&self) -> bool {
        self.knobs
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enabled
    }
}

/// Start the store writer and the configured forward targets.
pub async fn spawn(state: AppState) {
    let Some(rx) = lock(&state.otel.rx).take() else {
        return;
    };
    if let Ok(Some(at)) = state.store.meta_get(META_LAST_RECEIVED).await {
        let at = OffsetDateTime::parse(&at, &time::format_description::well_known::Rfc3339);
        *lock(&state.otel.last_received) = at.ok();
    }
    tokio::spawn(store_all(state.clone(), rx));
    apply(&state, state.otel.knobs()).await;
}

/// Switch to `knobs` without a restart.
pub async fn apply(state: &AppState, knobs: OtelKnobs) {
    *state
        .otel
        .knobs
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = knobs.clone();
    forward::apply(state, &knobs).await;
}

async fn store_all(state: AppState, mut rx: mpsc::Receiver<Reduced>) {
    let mut decisions = Decisions::default();
    while let Some(mut batch) = rx.recv().await {
        decisions.join(&mut batch);
        let mut stored = state.store.record_otel(&batch).await;
        for wait_ms in [100, 1000] {
            if stored.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
            stored = state.store.record_otel(&batch).await;
        }
        match stored {
            Ok(n) => {
                tracing::debug!(?n, "stored telemetry");
                let at = fmt(OffsetDateTime::now_utc());
                let _ = state.store.meta_set(META_LAST_RECEIVED, &at).await;
                forward::wake(&state);
            }
            Err(e) => {
                state.otel.lost.fetch_add(1, Ordering::Relaxed);
                tracing::warn!("telemetry could not be stored: {e}");
            }
        }
    }
}

/// Who allowed each tool call. Claude Code says so when it decides, and again
/// on the result only for some calls, so the two are joined here.
#[derive(Default)]
struct Decisions {
    by_use: HashMap<String, DecisionSource>,
    order: VecDeque<String>,
}

impl Decisions {
    /// Calls that never finish (an interrupted session) would pile up.
    const MAX: usize = 4096;

    fn join(&mut self, batch: &mut Reduced) {
        for d in batch.decisions.drain(..) {
            if self.by_use.insert(d.use_id.clone(), d.source).is_none() {
                self.order.push_back(d.use_id);
            }
        }
        while self.order.len() > Self::MAX {
            if let Some(old) = self.order.pop_front() {
                self.by_use.remove(&old);
            }
        }
        for t in &mut batch.tools {
            let known = t.use_id.as_ref().and_then(|id| self.by_use.get(id));
            t.decision_source = t.decision_source.or(known.copied());
        }
    }
}

pub async fn dispatch(state: &AppState, action: OtelAction) -> Response {
    match action {
        OtelAction::Status => Response::Otel(Box::new(view(state).await)),
        OtelAction::Reload => match dira_core::Config::load() {
            Ok(config) => {
                apply(state, config.otel).await;
                Response::Otel(Box::new(view(state).await))
            }
            Err(e) => Response::Error {
                message: format!("config: {e}"),
            },
        },
        OtelAction::Compare { week, session } => compare_window(state, week, session).await,
    }
}

/// For `dira status`: nothing while telemetry is off.
pub async fn status(state: &AppState) -> Option<OtelView> {
    if !state.otel.enabled() {
        return None;
    }
    Some(view(state).await)
}

async fn view(state: &AppState) -> OtelView {
    let hub = &state.otel;
    let last_received = *lock(&hub.last_received);
    OtelView {
        enabled: hub.enabled(),
        last_received_at: last_received.map(fmt),
        refused: hub.refused.load(Ordering::Relaxed),
        lost: hub.lost.load(Ordering::Relaxed),
        targets: forward::views(state).await,
    }
}

async fn compare_window(state: &AppState, week: bool, session: Option<String>) -> Response {
    let mut since = crate::control::start_of_today(state);
    if week {
        since -= time::Duration::days(7);
    }
    let session = session.as_deref();
    let read = async {
        let input = state.store.otel_compare_input(since, session).await?;
        let active = state.store.otel_active_time(since, session).await?;
        let events = state.store.events_since(Some(since)).await?;
        Ok::<_, dira_core::Error>((input, active, events))
    };
    let (input, active, mut events) = match read.await {
        Ok(r) => r,
        Err(e) => {
            return Response::Error {
                message: format!("compare: {e}"),
            }
        }
    };
    let mut out = compare(&input);
    if !active.is_empty() {
        // dira's time over exactly the sessions the telemetry covers.
        let ids: HashSet<&str> = active.iter().map(|(s, ..)| s.as_str()).collect();
        events.retain(|e| ids.contains(e.session_id.as_str()));
        let dira =
            dira_core::report::build(&events, state.config.idle(), state.config.agent_policy());
        out.active_time = Some(ActiveTime {
            sessions: ids.len() as u64,
            telemetry_user_seconds: active.iter().map(|a| a.1).sum::<f64>() as i64,
            telemetry_agent_seconds: active.iter().map(|a| a.2).sum::<f64>() as i64,
            dira_human_seconds: dira.total_human_seconds,
            dira_agent_seconds: dira.total_agent_seconds,
        });
    }
    Response::OtelCompare(Box::new(out))
}
