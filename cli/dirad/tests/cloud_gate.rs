//! Every sender at once, as the daemon runs them, against a cloud that is not
//! the right one, and against a keychain nobody answers (DIRASH-0079,
//! DIRASH-0086).

use dira_contract::routes;
use dira_core::config::{KnowledgeSyncMode, SyncKnobs};
use dira_core::protocol::{Request, Response};
use dira_core::store::ZavetDecisionCapture;
use dira_core::{identity, Config, Store};
use dira_testkit::{block_keychain, keychain_lock, use_mock_keychain, MockCloud, MockResp};
use dirad::state::AppState;
use std::time::{Duration, Instant};

const SENDERS: [&str; 4] = [
    routes::INGEST,
    routes::KNOWLEDGE,
    routes::PRESENCE,
    routes::BILLING_SUMMARY,
];
/// Where a 0.x cloud listens. Nothing may ever go there.
const OLD: [&str; 5] = [
    "/api/v1/ingest",
    "/api/v1/knowledge",
    "/api/v1/presence",
    "/api/v1/billing/summary",
    "/api/v1/devices/claim",
];

/// A linked daemon with a decision to sync, its writer and all four senders
/// running.
async fn daemon(cloud: &MockCloud) -> AppState {
    let store = Store::open_in_memory().await.unwrap();
    identity::bind_device(&store, "01TESTDEVICE", dira_testkit::GENERATION)
        .await
        .unwrap();
    let decision = ZavetDecisionCapture {
        id: "D-0001".into(),
        path: ".zavet/decisions/D-0001.md".into(),
        content_hash: Some("blob1".into()),
        ..Default::default()
    };
    store
        .zavet_upsert_decision("github.com/acme/api", &decision, "sha1", None, None)
        .await
        .unwrap();
    let config = Config {
        cloud_url: Some(cloud.base_url().to_string()),
        sync_debounce_secs: 1,
        sync: SyncKnobs {
            knowledge: KnowledgeSyncMode::Metadata,
        },
        ..Default::default()
    };
    let (state, rx, sync_rx, knowledge_rx) = dirad::build_state(store, config).await.unwrap();
    dirad::supervisor::spawn(state.clone(), rx);
    dirad::sync::spawn(state.clone(), sync_rx);
    dirad::knowledge_sync::spawn(state.clone(), knowledge_rx);
    dirad::heartbeat::spawn(state.clone());
    dirad::billing::spawn(state.clone());
    state
}

async fn prompt(state: &AppState, session: &str) {
    let answer = dirad::control::dispatch(
        state,
        Request::IngestHook {
            harness: "claude".into(),
            payload: serde_json::json!({
                "hook_event_name": "UserPromptSubmit",
                "session_id": session,
                "cwd": "/tmp",
            }),
            observed_at: None,
        },
    )
    .await;
    assert!(matches!(answer, Response::Ok), "{answer:?}");
}

async fn until(what: &str, secs: u64, mut done: impl AsyncFnMut() -> bool) {
    let began = Instant::now();
    while !done().await {
        assert!(began.elapsed() < Duration::from_secs(secs), "{what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn nudge(state: &AppState) {
    let _ = state.sync.trigger.try_send(());
    let _ = state.knowledge_sync.trigger.try_send(());
    state.presence_wake.notify_waiters();
}

fn sent(cloud: &MockCloud, paths: &[&'static str]) -> usize {
    paths.iter().map(|p| cloud.requests(p).len()).sum()
}

/// Sessions and prompts are captured, nothing is sent, and when the right cloud
/// is back everything arrives once.
async fn stays_silent_then_catches_up(wrong: MockResp) {
    let _lock = keychain_lock().await;
    use_mock_keychain();
    let cloud = MockCloud::start(&[&SENDERS[..], &OLD[..]].concat()).await;
    cloud.set_meta(wrong);
    let state = daemon(&cloud).await;
    prompt(&state, "s1").await;
    nudge(&state);
    // Longer than either debounce, so every sender had its turn.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(cloud.meta_reads() >= 4, "every sender looked first");
    assert_eq!(sent(&cloud, &SENDERS), 0);

    cloud.set_meta(dira_testkit::meta(dira_testkit::GENERATION));
    until("the right cloud gets everything", 20, async || {
        nudge(&state);
        SENDERS[..3].iter().all(|p| !cloud.requests(p).is_empty())
    })
    .await;
    assert_eq!(sent(&cloud, &OLD), 0);
    // One batch holds the captured prompt; later ones only what is new.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        state
            .store
            .count_events_after(
                state
                    .store
                    .meta_get(dira_core::sync::META_SYNC_CURSOR)
                    .await
                    .unwrap()
                    .as_deref()
            )
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn no_sender_talks_to_a_0x_cloud() {
    stays_silent_then_catches_up(MockResp::status(404, "Not Found")).await;
}

#[tokio::test]
async fn no_sender_talks_to_another_generation() {
    stays_silent_then_catches_up(dira_testkit::meta("another")).await;
}

/// Issue #270. The runtime here has one thread, so a keychain call made on it
/// would stop the daemon altogether.
#[tokio::test]
async fn a_blocked_keychain_never_delays_capture_and_is_reported() {
    let _lock = keychain_lock().await;
    use_mock_keychain();
    let dialog = block_keychain();
    let cloud = MockCloud::start(&SENDERS).await;
    let state = daemon(&cloud).await;

    for i in 0..20 {
        let began = Instant::now();
        prompt(&state, &format!("s{i}")).await;
        until("the prompt is stored", 2, async || {
            state.store.events_since(None).await.unwrap().len() > i
        })
        .await;
        assert!(
            began.elapsed() < Duration::from_secs(1),
            "prompt {i} waited"
        );
        nudge(&state);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // The daemon says so by itself, and the last recorded health agrees.
    until("dirad reports the wait", 10, async || {
        matches!(
            dirad::control::dispatch(&state, Request::DaemonInfo).await,
            Response::DaemonInfo {
                device_key_waiting_since: Some(_),
                ..
            }
        )
    })
    .await;
    until("sync records why it does nothing", 10, async || {
        nudge(&state);
        state
            .store
            .meta_get(dira_core::sync::META_SYNC_HEALTH)
            .await
            .unwrap()
            .is_some_and(|h| h.contains("waiting_for_key"))
    })
    .await;
    assert_eq!(sent(&cloud, &SENDERS), 0, "nothing can be signed");

    dialog.answer();
    until("sync goes on by itself", 20, async || {
        !cloud.requests(routes::INGEST).is_empty()
    })
    .await;
    match dirad::control::dispatch(&state, Request::DaemonInfo).await {
        Response::DaemonInfo {
            device_key_waiting_since,
            ..
        } => assert_eq!(device_key_waiting_since, None),
        other => panic!("{other:?}"),
    }
}
