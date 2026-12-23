//! Local reporting — computed on demand from the event log. Human time is
//! de-duplicated and idle-trimmed via [`crate::accounting`]; agent wall-clock is
//! summed freely per session (it is evidence, never a billing base).

use crate::accounting;
use crate::model::RawEvent;
use crate::store::{self, Compacted, SessionHistory};
use std::collections::{BTreeMap, HashMap, HashSet};
use time::Duration;

/// Per-project rollup line.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProjectReport {
    pub project: Option<String>,
    pub human_seconds: i64,
    pub agent_wall_seconds: i64,
    /// The repo-less work of orchestrating sessions — coordination that no
    /// single repo describes, kept apart from genuinely unresolved work
    /// (DIRASH-0041). Only ever set on a `project: None` line.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub orchestration: bool,
    /// Meeting time (DIRASH-0063): a detected or confirmed meeting's seconds,
    /// filed under its project. Agent time is never on a meeting line.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub meeting: bool,
}

/// A report line's key: the project, and whether a repo-less line is the
/// orchestration bucket.
type LineKey = (Option<String>, bool);

/// A computed report over a slice of events.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Report {
    pub projects: Vec<ProjectReport>,
    pub total_human_seconds: i64,
    pub total_agent_seconds: i64,
    pub session_count: usize,
}

/// Build a report from events, de-duplicating human time across all sessions.
///
/// `idle` governs human time; `agent` governs agent wall-clock. They are separate
/// because a gap that means "the human walked away" means "the agent is running a
/// build" — see [`accounting::AgentPolicy`].
pub fn build(events: &[RawEvent], idle: Duration, agent: accounting::AgentPolicy) -> Report {
    build_with_meetings(events, &[], idle, agent)
}

/// [`build`], with the counted (recorded or confirmed) meetings overlaid on the
/// de-duplicated human time (`accounting::overlay`, `MeetingWins`): every
/// second is either work on its project line or meeting time on a meeting line,
/// never both. Agent time is untouched. With no meetings, this is [`build`].
pub fn build_with_meetings(
    events: &[RawEvent],
    meetings: &[crate::sync::meetings::CountedMeeting],
    idle: Duration,
    agent: accounting::AgentPolicy,
) -> Report {
    build_merged(events, &Compacted::default(), meetings, idle, agent, None)
}

