//! Compaction: what the store keeps of events it no longer holds (DIRASH-0082).
//!
//! The rule is that compaction never changes a report. Human time is
//! de-duplicated across all sessions at once, so it cannot be summed per session
//! or per day and added back up; the human signals themselves are kept. Agent
//! time is per session, so a sum is enough, plus the last event, whose gap to
//! the next one is still open. [`crate::report`] folds both in.

use super::Store;
use crate::accounting::{self, AgentPolicy, AgentSample};
use crate::model::{RawEvent, PROBE_LIKE_PATTERN};
use crate::orchestration::SessionLineage;
use crate::stored_at::StoredAt;
use crate::Error;
use sqlx::sqlite::SqliteRow;
use sqlx::Row;
use std::collections::BTreeMap;
use time::OffsetDateTime;

/// Meta key: every event before this instant was eligible for compaction.
pub(super) const META_COMPACTED_BEFORE: &str = "compacted_before";

/// A compacted human signal: enough to count human time, nothing more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HumanSignal {
    pub at: OffsetDateTime,
    pub session_id: String,
    pub project: Option<String>,
}

/// What is left of one session's compacted events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHistory {
    pub session_id: String,
    /// The first repo the session resolved, `None` if it had none yet.
    pub project: Option<String>,
    /// Agent time over the gaps between compacted events.
    pub agent_seconds: i64,
    /// Whether any compacted event was agent activity. Without any, a session
    /// earns no agent time at all.
    pub had_activity: bool,
    /// The last compacted event: the opener of the session's next gap.
    pub last: AgentSample,
    /// The orchestration evidence of the compacted events.
    pub lineage: SessionLineage,
}

impl SessionHistory {
    fn new(first: &RawEvent) -> Self {
        Self {
            session_id: first.session_id.clone(),
            project: None,
            agent_seconds: 0,
            had_activity: false,
            last: first.agent_sample(),
            lineage: SessionLineage::default(),
        }
    }

    /// Fold in the session's next events, oldest first.
    fn absorb(&mut self, events: &[&RawEvent], policy: AgentPolicy) {
        self.agent_seconds += self.gap_seconds(events, policy);
        for e in events {
            if self.project.is_none() {
                self.project.clone_from(&e.project);
            }
            self.had_activity |= e.kind.is_agent_activity();
            self.lineage.observe(e);
            if e.at >= self.last.at {
                self.last = e.agent_sample();
            }
        }
    }

    /// The agent time `events` add on top of this history, the open gap
    /// included. An event older than the history's last one was replayed late,
    /// into time already counted, and adds nothing.
    fn gap_seconds(&self, events: &[&RawEvent], policy: AgentPolicy) -> i64 {
        let samples: Vec<AgentSample> = std::iter::once(self.last)
            .chain(events.iter().map(|e| e.agent_sample()))
            .filter(|s| s.at >= self.last.at)
            .collect();
        accounting::agent_active_seconds(&samples, policy)
    }
}

/// A session's agent time over its whole life: its compacted history, if it has
/// one, continued by its `live` events. `None` when neither holds any agent
/// activity: such a session earns no agent time, however long it was open.
pub fn agent_seconds(
    history: Option<&SessionHistory>,
    live: &[&RawEvent],
    policy: AgentPolicy,
) -> Option<i64> {
    let active =
        history.is_some_and(|h| h.had_activity) || live.iter().any(|e| e.kind.is_agent_activity());
    active.then(|| match history {
        Some(h) => h.agent_seconds + h.gap_seconds(live, policy),
        None => {
            let samples: Vec<AgentSample> = live.iter().map(|e| e.agent_sample()).collect();
            accounting::agent_active_seconds(&samples, policy)
        }
    })
}

/// Everything compaction kept of the events the log no longer holds.
#[derive(Debug, Clone, Default)]
pub struct Compacted {
    /// Every compacted human signal.
    pub signals: Vec<HumanSignal>,
    /// One per session that has any history.
    pub sessions: Vec<SessionHistory>,
}

