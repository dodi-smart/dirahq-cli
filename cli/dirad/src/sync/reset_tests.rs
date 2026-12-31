//! A sync reset that lands while a request is on its way (DIRASH-0105): what the
//! flush learns from the answer belongs to before the reset and must not count.

use super::tests::{merged, payload_of, seed_token_rows, state_with_ended_and_live_sessions};
use super::*;
use dira_core::protocol::Request;
use dira_testkit::{MockCloud, MockResp};

const INGEST: &str = routes::INGEST;

/// A device whose first `CHUNK_TOKENS + 1` usage rows and two sessions are on the
/// cloud, with new activity waiting. Returns what the cloud holds.
async fn synced_with_more_to_send(
    cloud: &MockCloud,
    key: &DeviceKey,
) -> (AppState, (u64, u64, usize, usize)) {
    let state = state_with_ended_and_live_sessions(cloud).await;
    seed_token_rows(&state, dira_core::sync::CHUNK_TOKENS + 1).await;
    flush(&state, key, &state.http).await.expect("first sync");
    let held = merged(&cloud.requests(INGEST));
    assert!(held.0 > 0 && held.1 > 0 && held.2 > dira_core::sync::CHUNK_TOKENS);
    let turn = dira_core::tokens::TokenTurn {
        request_id: None,
        id: "new-turn".into(),
        at: "2026-06-15T12:52:19Z".into(),
        model: "claude-opus-4-8".into(),
        input: 1,
        output: 1,
        cache_read: 0,
        cache_create: 0,
        cache_create_1h: 0,
        cwd: None,
    };
    let store = &state.store;
    store.upsert_token_usage(&turn, "s1", None).await.unwrap();
    (state, (held.0, held.1, held.2 + 1, held.3))
}

/// Flush, and run `meanwhile` while the cloud has the first request and has not
/// answered it.
async fn flush_while<F: std::future::Future>(
    cloud: &MockCloud,
    state: &AppState,
    key: &DeviceKey,
    meanwhile: F,
) -> Result<FlushOutcome, SyncError> {
    let request = cloud.hold_next(INGEST);
    let (out, ()) = tokio::join!(flush(state, key, &state.http), async {
        request.arrived().await;
        meanwhile.await;
        request.answer();
    });
    out
}

async fn meta(state: &AppState, key: &str) -> String {
    let value = state.store.meta_get(key).await.unwrap();
    value.unwrap_or_default()
}

async fn resync(state: &AppState, from: Option<String>) {
    let answer = crate::control::dispatch(state, Request::ResyncCursor { from }).await;
    assert!(
        matches!(answer, dira_core::protocol::Response::ResyncQueued { .. }),
        "{answer:?}"
    );
}

#[tokio::test]
async fn a_resync_during_a_flush_sends_everything_again() {
    let cloud = MockCloud::start(&[INGEST]).await;
    let key = DeviceKey::generate();
    let (state, all) = synced_with_more_to_send(&cloud, &key).await;

    flush_while(&cloud, &state, &key, resync(&state, None))
        .await
        .expect("a reset is no failure");
    assert_eq!(meta(&state, META_TOKEN_CURSOR).await, "", "still rewound");
    assert_eq!(meta(&state, META_SYNC_CURSOR).await, "", "still rewound");

    let before = cloud.requests(INGEST).len();
    flush(&state, &key, &state.http).await.expect("the resync");
    let sent = cloud.requests(INGEST);
    assert_eq!(merged(&sent[before..]), all, "the resync sends it all");
    assert_eq!(merged(&sent), all, "and counts nothing twice");
}

/// `--from` moves the event cursor only, and is lost the same way.
#[tokio::test]
async fn a_targeted_resync_during_a_flush_keeps_its_place() {
    let cloud = MockCloud::start(&[INGEST]).await;
    let key = DeviceKey::generate();
    let (state, _) = synced_with_more_to_send(&cloud, &key).await;
    let more = super::tests::test_event("later", time::OffsetDateTime::now_utc());
    state.store.append(&more).await.unwrap();

    let from = "0000000005".to_string();
    flush_while(&cloud, &state, &key, resync(&state, Some(from.clone())))
        .await
        .expect("a reset is no failure");
    assert_eq!(meta(&state, META_SYNC_CURSOR).await, from);
}