/// The report over the live events plus what compaction kept of the older ones.
///
/// Compaction is invisible here: for any log, the report before a sweep equals
/// the report after it. Human time is computed over every signal at once, live
/// and compacted. Agent time continues each session from where its history
/// stopped, and a session's first repo and orchestrator verdict come from its
/// whole life, not from the part still in the log.
///
/// `compacted` belongs to the unbounded report only. A window like `--week`
/// passes none: retention never reaches into one (`Config::retention`).
///
/// `only` keeps one project's lines and counts the sessions that contributed to
/// them. Its time is still de-duplicated against every other project's, so
/// the figures are the project's lines in the full report.
pub fn build_merged(
    events: &[RawEvent],
    compacted: &Compacted,
    meetings: &[crate::sync::meetings::CountedMeeting],
    idle: Duration,
    agent: accounting::AgentPolicy,
    only: Option<&str>,
) -> Report {
    let wanted = |project: &Option<String>| only.is_none() || project.as_deref() == only;
    let histories: HashMap<&str, &SessionHistory> = compacted
        .sessions
        .iter()
        .map(|h| (h.session_id.as_str(), h))
        .collect();
    // Sessions whose lineage makes them orchestrators — the same rule the
    // rollup and the live registry fold. Their repo-less time is the
    // orchestration bucket, not "unresolved".
    let mut lineages: HashMap<&str, crate::orchestration::SessionLineage> = histories
        .iter()
        .map(|(s, h)| (*s, h.lineage.clone()))
        .collect();
    for e in events {
        lineages
            .entry(e.session_id.as_str())
            .or_default()
            .observe(e);
    }
    let orchestrators: HashSet<&str> = lineages
        .into_iter()
        .filter_map(|(s, l)| l.orchestrator.then_some(s))
        .collect();
    let key = |project: &Option<String>, session: &str| -> LineKey {
        (
            project.clone(),
            project.is_none() && orchestrators.contains(session),
        )
    };

    // --- human time: dedup across the whole concurrent set ---
    // Keyed per opening signal exactly as `per_project_seconds` would, with
    // the orchestration flag riding along on repo-less signals.
    let live = events.iter().filter(|e| e.kind.is_human_signal());
    let signals: Vec<(time::OffsetDateTime, LineKey)> = compacted
        .signals
        .iter()
        .map(|s| (s.at, key(&s.project, &s.session_id)))
        .chain(live.clone().map(|e| (e.at, key(&e.project, &e.session_id))))
        .collect();
    let mut meeting_by_project: BTreeMap<Option<String>, i64> = BTreeMap::new();
    let human_by_project = if meetings.is_empty() {
        accounting::per_key_seconds(&signals, idle)
    } else {
        // The same total order as the sync producer, keyed by position, so the
        // report and the wire give an overlap to the same meeting.
        let mut ordered: Vec<&crate::sync::meetings::CountedMeeting> = meetings.iter().collect();
        ordered.sort_by(|a, b| (a.started_at, &a.id).cmp(&(b.started_at, &b.id)));
        let spans: Vec<accounting::MeetingSpan<usize>> = ordered
            .iter()
            .enumerate()
            .map(|(k, m)| accounting::MeetingSpan {
                start: m.started_at,
                end: m.ended_at,
                key: k,
            })
            .collect();
        let overlaid = accounting::overlay(
            &accounting::counted_gaps_keyed(&signals, idle),
            &spans,
            |_, _| accounting::Precedence::MeetingWins,
        );
        let mut work: BTreeMap<LineKey, i64> = BTreeMap::new();
        for (slot, secs) in overlaid.per_slot_seconds() {
            match slot {
                accounting::Slot::Work(k) => *work.entry(k).or_insert(0) += secs,
                accounting::Slot::Meeting(k) => {
                    *meeting_by_project
                        .entry(ordered[k].project.clone())
                        .or_insert(0) += secs
                }
            }
        }
        work
    };

    // --- agent wall-clock: clamped active time per session, summed freely ---
    // The wall-clock is the clamped active span over each session's own event
    // timestamps ([`accounting::agent_active_seconds`]), NOT the raw `last - first`
    // lifetime: a session left open for hours between bursts of work reads as the
    // time it was actually active, so dead spans can't inflate it. This is the same
    // measure the sync/rollup path (`sync::batch`) and the cloud already use. Those
    // see live events only, so a session older than retention can sync less than
    // this report shows.
    //
    // "Clamped", not "idle-trimmed": a gap opened by a `PreTool` is a tool call in
    // flight and is credited in FULL up to `agent_max_span_seconds`; any other gap
    // is capped at `agent_idle_seconds`. Neither is discarded. Trimming over-idle
    // gaps the way human time does is what used to bank zero seconds for a
    // two-hour build — human silence means absence, agent silence usually means
    // work.
    let mut sessions: BTreeMap<&str, Vec<&RawEvent>> =
        histories.keys().map(|s| (*s, Vec::new())).collect();
    for e in events {
        sessions.entry(e.session_id.as_str()).or_default().push(e);
    }

    // A session that only started and ended did nothing and is not counted
    // (issue #74), whether or not compaction has already dropped it.
    let mut worked: HashSet<&str> = compacted
        .signals
        .iter()
        .map(|s| (&s.project, s.session_id.as_str()))
        .chain(live.map(|e| (&e.project, e.session_id.as_str())))
        .filter_map(|(project, session)| wanted(project).then_some(session))
        .collect();

    let mut agent_by_project: BTreeMap<LineKey, i64> = BTreeMap::new();
    for (session, events) in &sessions {
        let history = histories.get(session);
        let seconds = store::agent_seconds(history.copied(), events, agent);
        let Some(seconds) = seconds else {
            continue;
        };
        // An orchestrator's agent time is coordination as a whole: no
        // single repo describes the session, whatever it touched first.
        let k = if orchestrators.contains(session) {
            (None, true)
        } else {
            let first = history
                .and_then(|h| h.project.as_ref())
                .or_else(|| events.iter().find_map(|e| e.project.as_ref()));
            (first.cloned(), false)
        };
        if wanted(&k.0) {
            worked.insert(session);
        }
        *agent_by_project.entry(k).or_insert(0) += seconds;
    }

    // --- merge into per-project lines ---
    let mut keys: Vec<LineKey> = human_by_project
        .keys()
        .chain(agent_by_project.keys())
        .cloned()
        .collect();
    keys.sort();
    keys.dedup();

    let mut projects: Vec<ProjectReport> = keys
        .into_iter()
        .map(|k| ProjectReport {
            human_seconds: human_by_project.get(&k).copied().unwrap_or(0),
            agent_wall_seconds: agent_by_project.get(&k).copied().unwrap_or(0),
            orchestration: k.1,
            project: k.0,
            meeting: false,
        })
        .collect();
    projects.extend(
        meeting_by_project
            .into_iter()
            .map(|(project, secs)| ProjectReport {
                project,
                human_seconds: secs,
                agent_wall_seconds: 0,
                orchestration: false,
                meeting: true,
            }),
    );

    projects.retain(|p| wanted(&p.project));

    Report {
        total_human_seconds: projects.iter().map(|p| p.human_seconds).sum(),
        total_agent_seconds: projects.iter().map(|p| p.agent_wall_seconds).sum(),
        session_count: worked.len(),
        projects,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EventKind, RawEvent};
    use dira_contract::Harness;
    use time::OffsetDateTime;

    fn ev(session: &str, secs: i64, kind: EventKind, project: &str) -> RawEvent {
        RawEvent {
            id: format!("{session}-{secs}"),
            at: OffsetDateTime::UNIX_EPOCH + Duration::seconds(secs),
            session_id: session.to_string(),
            harness: Harness::ClaudeCode,
            kind,
            cwd: None,
            project: Some(project.to_string()),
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

    #[test]
    fn orchestrator_repo_less_time_is_its_own_line_not_unresolved() {
        let orch = |secs: i64, kind: EventKind, project: Option<&str>| {
            let mut e = ev("orch", secs, kind, "x");
            e.project = project.map(str::to_string);
            e.lineage.workspace = Some("0123456789abcdef".into());
            e
        };
        let stray = |secs: i64| {
            let mut e = ev("stray", secs, EventKind::UserPrompt, "x");
            e.project = None;
            e
        };
        let events = vec![
            orch(0, EventKind::UserPrompt, None),
            orch(60, EventKind::UserPrompt, Some("github.com/acme/api")),
            orch(120, EventKind::UserPrompt, None),
            stray(180),
            stray(240),
        ];
        let r = build(&events, Duration::minutes(5), Default::default());
        let line = |project: Option<&str>, orchestration: bool| {
            r.projects
                .iter()
                .find(|p| p.project.as_deref() == project && p.orchestration == orchestration)
                .map(|p| p.human_seconds)
        };
        // Gaps are attributed to their opening signal.
        assert_eq!(line(None, true), Some(60 + 60), "orchestration bucket");
        assert_eq!(line(Some("github.com/acme/api"), false), Some(60));
        assert_eq!(
            line(None, false),
            Some(60),
            "the stray session stays unresolved"
        );
        assert_eq!(
            r.total_human_seconds, 240,
            "the split never changes the total"
        );
    }

    #[test]
    fn a_repo_less_scratch_session_is_unresolved_not_orchestration() {
        // A scheduled-task session: scratch workspace, no spawn, no repo.
        let mut a = ev("cron", 0, EventKind::UserPrompt, "x");
        a.project = None;
        a.lineage.workspace = Some("0123456789abcdef".into());
        let mut b = a.clone();
        b.at = OffsetDateTime::UNIX_EPOCH + Duration::seconds(60);
        let r = build(&[a, b], Duration::minutes(5), Default::default());
        assert!(
            r.projects.iter().all(|p| !p.orchestration),
            "no orchestration line: {:#?}",
            r.projects
        );
        let unresolved = r
            .projects
            .iter()
            .find(|p| p.project.is_none() && !p.orchestration)
            .map(|p| p.human_seconds);
        assert_eq!(unresolved, Some(60));
    }

    #[test]
    fn human_dedups_but_agent_sums() {
        // Two concurrent sessions on the same project, human prompts interleaved.
        let events = vec![
            ev("s1", 0, EventKind::SessionStart, "p"),
            ev("s2", 0, EventKind::SessionStart, "p"),
            ev("s1", 10, EventKind::UserPrompt, "p"),
            ev("s2", 20, EventKind::UserPrompt, "p"),
            ev("s1", 30, EventKind::PreTool, "p"),
            ev("s2", 40, EventKind::PreTool, "p"),
            ev("s1", 60, EventKind::UserPrompt, "p"),
        ];
        let r = build(
            &events,
            Duration::minutes(5),
            accounting::AgentPolicy::default(),
        );
        // Human: gaps 10-20, 20-60 -> 50s, deduped across both sessions.
        assert_eq!(r.total_human_seconds, 50);
        // Agent wall: all gaps are within idle, so idle-trimmed active == the span:
        // s1 [0,10,30,60] = 60s, s2 [0,20,40] = 40s -> 100s summed.
        assert_eq!(r.total_agent_seconds, 100);
        assert_eq!(r.session_count, 2);
    }

    #[test]
    fn agent_wall_is_idle_trimmed_not_raw_span() {
        // One session: a burst of activity, a long quiet gap (>5min) that is NOT a
        // tool call, then a final burst. The point being protected is that the raw
        // last-first span (~1h) is never what gets counted.
        let events = vec![
            ev("s", 0, EventKind::SessionStart, "p"),
            ev("s", 10, EventKind::PreTool, "p"),
            ev("s", 20, EventKind::PostTool, "p"), // burst 1: 0..20 = 20s
            ev("s", 3600, EventKind::PreTool, "p"), // +1h quiet, opened by PostTool
            ev("s", 3630, EventKind::PostTool, "p"), // burst 2: 3600..3630 = 30s
        ];
        let policy = accounting::AgentPolicy::default();
        let r = build(&events, Duration::minutes(5), policy);

        // 10 (start→pre) + 10 (the tool call) + 300 (the hour of quiet, CLAMPED to
        // the agent idle ceiling) + 30 (the second tool call) = 350s.
        //
        // The quiet gap is clamped rather than discarded so the `watch` dashboard's
        // live tail can predict this number instead of displaying time that is
        // later revoked — the clamp-vs-discard asymmetry was the reset users saw.
        // It is still nothing like the ~3630s raw span, which is what this test
        // has always existed to rule out.
        assert_eq!(r.total_agent_seconds, 350);
        assert!(r.total_agent_seconds < 3630 / 10);
    }

    /// The regression that motivated the agent policy: a harness emits nothing
    /// while a tool runs, so the gap after a `PreTool` IS the tool call. Under the
    /// old shared-idle rule a two-hour build banked zero.
    #[test]
    fn a_long_tool_call_is_credited_not_discarded() {
        let two_hours = 2 * 60 * 60;
        let events = vec![
            ev("s", 0, EventKind::PreTool, "p"),
            ev("s", two_hours, EventKind::PostTool, "p"),
        ];
        let r = build(
            &events,
            Duration::minutes(5),
            accounting::AgentPolicy::default(),
        );
        assert_eq!(r.total_agent_seconds, two_hours);
    }

    /// `SubagentStart` lands inside the call that spawned the subagent. It must
    /// not cut that call short: 20 minutes to the subagent's first tool are 20
    /// minutes, with the event or without it. Human time never sees it.
    #[test]
    fn a_subagent_start_takes_nothing_from_the_call_it_belongs_to() {
        let with = [
            ev("s", 0, EventKind::PreTool, "p"),
            ev("s", 1, EventKind::SubagentStart, "p"),
            ev("s", 1201, EventKind::PreTool, "p"),
            ev("s", 1203, EventKind::Stop, "p"),
        ];
        let without = [with[0].clone(), with[2].clone(), with[3].clone()];
        let report = |e: &[RawEvent]| build(e, Duration::minutes(5), Default::default());
        assert_eq!(report(&with).total_agent_seconds, 1203);
        assert_eq!(report(&with), report(&without));
    }

    /// One project's report is its lines in the full one, not a recount of its
    /// own events: here the web prompt takes over from the api one.
    #[test]
    fn a_projects_report_is_its_lines_in_the_full_report() {
        let events = [
            ev("s1", 0, EventKind::UserPrompt, "api"),
            ev("s2", 120, EventKind::UserPrompt, "web"),
            ev("s2", 150, EventKind::PreTool, "web"),
            ev("s1", 240, EventKind::UserPrompt, "api"),
        ];
        let policy = accounting::AgentPolicy::default();
        let idle = Duration::minutes(5);
        let full = build(&events, idle, policy);
        let api = build_merged(
            &events,
            &Compacted::default(),
            &[],
            idle,
            policy,
            Some("api"),
        );
        assert_eq!((full.total_human_seconds, full.session_count), (240, 2));
        assert_eq!((api.total_human_seconds, api.session_count), (120, 1));
        assert_eq!(api.total_agent_seconds, 0);
        assert_eq!(api.projects.len(), 1);
        assert!(full.projects.contains(&api.projects[0]));
    }

    #[test]
    fn a_meeting_takes_its_minutes_from_work_and_the_total_counts_once() {
        // Prompts every 60 s for 10 minutes on `acme`; a meeting over minutes 3-7.
        let events: Vec<RawEvent> = (0..=10)
            .map(|k| ev("s1", k * 60, EventKind::UserPrompt, "acme"))
            .collect();
        let base = OffsetDateTime::UNIX_EPOCH;
        let meeting = crate::sync::meetings::CountedMeeting {
            id: "m1".into(),
            started_at: base + Duration::minutes(3),
            ended_at: base + Duration::minutes(7),
            project: Some("acme".into()),
        };
        let plain = build(
            &events,
            Duration::minutes(5),
            accounting::AgentPolicy::default(),
        );
        let with = build_with_meetings(
            &events,
            &[meeting],
            Duration::minutes(5),
            accounting::AgentPolicy::default(),
        );
        assert_eq!(plain.total_human_seconds, 600);
        assert_eq!(with.total_human_seconds, 600);
        let line = |meeting: bool| {
            with.projects
                .iter()
                .find(|p| p.meeting == meeting)
                .unwrap()
                .human_seconds
        };
        assert_eq!((line(false), line(true)), (360, 240));
        // No meetings: identical to the plain report.
        assert_eq!(
            build_with_meetings(
                &events,
                &[],
                Duration::minutes(5),
                accounting::AgentPolicy::default()
            ),
            plain
        );
    }
}
