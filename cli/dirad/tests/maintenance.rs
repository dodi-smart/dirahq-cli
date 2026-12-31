//! The maintenance sweep's ordering guarantees.
//!
//! Driven through `maintenance_sweep` directly rather than the hourly loop, so
//! these run in milliseconds instead of waiting out `MAINTENANCE_INTERVAL_SECS`.

use dira_core::{Config, Store};
use dirad::state::AppState;

async fn test_state() -> AppState {
    let store = Store::open_in_memory().await.expect("in-memory store");
    let (state, _rx, _sync_rx, _knowledge_rx) = dirad::build_state(store, Config::default())
        .await
        .expect("build_state");
    state
}

/// **The regression.** The checkpoint used to sit behind an early `continue` on
/// `Ok(0)`, so an install younger than the retention window — which has nothing
/// eligible for compaction — never truncated its WAL at all. Reported in the
/// field as a 4 MiB `-wal` beside a 332 KiB database.
#[tokio::test]
async fn the_wal_is_checkpointed_even_when_compaction_deletes_nothing() {
    let state = test_state().await;
    let mut dirty = false;

    // A fresh store: nothing synced, nothing past retention, so `compact`
    // returns 0 — exactly the young-install case.
    let outcome = dirad::maintenance_sweep(&state, 1, &mut dirty).await;

    assert_eq!(outcome.deleted, 0, "nothing should be eligible yet");
    assert!(!outcome.compaction_failed);
    assert!(
        outcome.checkpointed,
        "the WAL checkpoint must run regardless of the compaction outcome"
    );
}

/// VACUUM rewrites the whole file, so it stays gated on there having been
/// deletes since the last one — a young install must not rewrite its database
/// daily for nothing, even on the sweep where the counter lines up.
#[tokio::test]
async fn vacuum_is_skipped_when_nothing_has_been_deleted() {
    let state = test_state().await;
    let mut dirty = false;

    // Sweep 24 is a VACUUM sweep by the cadence, but nothing is dirty.
    let outcome = dirad::maintenance_sweep(&state, 24, &mut dirty).await;

    assert!(!outcome.vacuumed, "a clean database needs no VACUUM");
    assert!(outcome.checkpointed, "the checkpoint still runs");
}

/// Once something *has* been deleted, the next cadence sweep vacuums and clears
/// the flag, so the work happens once rather than every sweep thereafter.
#[tokio::test]
async fn vacuum_runs_once_after_deletes_then_resets() {
    let state = test_state().await;
    let mut dirty = true; // pretend an earlier sweep compacted rows away

    let first = dirad::maintenance_sweep(&state, 24, &mut dirty).await;
    assert!(
        first.vacuumed,
        "a dirty database on a cadence sweep vacuums"
    );
    assert!(!dirty, "and the flag resets");

    let second = dirad::maintenance_sweep(&state, 48, &mut dirty).await;
    assert!(
        !second.vacuumed,
        "with nothing new deleted, the next cadence sweep must not vacuum again"
    );
}

/// Sweeps that are not on the VACUUM cadence never vacuum, dirty or not.
#[tokio::test]
async fn an_off_cadence_sweep_only_checkpoints() {
    let state = test_state().await;
    let mut dirty = true;

    let outcome = dirad::maintenance_sweep(&state, 5, &mut dirty).await;

    assert!(outcome.checkpointed);
    assert!(!outcome.vacuumed);
    assert!(dirty, "the flag survives until a cadence sweep consumes it");
}

