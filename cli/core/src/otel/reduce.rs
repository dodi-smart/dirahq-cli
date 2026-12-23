//! Decoded records → the rows dira stores.
//!
//! The attribute allowlist is not enough on its own: an allowed attribute can
//! still hold anything. So each value must also have the shape of what it
//! claims to be, and words come from closed lists.

use super::decode::{Attrs, Decoded, Record};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use time::{Duration, OffsetDateTime};

/// A closed vocabulary with the words the store and OTLP use for it.
macro_rules! words {
    ($(#[$doc:meta])* $name:ident { $($variant:ident = $word:literal),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        pub enum $name { $($variant),+ }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self { $($name::$variant => $word),+ }
            }

            pub fn parse(word: &str) -> Option<Self> {
                match word { $($word => Some($name::$variant),)+ _ => None }
            }
        }
    };
}

words!(Outcome { Ok = "ok", Error = "error", Rejected = "rejected" });

words!(
    /// Who asked for a model request.
    Source { Main = "main", Subagent = "subagent", Check = "check", Other = "other" }
);

words!(
    /// Who allowed or refused a tool call.
    DecisionSource { Config = "config", Hook = "hook", User = "user" }
);

words!(Metric {
    Sessions = "sessions",
    Lines = "lines",
    PullRequests = "pull_requests",
    Commits = "commits",
    Cost = "cost",
    Tokens = "tokens",
    EditDecisions = "edit_decisions",
    ActiveTime = "active_time",
});

impl Metric {
    /// The instrument's name and unit in Claude Code.
    pub fn instrument(self) -> (&'static str, &'static str) {
        match self {
            Metric::Sessions => ("claude_code.session.count", ""),
            Metric::Lines => ("claude_code.lines_of_code.count", ""),
            Metric::PullRequests => ("claude_code.pull_request.count", ""),
            Metric::Commits => ("claude_code.commit.count", ""),
            Metric::Cost => ("claude_code.cost.usage", "USD"),
            Metric::Tokens => ("claude_code.token.usage", "tokens"),
            Metric::EditDecisions => ("claude_code.code_edit_tool.decision", ""),
            Metric::ActiveTime => ("claude_code.active_time.total", "s"),
        }
    }

    fn from_instrument(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|m| m.instrument().0 == name)
    }
}

words!(
    /// What a metric point counts: its `type`, or an edit's decision.
    Kind {
        Input = "input",
        Output = "output",
        CacheRead = "cacheRead",
        CacheCreation = "cacheCreation",
        User = "user",
        Cli = "cli",
        Added = "added",
        Removed = "removed",
        Accept = "accept",
        Reject = "reject",
    }
);

/// One `api_request` or `api_error` event.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiRequest {
    pub id: String,
    pub at: OffsetDateTime,
    pub session_id: String,
    pub prompt_id: Option<String>,
    pub request_id: Option<String>,
    pub model: Option<String>,
    pub source: Option<Source>,
    pub outcome: Outcome,
    pub status_code: Option<i64>,
    pub attempt: Option<i64>,
    pub duration_ms: Option<i64>,
    pub input: Option<i64>,
    pub output: Option<i64>,
    pub cache_read: Option<i64>,
    pub cache_create: Option<i64>,
    pub cache_create_1h: Option<i64>,
    pub fast: bool,
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub at: OffsetDateTime,
    pub session_id: String,
    pub prompt_id: Option<String>,
    pub tool: String,
    pub outcome: Outcome,
    pub decision_source: Option<DecisionSource>,
    pub duration_ms: Option<i64>,
    /// Joins the result to its decision. Not stored.
    pub use_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MetricPoint {
    pub id: String,
    pub at: OffsetDateTime,
    pub started_at: Option<OffsetDateTime>,
    pub session_id: String,
    pub metric: Metric,
    pub kind: Option<Kind>,
    pub model: Option<String>,
    pub value: f64,
}

/// An accepted tool call, waiting for the result that names it.
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub use_id: String,
    pub source: DecisionSource,
}

