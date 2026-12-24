//! Queue and send the anonymous analytics (DIRASH-0097).
//!
//! `dira` counts a command and hands it over; this appends it to the queue and
//! sends the queue a few times a day. Nothing here waits for a person, retries
//! for long or grows without bound, and none of it touches the device link: it
//! has its own HTTP client, so it never shares a connection with a signed
//! request, and it is the one sender that does not go through
//! [`crate::cloud::Gate`].

use crate::jitter::jittered;
use crate::state::AppState;
use dira_contract::analytics::{AnalyticsAck, AnalyticsKind, AnalyticsRequest, MAX_EVENTS};
use dira_contract::routes;
use dira_core::analytics::{self, Off};
use dira_core::Config;
use std::time::Duration;

/// Before the first send after a start. Spread by half either way.
const FIRST: Duration = Duration::from_secs(20 * 60);
/// Between two sends. Spread by half either way, so that when an install sends
/// says nothing about when it syncs.
const INTERVAL: Duration = Duration::from_secs(6 * 3600);
const SPREAD: f64 = 0.5;
/// How often one page of events is tried before it is dropped.
const MAX_TRIES: u32 = 3;
/// Events from before this many days are dropped, whatever happened to them.
const MAX_AGE_DAYS: i64 = 7;
const TIMEOUT: Duration = Duration::from_secs(10);

/// The configuration as it is now, so that an opt-out needs no restart. One that
/// cannot be read counts as an opt-out.
fn live() -> Result<Config, Off> {
    let config = Config::load().map_err(|_| Off::Config)?;
    match analytics::off(&config) {
        Some(off) => Err(off),
        None => Ok(config),
    }
}

/// Queue one event, or forget everything when analytics are off.
pub(crate) async fn count(state: &AppState, event: &AnalyticsKind) {
    count_with(state, event, live().err()).await;
}

async fn count_with(state: &AppState, event: &AnalyticsKind, off: Option<Off>) {
    let done = match off {
        Some(_) => state.store.analytics_forget().await,
        None => state.store.analytics_push(event).await,
    };
    if let Err(e) = done {
        tracing::debug!("analytics: {e}");
    }
}

pub(crate) async fn forget(state: &AppState) {
    if let Err(e) = state.store.analytics_forget().await {
        tracing::debug!("analytics: {e}");
    }
}

/// The two waits. A debug build under test names one number of seconds for both.
fn waits() -> (Duration, Duration) {
    #[cfg(debug_assertions)]
    if let Some(s) = dira_core::env::non_blank("DIRA_TEST_ANALYTICS").and_then(|v| v.parse().ok()) {
        return (Duration::from_secs(s), Duration::from_secs(s));
    }
    (jittered(FIRST, SPREAD), jittered(INTERVAL, SPREAD))
}

pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        // An opt-out made while the daemon was down.
        if live().is_err() {
            forget(&state).await;
        }
        let mut wait = waits().0;
        let mut tries = Tries::default();
        loop {
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = state.shutdown.notified() => return,
            }
            flush(&state, &mut tries, &live).await;
            wait = waits().1;
        }
    });
}

/// How often the page that starts at `head` was tried.
#[derive(Default)]
struct Tries {
    head: u32,
    n: u32,
}

#[derive(Debug, PartialEq)]
enum Sent {
    /// Counted, or refused for good. Either way it is not sent again.
    Done,
    Again,
}

/// Send what is queued. `allowed` is asked before every request.
async fn flush(
    state: &AppState,
    tries: &mut Tries,
    allowed: &(dyn Fn() -> Result<Config, Off> + Sync),
) {
    let _ = state.store.analytics_drop_older_than(MAX_AGE_DAYS).await;
    loop {
        let Ok(config) = allowed() else {
            return forget(state).await;
        };
        let Some(base) = config.cloud_url.as_deref() else {
            return;
        };
        let events = state.store.analytics_peek(MAX_EVENTS).await;
        let (Ok(events), Ok(install_id)) = (events, state.store.analytics_install_id().await)
        else {
            return;
        };
        let (Some(first), Some(last)) = (events.first(), events.last()) else {
            return;
        };
        let (first, last) = (first.id, last.id);
        let request = AnalyticsRequest {
            schema_version: dira_contract::SCHEMA_VERSION.to_string(),
            install_id,
            client: analytics::client(),
            events,
        };
        if post(base, &request).await == Sent::Again {
            if tries.head != first {
                *tries = Tries { head: first, n: 0 };
            }
            tries.n += 1;
            if tries.n < MAX_TRIES {
                return;
            }
        }
        if state.store.analytics_drop_through(last).await.is_err() {
            return;
        }
    }
}

async fn post(base: &str, request: &AnalyticsRequest) -> Sent {
    // A client for this request alone: nothing on the connection says that a
    // signed request came from here too. No redirect can take it elsewhere.
    let client = dira_core::httpclient::builder()
        .timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build();
    let Ok(client) = client else {
        return Sent::Again;
    };
    let url = format!("{}{}", base.trim_end_matches('/'), routes::ANALYTICS);
    let Ok(resp) = client.post(url).json(request).send().await else {
        return Sent::Again;
    };
    let status = resp.status();
    if status.is_success() {
        return match resp.json::<AnalyticsAck>().await {
            Ok(_) => Sent::Done,
            Err(_) => Sent::Again,
        };
    }
    if status.is_server_error() || status.as_u16() == 429 {
        return Sent::Again;
    }
    Sent::Done
}

#[cfg(test)]
mod tests {
    use super::*;
    use dira_contract::analytics::{AnalyticsCommand, AnalyticsOutcome};
    use dira_testkit::{MockCloud, MockResp};