/// `dira login` and `dira device link` run in their own process, so the daemon
/// learns of them from the store only.
#[tokio::test]
async fn a_relink_during_a_flush_sends_everything_to_the_new_cloud() {
    let cloud = MockCloud::start(&[INGEST]).await;
    let key = DeviceKey::generate();
    let (state, all) = synced_with_more_to_send(&cloud, &key).await;

    let relink = async {
        cloud.set_meta(dira_testkit::meta("g2"));
        dira_core::identity::bind_device(&state.store, "01OTHERDEVICE", "g2")
            .await
            .unwrap();
    };
    flush_while(&cloud, &state, &key, relink)
        .await
        .expect("a reset is no failure");
    assert_eq!(meta(&state, META_TOKEN_CURSOR).await, "", "still rewound");
    let chain = crate::chain::Chain::load(&state.store).await;
    assert_eq!(
        (chain.epoch, chain.seq, chain.prev_hash.as_str()),
        (1, 0, ""),
        "the new chain starts at its beginning"
    );

    let before = cloud.requests(INGEST).len();
    flush(&state, &key, &state.http)
        .await
        .expect("the new link");
    let sent = cloud.requests(INGEST).split_off(before);
    assert_eq!(merged(&sent), all, "the new cloud gets it all");
    for (i, body) in sent.iter().enumerate() {
        let envelope: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(envelope["generation"], "g2");
        assert_eq!(envelope["deviceId"], "01OTHERDEVICE");
        let batch = payload_of(body);
        assert_eq!(
            (&batch["chainEpoch"], &batch["seq"]),
            (&1.into(), &i.into())
        );
    }
}

/// What was wiped is not sent on, and what comes after it is not skipped.
#[tokio::test]
async fn a_nuke_during_a_flush_stops_it_and_starts_clean() {
    let cloud = MockCloud::start(&[INGEST]).await;
    let key = DeviceKey::generate();
    let state = state_with_ended_and_live_sessions(&cloud).await;
    seed_token_rows(&state, dira_core::sync::CHUNK_TOKENS + 1).await;

    let nuke = async {
        crate::control::dispatch(&state, Request::Nuke).await;
    };
    flush_while(&cloud, &state, &key, nuke)
        .await
        .expect("a reset is no failure");
    assert_eq!(
        cloud.requests(INGEST).len(),
        1,
        "the second chunk was wiped"
    );
    assert_eq!(meta(&state, META_TOKEN_CURSOR).await, "");
    let chain = crate::chain::Chain::load(&state.store).await;
    assert_eq!((chain.epoch, chain.seq), (1, 0));
    assert!(
        !state.store.has_pending_day_rollups().await.unwrap(),
        "no day is reported from the wiped events"
    );

    seed_token_rows(&state, 1).await;
    flush(&state, &key, &state.http)
        .await
        .expect("new activity");
    let last = payload_of(cloud.requests(INGEST).last().unwrap());
    assert_eq!(last["tokenUsage"].as_array().unwrap().len(), 1);
    assert_eq!((&last["chainEpoch"], &last["seq"]), (&1.into(), &0.into()));
}

/// The knowledge task sees the cloud's new data epoch first, while the event sync
/// waits for an answer from before it.
#[tokio::test]
async fn an_epoch_change_seen_by_the_other_task_sends_everything_again() {
    let cloud = MockCloud::start(&[INGEST]).await;
    let key = DeviceKey::generate();
    let (state, all) = synced_with_more_to_send(&cloud, &key).await;
    let last_epoch = dira_core::sync::META_LAST_EPOCH;
    state.store.meta_set(last_epoch, "e1").await.unwrap();

    let notice = async {
        let link = state.cloud.open(&state).await.unwrap().unwrap();
        assert!(note_data_epoch(&state, &link, "e2").await.unwrap());
    };
    flush_while(&cloud, &state, &key, notice)
        .await
        .expect("a reset is no failure");
    assert_eq!(meta(&state, META_TOKEN_CURSOR).await, "");
    let chain = crate::chain::Chain::load(&state.store).await;
    assert_eq!((chain.epoch, chain.seq), (1, 0));

    let before = cloud.requests(INGEST).len();
    flush(&state, &key, &state.http).await.expect("again");
    assert_eq!(merged(&cloud.requests(INGEST)[before..]), all);
}