#[derive(Debug, Default, PartialEq)]
pub struct Reduced {
    pub requests: Vec<ApiRequest>,
    pub tools: Vec<ToolCall>,
    pub points: Vec<MetricPoint>,
    pub decisions: Vec<Decision>,
}

impl Reduced {
    pub fn is_empty(&self) -> bool {
        self.requests.is_empty()
            && self.tools.is_empty()
            && self.points.is_empty()
            && self.decisions.is_empty()
    }
}

/// An id: letters, digits, `-` and `_`.
fn id_like(s: &str) -> Option<&str> {
    let ok = !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    ok.then_some(s)
}

/// A model name. An ARN names the caller's cloud account, so it is not kept.
fn model(attrs: &Attrs) -> Option<String> {
    let name = attrs
        .text("canonical_model")
        .or_else(|| attrs.text("model"))?;
    if name.starts_with("arn:") {
        return Some("other".to_string());
    }
    let ok = !name.is_empty()
        && name.len() <= 100
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/' | b'[' | b']')
        });
    ok.then(|| name.to_string())
}

/// A built-in tool's name. An MCP tool's name says which server the user runs,
/// so it becomes the word Claude Code itself uses when details are off.
fn tool(attrs: &Attrs) -> Option<String> {
    let name = id_like(attrs.text("tool_name")?)?;
    if name.starts_with("mcp__") {
        return Some("mcp_tool".to_string());
    }
    Some(name.to_string())
}

fn source(word: &str) -> Source {
    match word {
        "main" | "sdk" => Source::Main,
        "model_validation" | "quota_check" | "verify_api_key" => Source::Check,
        w if w.starts_with("repl_main_thread") => Source::Main,
        w if w.contains("agent") => Source::Subagent,
        _ => Source::Other,
    }
}

fn decision_source(word: &str) -> Option<DecisionSource> {
    match word {
        w if w.starts_with("user_") => Some(DecisionSource::User),
        w => DecisionSource::parse(w),
    }
}

/// The record's own time, or `now` when it has none or an impossible one. A row
/// dated years ahead would never be pruned.
fn instant(nanos: u64, now: OffsetDateTime) -> Option<OffsetDateTime> {
    let t = OffsetDateTime::from_unix_timestamp_nanos(i128::from(nanos)).ok()?;
    (now - Duration::days(30)..=now + Duration::hours(1))
        .contains(&t)
        .then_some(t)
}

/// The same record always gives the same key, so an export sent twice is stored
/// once. `event.sequence` tells apart events that agree on all the rest, and
/// restarts with the process, so it never stands alone.
fn key(r: &Record, name: &str, session: &str) -> String {
    let mut h = Sha256::new();
    let mut part = |s: &str| {
        h.update((s.len() as u64).to_le_bytes());
        h.update(s.as_bytes());
    };
    part(name);
    part(session);
    part(&r.time_ns.to_string());
    part(&r.start_ns.to_string());
    for k in [
        "event.sequence",
        "client_request_id",
        "request_id",
        "tool_use_id",
        "attempt",
        "model",
        "query_source",
        "speed",
        "tool_name",
        "type",
        "decision",
        "source",
    ] {
        part(&format!("{:?}", r.attrs.get(k)));
    }
    hex::encode(&h.finalize()[..16])
}

fn owned_id(attrs: &Attrs, key: &str) -> Option<String> {
    attrs.text(key).and_then(id_like).map(str::to_string)
}