    const ACK: &str = r#"{"received":1}"#;

    fn ran() -> AnalyticsKind {
        AnalyticsKind::Command {
            command: AnalyticsCommand::Status,
            outcome: AnalyticsOutcome::Ok,
            duration_ms: 12,
        }
    }

    async fn setup(events: usize) -> (AppState, MockCloud) {
        let cloud = MockCloud::start(&[routes::ANALYTICS]).await;
        let config = Config {
            cloud_url: Some(cloud.base_url().to_string()),
            ..Config::default()
        };
        let store = dira_core::Store::open_in_memory().await.unwrap();
        let (state, ..) = crate::build_state(store, config).await.unwrap();
        for _ in 0..events {
            count_with(&state, &ran(), None).await;
        }
        (state, cloud)
    }

    async fn send(state: &AppState, tries: &mut Tries) {
        let config = state.config.clone();
        flush(state, tries, &move || Ok(config.clone())).await;
    }

    async fn queued(state: &AppState) -> usize {
        state.store.analytics_peek(1000).await.unwrap().len()
    }

    #[tokio::test]
    async fn the_queue_is_sent_in_pages_and_emptied() {
        let (state, cloud) = setup(MAX_EVENTS + 5).await;
        for _ in 0..2 {
            cloud.push(routes::ANALYTICS, MockResp::ok(ACK));
        }
        send(&state, &mut Tries::default()).await;
        let sent: Vec<AnalyticsRequest> = cloud
            .requests(routes::ANALYTICS)
            .iter()
            .map(|b| serde_json::from_str(b).unwrap())
            .collect();
        assert_eq!(
            sent.iter().map(|r| r.events.len()).collect::<Vec<_>>(),
            [MAX_EVENTS, 5]
        );
        assert_eq!(sent[0].install_id, sent[1].install_id);
        assert_eq!(queued(&state).await, 0);
    }

    /// A linked device sends the same anonymous request as an unlinked one: no
    /// id, key or generation of the device in it.
    #[tokio::test]
    async fn an_analytics_request_names_nothing_of_the_device() {
        let (state, cloud) = setup(1).await;
        dira_core::identity::bind_device(&state.store, "DEVICE-7", "GENERATION-7")
            .await
            .unwrap();
        state
            .store
            .meta_set(dira_core::identity::META_PUBKEY, "PUBKEY-7")
            .await
            .unwrap();
        cloud.push(routes::ANALYTICS, MockResp::ok(ACK));
        send(&state, &mut Tries::default()).await;
        let body = &cloud.requests(routes::ANALYTICS)[0];
        for secret in ["DEVICE-7", "GENERATION-7", "PUBKEY-7"] {
            assert!(!body.contains(secret), "{body}");
        }
        assert_eq!(cloud.meta_reads(), 0, "it does not go through the gate");
    }

    #[tokio::test]
    async fn a_failing_cloud_gets_three_tries_and_then_the_events_are_dropped() {
        let (state, cloud) = setup(2).await;
        // The last one is a sign-in page: a 200 that acknowledges nothing.
        for resp in [
            MockResp::status(503, ""),
            MockResp::status(429, ""),
            MockResp::ok("<html>"),
        ] {
            cloud.push(routes::ANALYTICS, resp);
        }
        let mut tries = Tries::default();
        send(&state, &mut tries).await;
        assert_eq!(queued(&state).await, 2);
        send(&state, &mut tries).await;
        assert_eq!(queued(&state).await, 2);
        send(&state, &mut tries).await;
        assert_eq!(queued(&state).await, 0, "dropped, not retried forever");
        let sent = cloud.requests(routes::ANALYTICS);
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0], sent[2], "the same events under the same ids");
    }

    #[tokio::test]
    async fn an_event_the_cloud_refuses_is_dropped_at_once() {
        // A redirect that was followed would arrive a second time.
        for status in [400, 404, 413, 307] {
            let (state, cloud) = setup(1).await;
            cloud.push(
                routes::ANALYTICS,
                MockResp::status(status, "").with_header("location", routes::ANALYTICS),
            );
            send(&state, &mut Tries::default()).await;
            assert_eq!(queued(&state).await, 0, "{status}");
            assert_eq!(cloud.requests(routes::ANALYTICS).len(), 1, "{status}");
        }
    }

    /// Whatever turns analytics off: nothing is queued, what was queued goes, and
    /// nothing is sent.
    #[tokio::test]
    async fn an_opt_out_queues_nothing_and_sends_nothing() {
        for off in [
            Off::Config,
            Off::Env,
            Off::DoNotTrack,
            Off::Runner,
            Off::DevBuild,
        ] {
            let (state, cloud) = setup(3).await;
            let id = state.store.analytics_install_id().await.unwrap();
            count_with(&state, &ran(), Some(off)).await;
            assert_eq!(queued(&state).await, 0, "{off:?}");

            count_with(&state, &ran(), None).await;
            flush(&state, &mut Tries::default(), &|| Err(off)).await;
            assert_eq!(queued(&state).await, 0, "{off:?}");
            assert!(cloud.requests(routes::ANALYTICS).is_empty(), "{off:?}");
            assert_ne!(state.store.analytics_install_id().await.unwrap(), id);
        }
    }

    #[tokio::test]
    async fn without_a_cloud_url_nothing_is_sent() {
        let (state, cloud) = setup(1).await;
        flush(&state, &mut Tries::default(), &|| {
            Ok(Config {
                cloud_url: None,
                ..Config::default()
            })
        })
        .await;
        assert!(cloud.requests(routes::ANALYTICS).is_empty());
    }
}
