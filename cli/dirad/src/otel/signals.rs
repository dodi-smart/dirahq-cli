//! dira's own metrics for a collector: time, leverage and autonomy
//! (DIRASH-0093). Always under `dira.`, so they never mix with the harness's.
//!
//! Each export is today so far, worked out by the code behind `dira status`.
//! There is no queue: a target that was away gets the current numbers.

use crate::state::AppState;
use dira_core::model::EventKind;
use dira_core::otel::encode::{dira_metrics, DiraMetric, DiraPoint, Shape};
use dira_core::report::Report;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

/// `meta` key: what project hashes are salted with. Local to this device.
const META_SALT: &str = "otel_project_salt";

/// Today's numbers as an OTLP body, or `None` when there are none yet.
pub async fn export(state: &AppState, names: bool) -> Option<Vec<u8>> {
    let since = crate::control::start_of_today(state);
    let events = state.store.events_since(Some(since)).await.ok()?;
    let meetings = crate::meetings::counted_since(state, Some(since)).await;
    let report = dira_core::report::build_with_meetings(
        &events,
        &meetings,
        state.config.idle(),
        state.config.agent_policy(),
    );
    let prompts = events
        .iter()
        .filter(|e| e.kind == EventKind::UserPrompt)
        .count() as u64;
    let approvals = state.store.otel_approvals_since(since).await.ok()?;
    let salt = salt(state).await?;
    let list = catalogue(&report, prompts, approvals, &salt, names);
    if list.iter().all(|m| m.points.is_empty()) {
        return None;
    }
    Some(dira_metrics(&list, since, OffsetDateTime::now_utc()))
}

async fn salt(state: &AppState) -> Option<String> {
    if let Some(s) = state.store.meta_get(META_SALT).await.ok()? {
        return Some(s);
    }
    let s = ulid::Ulid::generate().to_string();
    state.store.meta_set(META_SALT, &s).await.ok()?;
    Some(s)
}

/// The whole catalogue. A number that cannot be worked out has no point.
fn catalogue(
    report: &Report,
    prompts: u64,
    (known, unasked): (u64, u64),
    salt: &str,
    names: bool,
) -> Vec<DiraMetric> {
    let time = |name,
                description,
                meeting: bool,
                seconds: fn(&dira_core::report::ProjectReport) -> i64| {
        DiraMetric {
            name,
            description,
            unit: "s",
            shape: Shape::DayTotal,
            points: report
                .projects
                .iter()
                .filter(|p| p.meeting == meeting && seconds(p) > 0)
                .map(|p| DiraPoint {
                    value: seconds(p) as f64,
                    attrs: match &p.project {
                        Some(project) => {
                            let mut a = vec![
                                ("dira.bucket", "project".to_string()),
                                ("dira.project.id", hash(salt, project)),
                            ];
                            if names {
                                a.push(("dira.project.name", project.clone()));
                            }
                            a
                        }
                        None if p.orchestration => {
                            vec![("dira.bucket", "orchestration".to_string())]
                        }
                        None => vec![("dira.bucket", "no_project".to_string())],
                    },
                })
                .collect(),
        }
    };
    let ratio = |name, description, unit, top: f64, bottom: f64| DiraMetric {
        name,
        description,
        unit,
        shape: Shape::Gauge,
        points: (bottom > 0.0)
            .then(|| DiraPoint {
                value: top / bottom,
                attrs: vec![],
            })
            .into_iter()
            .collect(),
    };
    let agent = report.total_agent_seconds as f64;
    vec![
        time(
            "dira.time.human",
            "Time the person was engaged today, meetings aside",
            false,
            |p| p.human_seconds,
        ),
        time(
            "dira.time.agent",
            "Time agents worked today, summed over sessions",
            false,
            |p| p.agent_wall_seconds,
        ),
        time("dira.time.meeting", "Meeting time today", true, |p| {
            p.human_seconds
        }),
        ratio(
            "dira.leverage",
            "Agent time per unit of human time today",
            "1",
            agent,
            report.total_human_seconds as f64,
        ),
        ratio(
            "dira.autonomy.agent_time_per_prompt",
            "Agent time per human prompt today",
            "s",
            agent,
            prompts as f64,
        ),
        ratio(
            "dira.autonomy.unasked_ratio",
            "Share of today's tool calls that ran without asking the person",
            "1",
            unasked as f64,
            known as f64,
        ),
    ]
}

/// The same project always gets the same id from this device, and no one else
/// can test a guess at its name.
fn hash(salt: &str, project: &str) -> String {
    let mut h = Sha256::new();
    h.update(salt.as_bytes());
    h.update([0]);
    h.update(project.as_bytes());
    hex::encode(&h.finalize()[..8])
}

#[cfg(test)]
mod tests {
    use super::*;
    use dira_core::report::ProjectReport;

    fn report() -> Report {
        let line = |project: Option<&str>, human, agent, meeting| ProjectReport {
            project: project.map(str::to_string),
            human_seconds: human,
            agent_wall_seconds: agent,
            orchestration: false,
            meeting,
        };
        Report {
            projects: vec![
                line(None, 0, 30, false),
                line(Some("github.com/acme/api"), 60, 270, false),
                line(Some("github.com/acme/api"), 40, 0, true),
            ],
            total_human_seconds: 100,
            total_agent_seconds: 300,
            session_count: 2,
        }
    }

    #[test]
    fn the_catalogue_is_dira_only_and_says_nothing_it_does_not_know() {
        let all = catalogue(&report(), 3, (4, 3), "salt", false);
        assert!(all.iter().all(|m| m.name.starts_with("dira.")));
        let value = |list: &[DiraMetric], name: &str| {
            let m = list.iter().find(|m| m.name == name).unwrap();
            m.points.iter().map(|p| p.value).collect::<Vec<_>>()
        };
        assert_eq!(value(&all, "dira.time.human"), [60.0]);
        assert_eq!(value(&all, "dira.time.agent"), [30.0, 270.0]);
        assert_eq!(value(&all, "dira.time.meeting"), [40.0]);
        assert_eq!(value(&all, "dira.leverage"), [3.0]);
        assert_eq!(value(&all, "dira.autonomy.agent_time_per_prompt"), [100.0]);
        assert_eq!(value(&all, "dira.autonomy.unasked_ratio"), [0.75]);

        let empty = Report {
            projects: vec![],
            total_human_seconds: 0,
            total_agent_seconds: 0,
            session_count: 0,
        };
        let none = catalogue(&empty, 0, (0, 0), "salt", false);
        assert!(none.iter().all(|m| m.points.is_empty()));
    }

    #[test]
    fn a_project_is_named_only_when_asked() {
        let text = |names| format!("{:?}", catalogue(&report(), 3, (4, 3), "salt", names));
        assert!(!text(false).contains("acme"));
        assert!(text(true).contains("github.com/acme/api"));
        assert_ne!(hash("a", "p"), hash("b", "p"));
    }
}