pub fn reduce(decoded: &Decoded, now: OffsetDateTime) -> Reduced {
    let mut out = Reduced::default();
    // Points that differ only in what was dropped are one point here.
    let mut points: BTreeMap<String, MetricPoint> = BTreeMap::new();
    for r in &decoded.records {
        let a = &r.attrs;
        let Some(session) = a.text("session.id").and_then(id_like) else {
            continue;
        };
        if session.starts_with(crate::model::PROBE_SESSION_PREFIX) {
            continue;
        }
        if !r.metric.is_empty() {
            let Some(metric) = Metric::from_instrument(&r.metric) else {
                continue;
            };
            if !r.value.is_finite() || r.value < 0.0 {
                continue;
            }
            let word = a.text("type").or_else(|| a.text("decision"));
            let id = key(r, &r.metric, session);
            points
                .entry(id.clone())
                .and_modify(|p| p.value += r.value)
                .or_insert_with(|| MetricPoint {
                    id,
                    at: instant(r.time_ns, now).unwrap_or(now),
                    started_at: instant(r.start_ns, now),
                    session_id: session.to_string(),
                    metric,
                    kind: word.and_then(Kind::parse),
                    model: model(a),
                    value: r.value,
                });
            continue;
        }
        let Some(name) = a.text("event.name") else {
            continue;
        };
        let at = instant(r.time_ns, now).unwrap_or(now);
        let id = || key(r, name, session);
        match name {
            // Not `api_retries_exhausted`: it repeats the final `api_error`.
            "api_request" | "api_error" => {
                let ok = name == "api_request" && a.get("request_status").is_none();
                let cost = a
                    .float("cost_usd")
                    .or_else(|| a.float("cost_usd_micros").map(|m| m / 1e6));
                out.requests.push(ApiRequest {
                    id: id(),
                    at,
                    session_id: session.to_string(),
                    prompt_id: owned_id(a, "prompt.id"),
                    request_id: owned_id(a, "request_id"),
                    model: model(a),
                    source: a.text("query_source").map(source),
                    outcome: if ok { Outcome::Ok } else { Outcome::Error },
                    status_code: a.count("status_code").filter(|c| *c < 1000),
                    attempt: a.count("attempt"),
                    duration_ms: a.count("duration_ms"),
                    input: a.count("input_tokens"),
                    output: a.count("output_tokens"),
                    cache_read: a.count("cache_read_tokens"),
                    cache_create: a.count("cache_creation_tokens"),
                    cache_create_1h: a.count("cache_creation_1h_tokens"),
                    fast: a.text("speed") == Some("fast"),
                    cost_usd: cost.filter(|c| (0.0..1e6).contains(c)),
                });
            }
            "tool_result" => {
                let (Some(tool), Some(success)) = (tool(a), a.truthy("success")) else {
                    continue;
                };
                out.tools.push(ToolCall {
                    id: id(),
                    at,
                    session_id: session.to_string(),
                    prompt_id: owned_id(a, "prompt.id"),
                    tool,
                    outcome: if success { Outcome::Ok } else { Outcome::Error },
                    decision_source: a.text("decision_source").and_then(decision_source),
                    duration_ms: a.count("duration_ms"),
                    use_id: owned_id(a, "tool_use_id"),
                });
            }
            "tool_decision" => {
                let source = a.text("source").and_then(decision_source);
                match (a.text("decision"), tool(a)) {
                    // A refused call never runs, so no result follows.
                    (Some("reject"), Some(tool)) => out.tools.push(ToolCall {
                        id: id(),
                        at,
                        session_id: session.to_string(),
                        prompt_id: owned_id(a, "prompt.id"),
                        tool,
                        outcome: Outcome::Rejected,
                        decision_source: source,
                        duration_ms: None,
                        use_id: None,
                    }),
                    (Some("accept"), _) => {
                        if let (Some(use_id), Some(source)) = (owned_id(a, "tool_use_id"), source) {
                            out.decisions.push(Decision { use_id, source });
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    out.points = points.into_values().collect();
    out
}

#[cfg(test)]
mod tests {
    use super::super::decode::{decode, Encoding};
    use super::super::Signal;
    use super::*;
    use serde_json::{json, Value};

    const T: i64 = 1_798_064_796;

    fn now() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(T + 5).unwrap()
    }

    fn attrs(pairs: Value) -> Vec<Value> {
        let any = |v: &Value| match v {
            Value::String(s) => json!({ "stringValue": s }),
            Value::Bool(b) => json!({ "boolValue": b }),
            Value::Number(n) if n.is_i64() => json!({ "intValue": n }),
            v => json!({ "doubleValue": v }),
        };
        pairs
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| json!({ "key": k, "value": any(v) }))
            .collect()
    }

    fn logs(events: &[Value]) -> Reduced {
        let records: Vec<Value> = events
            .iter()
            .map(|e| json!({ "timeUnixNano": format!("{T}000000000"), "attributes": attrs(e.clone()) }))
            .collect();
        let body = json!({ "resourceLogs": [{
            "resource": { "attributes": attrs(json!({ "service.name": "claude-code" })) },
            "scopeLogs": [{ "logRecords": records }],
        }]});
        let d = decode(Signal::Logs, Encoding::Json, body.to_string().as_bytes()).unwrap();
        reduce(&d, now())
    }

    fn metrics(temporality: i64, points: &[(&str, f64, Value)]) -> Reduced {
        let list: Vec<Value> = points
            .iter()
            .map(|(name, v, a)| {
                json!({ "name": name, "sum": { "aggregationTemporality": temporality,
                    "dataPoints": [{ "startTimeUnixNano": format!("{}000000000", T - 60),
                        "timeUnixNano": format!("{T}000000000"), "asDouble": v,
                        "attributes": attrs(a.clone()) }]}})
            })
            .collect();
        let body = json!({ "resourceMetrics": [{
            "resource": { "attributes": attrs(json!({ "service.name": "claude-code" })) },
            "scopeMetrics": [{ "metrics": list }],
        }]});
        let d = decode(Signal::Metrics, Encoding::Json, body.to_string().as_bytes()).unwrap();
        reduce(&d, now())
    }

    #[test]
    fn a_real_request_event_keeps_its_numbers() {
        // The shape Claude Code 2.1.357 sends.
        let r = logs(&[json!({
            "session.id": "s1", "event.name": "api_request", "event.sequence": 10,
            "prompt.id": "1595948f-445a-4a30-b8cb-f15d44f228a4", "model": "claude-haiku-5-5",
            "input_tokens": 2, "output_tokens": 77, "cache_read_tokens": 13891,
            "cache_creation_tokens": 11723, "cache_creation_1h_tokens": 11723,
            "cost_usd": 0.00252221, "duration_ms": 603, "request_id": "req_1", "speed": "normal",
            "query_source": "sdk",
        })]);
        let q = &r.requests[0];
        assert_eq!((q.input, q.output), (Some(2), Some(77)));
        assert_eq!((q.cache_read, q.cache_create), (Some(13891), Some(11723)));
        assert_eq!(q.cache_create_1h, Some(11723));
        assert_eq!(q.cost_usd, Some(0.00252221));
        assert_eq!((q.source, q.outcome), (Some(Source::Main), Outcome::Ok));
        assert_eq!(q.request_id.as_deref(), Some("req_1"));
        assert_eq!(q.at.unix_timestamp(), T);
    }

    #[test]
    fn one_request_can_log_several_events_and_each_keeps_its_own_key() {
        let e = |seq: i64, status: Option<&str>| {
            let mut e = json!({ "session.id": "s1", "event.name": "api_request",
                "event.sequence": seq, "request_id": "req_1", "output_tokens": 5 });
            if let Some(s) = status {
                e["request_status"] = json!(s);
            }
            e
        };
        let r = logs(&[e(1, Some("failed")), e(2, None)]);
        assert_eq!(r.requests[0].outcome, Outcome::Error);
        assert_eq!(r.requests[1].outcome, Outcome::Ok);
        assert_ne!(r.requests[0].id, r.requests[1].id);
        assert_eq!(
            logs(&[e(2, None)]).requests[0].id,
            r.requests[1].id,
            "a resend"
        );
    }

    #[test]
    fn a_retried_request_is_one_error() {
        let r = logs(&[
            json!({ "session.id": "s1", "event.name": "api_error", "status_code": 529,
                    "attempt": 11, "error": "secret" }),
            json!({ "session.id": "s1", "event.name": "api_retries_exhausted", "status_code": 529 }),
        ]);
        assert_eq!(r.requests.len(), 1);
        assert_eq!(r.requests[0].status_code, Some(529));
        assert_eq!(r.requests[0].attempt, Some(11));
    }

    #[test]
    fn a_tool_call_is_its_result_or_its_refusal() {
        let r = logs(&[
            json!({ "session.id": "s1", "event.name": "tool_decision", "decision": "accept",
                    "source": "user_temporary", "tool_name": "Bash", "tool_use_id": "toolu_1" }),
            json!({ "session.id": "s1", "event.name": "tool_result", "success": "false",
                    "duration_ms": "37", "tool_name": "Bash", "tool_use_id": "toolu_1" }),
            json!({ "session.id": "s1", "event.name": "tool_decision", "decision": "reject",
                    "source": "config", "tool_name": "mcp__acme-billing__pay" }),
        ]);
        assert_eq!(
            r.decisions,
            [Decision {
                use_id: "toolu_1".into(),
                source: DecisionSource::User
            }]
        );
        assert_eq!(r.tools.len(), 2);
        assert_eq!(
            (r.tools[0].outcome, r.tools[0].duration_ms),
            (Outcome::Error, Some(37))
        );
        assert_eq!(r.tools[1].outcome, Outcome::Rejected);
        assert_eq!(
            r.tools[1].tool, "mcp_tool",
            "a server name is the user's own"
        );
    }

    #[test]
    fn an_allowed_attribute_with_the_wrong_shape_is_dropped() {
        let r = logs(&[
            json!({ "session.id": "s1", "event.name": "api_request",
                "model": "please summarise /home/me/plan.md", "request_id": "a b",
                "prompt.id": "../x", "cost_usd": -1.0, "input_tokens": -4 }),
            json!({ "session.id": "has a space", "event.name": "api_request" }),
            json!({ "session.id": "s1", "event.name": "api_request",
                "model": "arn:aws:bedrock:eu-west-1:123456789012:inference-profile/x" }),
            json!({ "session.id": "dira-probe-1", "event.name": "api_request" }),
            json!({ "session.id": "s1", "event.name": "tool_result", "success": "true",
                "tool_name": "run rm -rf" }),
        ]);
        assert_eq!(r.requests.len(), 2);
        let q = &r.requests[0];
        assert_eq!(
            (&q.model, &q.request_id, &q.prompt_id),
            (&None, &None, &None)
        );
        assert_eq!((q.cost_usd, q.input), (None, None));
        assert_eq!(r.requests[1].model.as_deref(), Some("other"));
        assert!(r.tools.is_empty());
    }

    #[test]
    fn delta_points_are_kept_and_cumulative_ones_are_not() {
        let p = [
            (
                "claude_code.active_time.total",
                12.5,
                json!({ "session.id": "s1", "type": "user" }),
            ),
            (
                "claude_code.token.usage",
                7.0,
                json!({ "session.id": "s1", "type": "output", "model": "m" }),
            ),
            (
                "claude_code.something_new",
                1.0,
                json!({ "session.id": "s1" }),
            ),
        ];
        let r = metrics(1, &p);
        assert_eq!(r.points.len(), 2);
        let t = r
            .points
            .iter()
            .find(|p| p.metric == Metric::ActiveTime)
            .unwrap();
        assert_eq!((t.kind, t.value), (Some(Kind::User), 12.5));
        assert!(t.started_at.unwrap() < t.at);
        assert_eq!(metrics(1, &p), r, "a resend is the same points");
        assert!(metrics(2, &p).points.is_empty());
    }

    #[test]
    fn points_that_differ_only_in_dropped_attributes_add_up() {
        let r = metrics(
            1,
            &[
                (
                    "claude_code.cost.usage",
                    1.0,
                    json!({ "session.id": "s1", "skill.name": "a" }),
                ),
                (
                    "claude_code.cost.usage",
                    2.0,
                    json!({ "session.id": "s1", "skill.name": "b" }),
                ),
            ],
        );
        assert_eq!(r.points.len(), 1);
        assert_eq!(r.points[0].value, 3.0);
    }

    #[test]
    fn an_impossible_time_becomes_now() {
        let mut d = Decoded::default();
        let r = logs(&[json!({ "session.id": "s1", "event.name": "api_request" })]);
        assert_eq!(r.requests[0].at.unix_timestamp(), T);
        d.records.push(Record {
            time_ns: u64::MAX,
            ..Record::default()
        });
        assert_eq!(instant(d.records[0].time_ns, now()), None);
        assert_eq!(instant(0, now()), None);
    }
}