/// The answer that would set a chunk aside, or note a gap, comes after a resync
/// cleared both lists: neither may come back, and the cursor stays where it is.
#[tokio::test]
async fn a_refusal_or_a_gap_from_before_a_resync_is_not_kept() {
    let refused = || MockResp::status(422, r#"{"error":"bad_batch"}"#);
    let short = || MockResp::ok(r#"{"batchId":"$BATCH","recordsMissing":1}"#);
    for (answer, times) in [
        (
            &refused as &dyn Fn() -> MockResp,
            crate::quarantine::THRESHOLD,
        ),
        (&short, cloud::GAP_ATTEMPTS),
    ] {
        let cloud = MockCloud::start(&[INGEST]).await;
        let key = DeviceKey::generate();
        let state = state_with_ended_and_live_sessions(&cloud).await;
        for _ in 1..times {
            cloud.push(INGEST, answer());
            flush(&state, &key, &state.http).await.unwrap_err();
        }
        cloud.push(INGEST, answer());
        flush_while(&cloud, &state, &key, resync(&state, None))
            .await
            .expect("a reset is no failure");
        assert!(crate::quarantine::entries(&state.store).await.is_empty());
        assert!(dira_core::sync::gaps::load(&state.store).await.is_empty());
        assert_eq!(meta(&state, META_SYNC_CURSOR).await, "");
    }
}

/// Nothing else wakes the sync task after a relink in another process.
#[tokio::test]
async fn a_flush_cut_short_by_a_reset_asks_for_the_next_one() {
    let cloud = MockCloud::start(&[INGEST]).await;
    let key = DeviceKey::generate();
    let store = dira_core::Store::open_in_memory().await.unwrap();
    dira_core::identity::bind_device(&store, "01TESTDEVICE", dira_testkit::GENERATION)
        .await
        .unwrap();
    let event = super::tests::test_event("s1", time::OffsetDateTime::now_utc());
    store.append(&event).await.unwrap();
    let config = dira_core::Config {
        cloud_url: Some(cloud.base_url().to_string()),
        ..Default::default()
    };
    let (state, _rx, mut sync_rx, _knowledge_rx) = crate::build_state(store, config).await.unwrap();
    while sync_rx.try_recv().is_ok() {}
    let relink = async {
        dira_core::identity::bind_device(&state.store, "01OTHERDEVICE", dira_testkit::GENERATION)
            .await
            .unwrap();
    };
    let out = flush_while(&cloud, &state, &key, relink).await.unwrap();
    assert!(matches!(out, FlushOutcome::Reset), "{out:?}");
    assert!(sync_rx.try_recv().is_ok(), "another flush is asked for");
}

/// The re-sent work is clipped around the meetings, so they are owed again too.
#[tokio::test]
async fn a_resync_during_a_restatement_sends_the_meeting_again() {
    use dira_core::store::{DetectionConfidence, MeetingState, NewMeeting};
    let cloud = MockCloud::start(&[INGEST]).await;
    let key = DeviceKey::generate();
    let state = state_with_ended_and_live_sessions(&cloud).await;
    let ended_at = time::OffsetDateTime::now_utc() - time::Duration::days(1);
    let meeting = NewMeeting {
        started_at: ended_at - time::Duration::minutes(30),
        ended_at,
        state: MeetingState::Recorded,
        source: dira_contract::MeetingSource::Device,
        confidence: DetectionConfidence::High,
        provider_class: dira_contract::ProviderClass::Zoom,
        evidence: 0,
    };
    state.store.insert_meeting(&meeting).await.unwrap();

    let link = state.cloud.open(&state).await.unwrap().unwrap();
    let request = cloud.hold_next(INGEST);
    let (out, ()) = tokio::join!(
        crate::meeting_sync::step(&state, &key, &state.http, &link),
        async {
            request.arrived().await;
            resync(&state, None).await;
            request.answer();
        }
    );
    assert!(matches!(out, Err(SyncError::Reset)), "{out:?}");
    assert_eq!(crate::meeting_sync::pending(&state).await, 1);

    let link = state.cloud.open(&state).await.unwrap().unwrap();
    let sent = crate::meeting_sync::step(&state, &key, &state.http, &link).await;
    assert_eq!(sent.unwrap(), 1);
    assert_eq!(crate::meeting_sync::pending(&state).await, 0);
}