/// What the user sees: `dira report --all` and `--project` say the same before
/// and after a real sweep, for overlapping sessions with a meeting across them,
/// all older than retention (DIRASH-0082, issue #216).
#[tokio::test]
async fn a_sweep_changes_no_report_with_overlapping_sessions_and_an_old_meeting() {
    use dira_core::model::{EventKind, RawEvent};
    use dira_core::protocol::{ReportScope, Request, Response};
    use dira_core::store::{DetectionConfidence, MeetingState, NewMeeting};
    use time::{Duration, OffsetDateTime};

    let state = test_state().await;
    let day = dira_core::config::start_of_day(
        OffsetDateTime::now_utc() - Duration::days(30),
        time::UtcOffset::UTC,
    );
    let ten = day + Duration::hours(10);
    // Two people-sized habits at once: prompts alternate between two sessions
    // on two repos, every minute for an hour.
    for i in 0..60 {
        let (session, project) = [("a", "acme/api"), ("b", "acme/web")][i % 2];
        let event = RawEvent {
            id: format!("01{i:04}"),
            at: ten + Duration::minutes(i as i64),
            session_id: session.into(),
            harness: dira_contract::Harness::ClaudeCode,
            kind: EventKind::UserPrompt,
            cwd: None,
            project: Some(project.into()),
            identity_email: None,
            branch: None,
            tool: None,
            label: None,
            activity: None,
            note: None,
            spec: None,
            lineage: Default::default(),
        };
        state.store.append(&event).await.unwrap();
    }
    // It starts inside that hour and outlasts it.
    let meeting = NewMeeting {
        started_at: ten + Duration::minutes(30),
        ended_at: ten + Duration::minutes(90),
        state: MeetingState::Recorded,
        source: dira_contract::MeetingSource::Device,
        confidence: DetectionConfidence::High,
        provider_class: dira_contract::ProviderClass::Zoom,
        evidence: 0,
    };
    let id = state.store.insert_meeting(&meeting).await.unwrap();
    state
        .store
        .assign_meeting(&id, Some("acme/api"))
        .await
        .unwrap();
    state
        .store
        .meta_set(dira_core::sync::META_SYNC_CURSOR, "02")
        .await
        .unwrap();
    state.store.meta_set("meeting_cursor", "100").await.unwrap();

    let ask = |scope| dirad::control::dispatch(&state, Request::Report { scope });
    let mut seen = Vec::new();
    for _ in 0..2 {
        let project = ReportScope::Project {
            project: "acme/api".into(),
        };
        for scope in [ReportScope::All, project] {
            match ask(scope).await {
                Response::Report(r) => seen.push(r),
                other => panic!("{other:?}"),
            }
        }
        if seen.len() == 2 {
            let swept = dirad::maintenance_sweep(&state, 1, &mut false).await;
            assert_eq!(swept.deleted, 60);
        }
    }
    assert_eq!(seen[0].total_human_seconds, 90 * 60, "each minute once");
    assert_eq!((&seen[2], &seen[3]), (&seen[0], &seen[1]));
}

/// A resync can only send what is still here, so the events behind records the
/// cloud could not store outlive the retention time (DIRASH-0079).
#[tokio::test]
async fn events_behind_a_gap_are_not_compacted() {
    use dira_core::sync::gaps::{note, Gap};
    use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime};

    let state = test_state().await;
    let old = OffsetDateTime::now_utc() - Duration::days(30);
    // A day apart: compaction takes whole days.
    for (id, at) in [("01A", old - Duration::days(1)), ("01B", old)] {
        let event = dira_core::model::RawEvent {
            id: id.into(),
            at,
            session_id: id.into(),
            harness: dira_contract::Harness::ClaudeCode,
            kind: dira_core::model::EventKind::UserPrompt,
            cwd: None,
            project: None,
            identity_email: None,
            branch: None,
            tool: None,
            label: None,
            activity: None,
            note: None,
            spec: None,
            lineage: Default::default(),
        };
        state.store.append(&event).await.unwrap();
    }
    let cursor = dira_core::sync::META_SYNC_CURSOR;
    state.store.meta_set(cursor, "02").await.unwrap();
    let gap = Gap {
        at: old.format(&Rfc3339).unwrap(),
        stream: "events".into(),
        position: "0/1".into(),
        batch_id: "b".into(),
        records_missing: 1,
        since: Some(old.format(&Rfc3339).unwrap()),
    };
    let mark = state.store.reset_mark().await.unwrap();
    assert!(note(&state.store, mark, gap).await.unwrap());

    let swept = dirad::maintenance_sweep(&state, 1, &mut false).await;
    assert_eq!(swept.deleted, 1, "only the event from before the gap");
    let closed = dira_core::sync::gaps::close(&state.store, mark, "events", "0/1").await;
    assert!(closed.unwrap());
    let swept = dirad::maintenance_sweep(&state, 1, &mut false).await;
    assert_eq!(swept.deleted, 1);
}