impl Store {
    /// Prune raw events that are both **synced** (`id <= cursor`) and **old**
    /// (`at < cutoff`), keeping their human signals and one [`SessionHistory`]
    /// per session. Returns the number of events deleted.
    ///
    /// Crash-safe: the summary and the delete are one transaction. Only whole
    /// UTC days go: the cutoff is aligned down to midnight, and further down to
    /// the day of the oldest unsynced event, so what is compacted is always the
    /// log up to one instant.
    ///
    /// `cursor = None` means nothing is synced yet, so nothing is eligible.
    pub async fn compact(
        &self,
        cursor: Option<&str>,
        cutoff: OffsetDateTime,
        policy: AgentPolicy,
    ) -> Result<u64, Error> {
        let Some(cursor) = cursor else {
            return Ok(0);
        };
        let utc_midnight = |t| crate::config::start_of_day(t, time::UtcOffset::UTC);

        let mut tx = self.pool.begin().await?;

        // Probe rows never sync and are never kept, so they cannot hold a day
        // back.
        let oldest_unsynced: Option<StoredAt> =
            sqlx::query("SELECT MIN(at) AS m FROM events WHERE id > ?1 AND session_id NOT LIKE ?2")
                .bind(cursor)
                .bind(PROBE_LIKE_PATTERN)
                .fetch_one(&mut *tx)
                .await?
                .get("m");
        let mut cutoff = utc_midnight(cutoff);
        if let Some(StoredAt(t)) = oldest_unsynced {
            cutoff = cutoff.min(utc_midnight(t));
        }
        let cutoff_at = StoredAt(cutoff);

        // The probe exclusion matters here more than anywhere else: what is kept
        // is permanent, and no prefix filter reaches it later (DIRASH-0023).
        let rows = sqlx::query(
            "SELECT * FROM events WHERE id <= ?1 AND at < ?2 AND session_id NOT LIKE ?3 \
             ORDER BY at ASC, id ASC",
        )
        .bind(cursor)
        .bind(cutoff_at)
        .bind(PROBE_LIKE_PATTERN)
        .fetch_all(&mut *tx)
        .await?;
        if rows.is_empty() {
            return Ok(0);
        }
        let events: Vec<RawEvent> = rows
            .iter()
            .map(super::row_to_event)
            .collect::<Result<_, _>>()?;

        let mut sessions: BTreeMap<&str, Vec<&RawEvent>> = BTreeMap::new();
        for ev in &events {
            sessions.entry(&ev.session_id).or_default().push(ev);
        }
        sqlx::query(concat!(
            "INSERT INTO human_signals (at, session_id, project) \
             SELECT at, session_id, project FROM events \
             WHERE id <= ?1 AND at < ?2 AND session_id NOT LIKE ?3 AND kind IN ",
            super::human_signal_kinds!(),
            " ORDER BY at ASC, id ASC"
        ))
        .bind(cursor)
        .bind(cutoff_at)
        .bind(PROBE_LIKE_PATTERN)
        .execute(&mut *tx)
        .await?;

        // Delete before writing the histories, so "has events left" below means
        // events that survive this pass.
        let deleted = sqlx::query("DELETE FROM events WHERE id <= ?1 AND at < ?2")
            .bind(cursor)
            .bind(cutoff_at)
            .execute(&mut *tx)
            .await?
            .rows_affected();

        for (session_id, events) in &sessions {
            let known = sqlx::query("SELECT * FROM session_history WHERE session_id = ?1")
                .bind(session_id)
                .fetch_optional(&mut *tx)
                .await?
                .as_ref()
                .map(row_to_history);
            // Never immortalise a session that did nothing (issue #74): a
            // harness launcher's start/end pair, with no events left to come.
            if known.is_none()
                && !events
                    .iter()
                    .any(|e| e.kind.is_human_signal() || e.kind.is_agent_activity())
                && sqlx::query("SELECT 1 FROM events WHERE session_id = ?1 LIMIT 1")
                    .bind(session_id)
                    .fetch_optional(&mut *tx)
                    .await?
                    .is_none()
            {
                continue;
            }
            let mut h = known.unwrap_or_else(|| SessionHistory::new(events[0]));
            h.absorb(events, policy);
            let (spawned, scratch, repo_outside_scratch) = h.lineage.evidence();
            sqlx::query(
                "INSERT OR REPLACE INTO session_history
                    (session_id, project, agent_seconds, had_activity, last_at, last_opens_span,
                     spawned, scratch, repo_outside_scratch)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .bind(session_id)
            .bind(&h.project)
            .bind(h.agent_seconds)
            .bind(h.had_activity)
            .bind(StoredAt(h.last.at))
            .bind(h.last.opens_span)
            .bind(spawned)
            .bind(scratch)
            .bind(repo_outside_scratch)
            .execute(&mut *tx)
            .await?;
        }

        sqlx::query(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = MAX(value, excluded.value)",
        )
        .bind(META_COMPACTED_BEFORE)
        .bind(cutoff_at)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(deleted)
    }

    /// Whether raw events at or after `t` may already be compacted away. A
    /// by-time read of `events` from `t` is complete only when this is false.
    pub async fn compacted_since(&self, t: OffsetDateTime) -> Result<bool, Error> {
        Ok(
            sqlx::query("SELECT 1 FROM meta WHERE key = ?1 AND value > ?2")
                .bind(META_COMPACTED_BEFORE)
                .bind(StoredAt(t))
                .fetch_optional(&self.pool)
                .await?
                .is_some(),
        )
    }

    /// The whole timeline: every live event, and what compaction kept of the
    /// rest. One snapshot, so a sweep that lands in between can neither show an
    /// event twice nor hide it.
    pub async fn timeline(&self) -> Result<(Vec<RawEvent>, Compacted), Error> {
        let mut tx = self.pool.begin().await?;
        let events = sqlx::query(
            "SELECT * FROM events WHERE session_id NOT LIKE ?1 ORDER BY at ASC, id ASC",
        )
        .bind(PROBE_LIKE_PATTERN)
        .fetch_all(&mut *tx)
        .await?;
        // Unordered: the accounting sorts by time itself.
        let signals = sqlx::query("SELECT at, session_id, project FROM human_signals")
            .fetch_all(&mut *tx)
            .await?;
        let sessions = sqlx::query("SELECT * FROM session_history")
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        let events = events
            .iter()
            .map(super::row_to_event)
            .collect::<Result<_, _>>()?;
        let signals = signals
            .iter()
            .map(|r| HumanSignal {
                at: r.get::<StoredAt, _>("at").0,
                session_id: r.get("session_id"),
                project: r.get("project"),
            })
            .collect();
        let sessions = sessions.iter().map(row_to_history).collect();
        Ok((events, Compacted { signals, sessions }))
    }
}

fn row_to_history(r: &SqliteRow) -> SessionHistory {
    let project: Option<String> = r.get("project");
    SessionHistory {
        session_id: r.get("session_id"),
        agent_seconds: r.get("agent_seconds"),
        had_activity: r.get("had_activity"),
        last: AgentSample {
            at: r.get::<StoredAt, _>("last_at").0,
            opens_span: r.get("last_opens_span"),
        },
        lineage: SessionLineage::from_evidence(
            project.clone(),
            r.get("spawned"),
            r.get("scratch"),
            r.get("repo_outside_scratch"),
        ),
        project,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::EventKind;
    use crate::report::{self, Report};
    use crate::sync::meetings::CountedMeeting;
    use proptest::prelude::*;
    use time::macros::datetime;
    use time::Duration;

    const IDLE: Duration = Duration::minutes(5);

    fn ev(id: usize, session: &str, at: OffsetDateTime, kind: EventKind) -> RawEvent {
        RawEvent {
            id: format!("01{id:05}"),
            at,
            session_id: session.into(),
            harness: dira_contract::Harness::ClaudeCode,
            kind,
            cwd: None,
            project: Some("acme/api".into()),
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

    async fn store_with(events: &[RawEvent]) -> Store {
        let store = Store::open_in_memory().await.unwrap();
        for e in events {
            store.append(e).await.unwrap();
        }
        store
    }

    /// `dira report --all` (or `--project`), read back the way the daemon does.
    async fn report(store: &Store, meetings: &[CountedMeeting], only: Option<&str>) -> Report {
        let (events, compacted) = store.timeline().await.unwrap();
        report::build_merged(
            &events,
            &compacted,
            meetings,
            IDLE,
            AgentPolicy::default(),
            only,
        )
    }

    async fn compact(store: &Store, cutoff: OffsetDateTime) -> u64 {
        store
            .compact(Some("02"), cutoff, AgentPolicy::default())
            .await
            .unwrap()
    }

    /// Issue #216, its own example: s1 prompts at 10:00 and 10:02, s2 at 10:01
    /// and 10:03. That is 180 s of one person's time, and compaction used to
    /// turn it into 120 s + 120 s.
    #[tokio::test]
    async fn overlapping_sessions_report_the_same_human_time_after_compaction() {
        use EventKind::{PostTool, PreTool, UserPrompt};
        let t = datetime!(2026-12-01 10:00 UTC);
        let m = Duration::minutes;
        let mut events = vec![
            ev(1, "s1", t, UserPrompt),
            ev(2, "s2", t + m(1), UserPrompt),
            ev(3, "s1", t + m(2), UserPrompt),
            ev(4, "s2", t + m(3), UserPrompt),
            // A tool call that runs across UTC midnight, with prompts on both
            // sides of it, so a day boundary cuts human and agent gaps alike.
            ev(5, "s1", datetime!(2026-12-01 23:58 UTC), UserPrompt),
            ev(6, "s1", datetime!(2026-12-01 23:59 UTC), PreTool),
            ev(7, "s2", datetime!(2026-12-02 00:01 UTC), UserPrompt),
            ev(8, "s1", datetime!(2026-12-02 01:00 UTC), PostTool),
        ];
        events[1].project = Some("acme/web".into());
        let store = store_with(&events).await;
        let before = report(&store, &[], None).await;
        assert_eq!(before.total_human_seconds, 180 + 180);
        assert_eq!(before.session_count, 2);

        // Between the two halves of the tool call, then past everything.
        for (cutoff, deleted) in [
            (datetime!(2026-12-02 12:00 UTC), 6),
            (datetime!(2026-12-05 00:00 UTC), 2),
        ] {
            assert_eq!(compact(&store, cutoff).await, deleted);
            assert_eq!(report(&store, &[], None).await, before);
        }
        assert!(store.events_since(None).await.unwrap().is_empty());
        // Again: nothing left to do, nothing counted twice.
        assert_eq!(compact(&store, datetime!(2026-12-05 00:00 UTC)).await, 0);
        assert_eq!(report(&store, &[], None).await, before);
    }

    /// What decides a session's line can sit on the other side of the cut: its
    /// first repo, and the evidence that it orchestrates (DIRASH-0044).
    #[tokio::test]
    async fn a_sessions_line_is_decided_by_its_whole_life() {
        use EventKind::{PostTool, PreTool, UserPrompt};
        let (d1, d2) = (
            datetime!(2026-12-01 10:00 UTC),
            datetime!(2026-12-02 10:00 UTC),
        );
        let m = Duration::minutes;
        let mut events = vec![
            // Scratch workspace on day one, its first repo on day two.
            ev(1, "orch", d1, UserPrompt),
            ev(2, "orch", d1 + m(1), PreTool),
            ev(3, "orch", d1 + m(2), UserPrompt),
            ev(4, "orch", d2, PostTool),
            // Changes repo on day two.
            ev(5, "mover", d1 + m(20), PreTool),
            ev(6, "mover", d1 + m(22), PostTool),
            ev(7, "mover", d2 + m(20), PreTool),
            ev(8, "mover", d2 + m(22), PostTool),
        ];
        for e in &mut events[..3] {
            e.project = None;
            e.lineage.workspace = Some("0123456789abcdef".into());
        }
        events[6].project = Some("acme/web".into());
        events[7].project = Some("acme/web".into());
        let store = store_with(&events).await;
        let before = report(&store, &[], None).await;
        assert!(
            before.projects.iter().any(|p| p.orchestration),
            "{before:#?}"
        );
        assert!(before
            .projects
            .iter()
            .all(|p| p.project.as_deref() != Some("acme/web")));
        assert_eq!(compact(&store, d2).await, 5);
        assert_eq!(report(&store, &[], None).await, before);
    }

    /// Issue #74: a launcher's start/end pair is not history, and was never a
    /// session to the report either.
    #[tokio::test]
    async fn a_session_that_did_nothing_leaves_no_history() {
        let t = datetime!(2026-12-01 10:00 UTC);
        let store = store_with(&[
            ev(1, "phantom", t, EventKind::SessionStart),
            ev(2, "phantom", t + Duration::SECOND, EventKind::SessionEnd),
            ev(3, "real", t, EventKind::UserPrompt),
        ])
        .await;
        let before = report(&store, &[], None).await;
        assert_eq!(before.session_count, 1);
        assert_eq!(compact(&store, t + Duration::days(2)).await, 3);
        assert_eq!(report(&store, &[], None).await, before);
        let kept = store.timeline().await.unwrap().1.sessions;
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].session_id, "real");
    }

    /// An event replayed late into a day already compacted counts where it
    /// belongs, and compacting it changes nothing either.
    #[tokio::test]
    async fn a_late_event_counts_the_same_before_and_after_its_own_compaction() {
        use EventKind::{PostTool, PreTool, UserPrompt};
        let t = datetime!(2026-12-01 10:00 UTC);
        let m = Duration::minutes;
        let store = store_with(&[
            ev(1, "s", t, UserPrompt),
            ev(2, "s", t + m(1), PreTool),
            ev(3, "s", t + m(4), PostTool),
            ev(4, "s", t + m(8), UserPrompt),
        ])
        .await;
        let cutoff = t + Duration::days(3);
        assert_eq!(compact(&store, cutoff).await, 4);
        assert_eq!(report(&store, &[], None).await.total_human_seconds, 0);
        for late in [
            ev(5, "s", t + m(4), UserPrompt),
            ev(6, "s", t + m(5), PreTool),
        ] {
            store.append(&late).await.unwrap();
        }
        let before = report(&store, &[], None).await;
        assert_eq!(
            before.total_human_seconds, 480,
            "it bridges the two prompts"
        );
        assert_eq!(compact(&store, cutoff).await, 2);
        assert_eq!(report(&store, &[], None).await, before);
    }

    #[tokio::test]
    async fn only_whole_synced_days_are_compacted() {
        let d = datetime!(2026-12-01 00:00 UTC);
        let h = Duration::hours;
        let prompt = |id, at| ev(id, "s", at, EventKind::UserPrompt);
        let store = store_with(&[
            prompt(1, d + h(1)),
            prompt(2, d + h(25)),
            // Synced later than the rest: holds its own day and all after it.
            prompt(9, d + h(30)),
            prompt(3, d + h(49)),
        ])
        .await;
        let policy = AgentPolicy::default();
        let left = || async { store.events_since(None).await.unwrap().len() };
        let late = d + Duration::days(9);
        assert_eq!(store.compact(None, late, policy).await.unwrap(), 0);
        // A cutoff inside the first day compacts none of it.
        assert_eq!(compact(&store, d + h(12)).await, 0);
        assert!(!store.compacted_since(d).await.unwrap());

        let synced = Some("0100005");
        assert_eq!(store.compact(synced, late, policy).await.unwrap(), 1);
        assert_eq!(left().await, 3);
        assert!(store.compacted_since(d + h(23)).await.unwrap());
        assert!(!store.compacted_since(d + h(24)).await.unwrap());

        assert_eq!(compact(&store, late).await, 3);
        assert_eq!(left().await, 0);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(96))]

        /// Compaction is invisible to `dira report --all` and `--project`, for
        /// any interleaving of sessions, projects, lineage and meetings, and
        /// any sequence of sweeps. Events keep arriving between sweeps, in
        /// order or late, and sync may lag behind them.
        #[test]
        fn compaction_never_changes_a_report(
            steps in proptest::collection::vec(
                (0i64..5_400_000, 0usize..4, 0usize..11, 0usize..4, 0usize..6), 1..90),
            sweeps in proptest::collection::vec((0i64..6, 0usize..100, 1usize..40), 1..5),
            late in any::<bool>(),
            meetings in proptest::collection::vec((0i64..200_000, 1i64..7_200, 0usize..3), 0..4),
        ) {
            use EventKind::*;
            let start = datetime!(2026-12-01 20:00 UTC);
            let mut at = start;
            let events: Vec<RawEvent> = steps
                .iter()
                .enumerate()
                .map(|(i, (gap_ms, session, kind, project, lineage))| {
                    // Most gaps are short, as in real sessions; some are long.
                    let ms = if gap_ms % 5 == 0 { *gap_ms } else { gap_ms % 400_000 };
                    at += Duration::milliseconds(ms);
                    let kind = [
                        UserPrompt, UserPrompt, PermissionDecision, PreTool, PreTool, PostTool,
                        Stop, SubagentStart, SessionStart, SessionEnd, ManualTick,
                    ][*kind];
                    let mut e = ev(i, ["a", "b", "c", "d"][*session], at, kind);
                    e.project = [None, Some("acme/api"), Some("acme/web"), Some("acme/web")]
                        [*project].map(str::to_string);
                    match lineage {
                        0 => e.lineage.workspace = Some("0123456789abcdef".into()),
                        1 if *session == 0 => e.lineage.spawned = Some("local_x".into()),
                        2 if *session == 1 => e.cwd = Some("/home/me/api".into()),
                        _ => {}
                    }
                    e
                })
                .collect();
            let meetings: Vec<CountedMeeting> = meetings
                .iter()
                .enumerate()
                .map(|(i, (from, len, project))| CountedMeeting {
                    id: format!("m{i}"),
                    started_at: start + Duration::seconds(*from),
                    ended_at: start + Duration::seconds(from + len),
                    project: [None, Some("acme/api"), Some("acme/web")][*project]
                        .map(str::to_string),
                })
                .collect();
            let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
            let mut waiting = events.clone();
            if late {
                waiting.reverse();
            }
            rt.block_on(async {
                let store = store_with(&[]).await;
                for (day, synced, arriving) in sweeps {
                    for e in waiting.drain(..arriving.min(waiting.len())) {
                        store.append(&e).await.unwrap();
                    }
                    let all = report(&store, &meetings, None).await;
                    let api = report(&store, &meetings, Some("acme/api")).await;
                    store
                        .compact(
                            Some(&format!("01{synced:05}")),
                            start + Duration::days(day),
                            AgentPolicy::default(),
                        )
                        .await
                        .unwrap();
                    prop_assert_eq!(&report(&store, &meetings, None).await, &all);
                    prop_assert_eq!(&report(&store, &meetings, Some("acme/api")).await, &api);
                }
                Ok(())
            })?;
        }
    }
}
