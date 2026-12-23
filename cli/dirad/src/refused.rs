//! The daemon's life while its store is a dira 0.x file (DIRASH-0080).
//!
//! Exiting would be simplest and wrong: launchd and systemd restart a daemon
//! that exits, every few seconds, for as long as the file is there. So it stays
//! up without a store. It answers `Ping` and `DaemonInfo` (with the reason),
//! spools the hooks it is given for the new store (DIRASH-0049), refuses
//! everything else with the same message, and starts normally once the old file
//! has been moved away.

use crate::{control, spool, ShutdownSignals};
use dira_core::protocol::{Request, Response};
use dira_core::{Config, Store};
use dira_sources::spool::{self as records, Record};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// How often the file is looked at again.
const RECHECK: Duration = Duration::from_secs(5);
/// The spool is trimmed to its cap once per this many looks: the drain that
/// normally does it needs a store.
const TRIM_EVERY: u32 = 60;

struct Refusal {
    config: Config,
    /// Why, as of the last look: it changes when only part of the store is moved.
    message: Mutex<String>,
    started: Instant,
    shutdown: Notify,
}

impl Refusal {
    fn reason(&self) -> String {
        control::lock_recover(&self.message).clone()
    }

    fn refuse(&self) -> Response {
        Response::Error {
            message: self.reason(),
        }
    }
}

/// Returns `true` once the store may be opened, which is at once unless it is a
/// 0.x file, or `false` when asked to shut down first.
pub(crate) async fn until_usable(
    config: &Config,
    listener: &mut dira_ipc::Listener,
    signals: &mut ShutdownSignals,
) -> bool {
    // Any other failure is `Store::open`'s to report.
    let refused = || match Store::check_compatible(&config.db_path) {
        Err(e) if e.is_store_refusal() => Some(e.to_string()),
        _ => None,
    };
    let Some(message) = refused() else {
        return true;
    };
    tracing::error!("not capturing: {message}");
    let refusal = Arc::new(Refusal {
        config: config.clone(),
        message: Mutex::new(message),
        started: Instant::now(),
        shutdown: Notify::new(),
    });
    let mut recheck = tokio::time::interval(RECHECK);
    let mut looks = 0u32;
    let mut stop = std::pin::pin!(crate::wait_for_shutdown_signal(&refusal.shutdown, signals));
    loop {
        let mut accept = std::pin::pin!(listener.accept());
        // One `accept` is kept across rechecks rather than dropped by each.
        let accepted = loop {
            tokio::select! {
                r = &mut accept => break r,
                _ = &mut stop => return false,
                _ = recheck.tick() => {
                    let Some(message) = refused() else {
                        tracing::info!("the old store is gone; starting");
                        return true;
                    };
                    *control::lock_recover(&refusal.message) = message;
                    looks += 1;
                    if looks.is_multiple_of(TRIM_EVERY) {
                        trim_spool(config);
                    }
                }
            }
        };
        match accepted {
            Ok(stream) => {
                tokio::spawn(answer(refusal.clone(), stream));
            }
            Err(e) => {
                tracing::warn!("control accept error: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn answer(refusal: Arc<Refusal>, mut stream: dira_ipc::Stream) {
    let request = control::read_request(&mut stream).await;
    let shutdown = matches!(request, Ok(Request::Shutdown));
    let response = match request {
        Ok(request) => respond(&refusal, request),
        Err(message) => Response::Error { message },
    };
    control::write_response(&mut stream, &response).await;
    if shutdown {
        refusal.shutdown.notify_one();
    }
}

fn respond(refusal: &Refusal, request: Request) -> Response {
    match request {
        Request::Ping => Response::Pong,
        Request::Shutdown => Response::Ok,
        Request::DaemonInfo => Response::DaemonInfo {
            version: env!("CARGO_PKG_VERSION").to_string(),
            schema_version: dira_contract::SCHEMA_VERSION.to_string(),
            pid: std::process::id(),
            uptime_seconds: refusal.started.elapsed().as_secs(),
            http_ingress_error: Some(
                "the hook ingress is not listening while the store is refused".into(),
            ),
            control_channel_warning: None,
            db_path: Some(refusal.config.db_path.display().to_string()),
            storage_warning: Some(refusal.reason()),
            device_key_waiting_since: None,
        },
        Request::IngestRecord { record } => match control::parse_record(record) {
            Ok((record, _)) => keep(refusal, record),
            Err(message) => Response::Error { message },
        },
        Request::IngestHook {
            harness,
            payload,
            observed_at,
        } => match control::parse_hook(&harness, payload) {
            Ok(Some((event, _))) => {
                let at = spool::event_time(observed_at.as_deref());
                let at = crate::heartbeat::fmt_rfc3339(at);
                keep(refusal, Record::new(&harness, at, event))
            }
            Ok(None) => Response::Ok,
            Err(message) => Response::Error { message },
        },
        _ => refusal.refuse(),
    }
}

fn trim_spool(config: &Config) {
    let mut waiting = records::list(&records::dir_for(&config.db_path));
    let dropped = records::trim(&mut waiting, records::MAX_RECORDS);
    if dropped > 0 {
        spool::DROPPED.fetch_add(dropped as u64, std::sync::atomic::Ordering::Relaxed);
    }
    tracing::warn!(
        waiting = waiting.len(),
        dropped,
        "still not capturing into a store: the old one has not been moved"
    );
}

/// Spool a hook for the store that will replace this one.
fn keep(refusal: &Refusal, record: Record) -> Response {
    // A capture probe asks whether events land right now. They do not.
    if dira_core::model::is_probe_session(&record.event.session_id) {
        return refusal.refuse();
    }
    match records::write(&records::dir_for(&refusal.config.db_path), &record) {
        Ok(_) => Response::Ok,
        Err(e) => Response::Error {
            message: format!("could not spool the hook: {e}"),
        },
    }
}
