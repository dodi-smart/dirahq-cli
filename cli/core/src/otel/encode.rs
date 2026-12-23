//! Stored rows and dira's own numbers → OTLP protobuf.
//!
//! Protobuf only: every OTLP/HTTP collector must accept it. The reduced export
//! is built from the stored rows, so it can hold nothing they do not.

use super::pb::Writer;
use super::reduce::{ApiRequest, DecisionSource, Kind, Metric, MetricPoint, Outcome, ToolCall};
use time::OffsetDateTime;

fn nanos(t: OffsetDateTime) -> u64 {
    u64::try_from(t.unix_timestamp_nanos()).unwrap_or(0)
}

enum Any<'a> {
    Text(&'a str),
    Int(i64),
    Double(f64),
}

fn attr(w: &mut Writer, field: u32, key: &str, value: Any<'_>) {
    w.message(field, |kv| {
        kv.text(1, key);
        kv.message(2, |v| match value {
            Any::Text(s) => v.text(1, s),
            Any::Int(n) => v.varint(3, n as u64),
            Any::Double(d) => v.double(4, d),
        });
    });
}

/// `resource` + one scope around `body`, as `Export*ServiceRequest`.
fn envelope(service: &str, body: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut w = Writer::default();
    w.message(1, |rs| {
        rs.message(1, |r| {
            attr(r, 1, "service.name", Any::Text(service));
            attr(r, 1, "telemetry.distro.name", Any::Text("dira"));
            attr(
                r,
                1,
                "telemetry.distro.version",
                Any::Text(env!("CARGO_PKG_VERSION")),
            );
        });
        rs.message(2, |scope| {
            scope.message(1, |s| {
                s.text(1, "sh.dirahq.dira");
                s.text(2, env!("CARGO_PKG_VERSION"));
            });
            body(scope);
        });
    });
    w.finish()
}

fn event(
    scope: &mut Writer,
    name: &str,
    at: OffsetDateTime,
    session: &str,
    prompt: Option<&str>,
    rest: impl FnOnce(&mut Writer),
) {
    scope.message(2, |l| {
        l.fixed64(1, nanos(at));
        l.fixed64(11, nanos(at));
        l.message(5, |b| b.text(1, &format!("claude_code.{name}")));
        attr(l, 6, "event.name", Any::Text(name));
        attr(l, 6, "session.id", Any::Text(session));
        if let Some(p) = prompt {
            attr(l, 6, "prompt.id", Any::Text(p));
        }
        rest(l);
    });
}

/// The reduced events, under the harness's own names so its dashboards work.
pub fn logs(requests: &[ApiRequest], tools: &[ToolCall]) -> Vec<u8> {
    envelope("claude-code", |scope| {
        for r in requests {
            // An event without tokens is an `api_error`; one with them and a
            // bad outcome is a cancelled or failed `api_request`.
            let error = r.outcome != Outcome::Ok && r.input.is_none();
            let name = if error { "api_error" } else { "api_request" };
            event(
                scope,
                name,
                r.at,
                &r.session_id,
                r.prompt_id.as_deref(),
                |l| {
                    for (k, v) in [
                        ("model", r.model.as_deref()),
                        ("request_id", r.request_id.as_deref()),
                        ("query_source", r.source.map(|s| s.as_str())),
                        ("speed", r.fast.then_some("fast")),
                        (
                            "request_status",
                            (!error && r.outcome != Outcome::Ok).then_some("failed"),
                        ),
                    ] {
                        if let Some(v) = v {
                            attr(l, 6, k, Any::Text(v));
                        }
                    }
                    for (k, v) in [
                        ("status_code", r.status_code),
                        ("attempt", r.attempt),
                        ("duration_ms", r.duration_ms),
                        ("input_tokens", r.input),
                        ("output_tokens", r.output),
                        ("cache_read_tokens", r.cache_read),
                        ("cache_creation_tokens", r.cache_create),
                        ("cache_creation_1h_tokens", r.cache_create_1h),
                    ] {
                        if let Some(v) = v {
                            attr(l, 6, k, Any::Int(v));
                        }
                    }
                    if let Some(c) = r.cost_usd {
                        attr(l, 6, "cost_usd", Any::Double(c));
                    }
                },
            );
        }
        for t in tools {
            let rejected = t.outcome == Outcome::Rejected;
            let name = if rejected {
                "tool_decision"
            } else {
                "tool_result"
            };
            event(
                scope,
                name,
                t.at,
                &t.session_id,
                t.prompt_id.as_deref(),
                |l| {
                    attr(l, 6, "tool_name", Any::Text(&t.tool));
                    let source = t.decision_source.map(DecisionSource::as_str);
                    let source_key = if rejected {
                        attr(l, 6, "decision", Any::Text("reject"));
                        "source"
                    } else {
                        let ok = t.outcome == Outcome::Ok;
                        attr(
                            l,
                            6,
                            "success",
                            Any::Text(if ok { "true" } else { "false" }),
                        );
                        "decision_source"
                    };
                    if let Some(s) = source {
                        attr(l, 6, source_key, Any::Text(s));
                    }
                    if let Some(d) = t.duration_ms {
                        attr(l, 6, "duration_ms", Any::Int(d));
                    }
                },
            );
        }
    })
}

/// The reduced counters, as the delta sums they arrived as.
pub fn metrics(points: &[MetricPoint]) -> Vec<u8> {
    envelope("claude-code", |scope| {
        for m in Metric::ALL {
            let mut points = points.iter().filter(|p| p.metric == *m).peekable();
            if points.peek().is_none() {
                continue;
            }
            let (name, unit) = m.instrument();
            scope.message(2, |w| {
                w.text(1, name);
                w.text(3, unit);
                w.message(7, |sum| {
                    for p in points {
                        sum.message(1, |dp| {
                            dp.fixed64(2, nanos(p.started_at.unwrap_or(p.at)));
                            dp.fixed64(3, nanos(p.at));
                            dp.double(4, p.value);
                            attr(dp, 7, "session.id", Any::Text(&p.session_id));
                            if let Some(k) = p.kind {
                                let key = match k {
                                    Kind::Accept | Kind::Reject => "decision",
                                    _ => "type",
                                };
                                attr(dp, 7, key, Any::Text(k.as_str()));
                            }
                            if let Some(m) = &p.model {
                                attr(dp, 7, "model", Any::Text(m));
                            }
                        });
                    }
                    sum.varint(2, super::decode::DELTA);
                    sum.varint(3, 1);
                });
            });
        }
    })
}

/// One of dira's own metrics.
#[derive(Debug, Clone, PartialEq)]
pub struct DiraMetric {
    /// Always under `dira.`, never `claude_code.`.
    pub name: &'static str,
    pub description: &'static str,
    pub unit: &'static str,
    pub shape: Shape,
    pub points: Vec<DiraPoint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// A total since the start of the day. Not monotonic: a late event or a
    /// corrected meeting can lower it.
    DayTotal,
    Gauge,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DiraPoint {
    pub value: f64,
    pub attrs: Vec<(&'static str, String)>,
}

pub fn dira_metrics(
    list: &[DiraMetric],
    day_start: OffsetDateTime,
    now: OffsetDateTime,
) -> Vec<u8> {
    envelope("dira", |scope| {
        for m in list.iter().filter(|m| !m.points.is_empty()) {
            scope.message(2, |w| {
                w.text(1, m.name);
                w.text(2, m.description);
                w.text(3, m.unit);
                let points = |data: &mut Writer| {
                    for p in &m.points {
                        data.message(1, |dp| {
                            dp.fixed64(2, nanos(day_start));
                            dp.fixed64(3, nanos(now));
                            dp.double(4, p.value);
                            for (k, v) in &p.attrs {
                                attr(dp, 7, k, Any::Text(v));
                            }
                        });
                    }
                };
                match m.shape {
                    Shape::Gauge => w.message(5, points),
                    Shape::DayTotal => w.message(7, |sum| {
                        points(sum);
                        sum.varint(2, 2); // cumulative
                    }),
                }
            });
        }
    })
}

#[cfg(test)]
mod tests {
    use super::super::decode::{decode, Encoding};
    use super::super::reduce::{reduce, Source};
    use super::super::Signal;
    use super::*;

    /// What a target receives reduces to the rows it was built from.
    #[test]
    fn the_reduced_export_reads_back_as_the_same_rows() {
        let now = OffsetDateTime::from_unix_timestamp(1_798_064_800).unwrap();
        let request = ApiRequest {
            id: String::new(),
            at: now,
            session_id: "s1".into(),
            prompt_id: Some("p1".into()),
            request_id: Some("req_1".into()),
            model: Some("claude-haiku-5-5".into()),
            source: Some(Source::Main),
            outcome: Outcome::Ok,
            status_code: None,
            attempt: None,
            duration_ms: Some(603),
            input: Some(2),
            output: Some(77),
            cache_read: Some(13_891),
            cache_create: Some(11_723),
            cache_create_1h: Some(11_723),
            fast: true,
            cost_usd: Some(0.0025),
        };
        let failed = ApiRequest {
            outcome: Outcome::Error,
            ..request.clone()
        };
        let error = ApiRequest {
            input: None,
            output: None,
            cache_read: None,
            cache_create: None,
            cache_create_1h: None,
            cost_usd: None,
            status_code: Some(529),
            ..failed.clone()
        };
        let requests = [request, failed, error];
        let call = |outcome| ToolCall {
            id: String::new(),
            at: now,
            session_id: "s1".into(),
            prompt_id: None,
            tool: "Bash".into(),
            outcome,
            decision_source: Some(DecisionSource::Config),
            duration_ms: (outcome != Outcome::Rejected).then_some(37),
            use_id: None,
        };
        let tools = [Outcome::Ok, Outcome::Error, Outcome::Rejected].map(call);
        let body = logs(&requests, &tools);
        let mut back = reduce(
            &decode(Signal::Logs, Encoding::Protobuf, &body).unwrap(),
            now,
        );
        back.requests.iter_mut().for_each(|r| r.id.clear());
        back.tools.iter_mut().for_each(|t| t.id.clear());
        assert_eq!(back.requests, requests);
        assert_eq!(back.tools, tools);

        let point = |metric, kind, model: Option<&str>| MetricPoint {
            id: String::new(),
            at: now,
            started_at: Some(now - time::Duration::seconds(60)),
            session_id: "s1".into(),
            metric,
            kind,
            model: model.map(str::to_string),
            value: 1.5,
        };
        let points = [
            point(Metric::Tokens, Some(Kind::CacheRead), Some("m")),
            point(Metric::EditDecisions, Some(Kind::Accept), None),
            point(Metric::ActiveTime, Some(Kind::Cli), None),
        ];
        let body = metrics(&points);
        let back = reduce(
            &decode(Signal::Metrics, Encoding::Protobuf, &body).unwrap(),
            now,
        );
        for p in &points {
            assert!(back.points.iter().any(|b| MetricPoint {
                id: String::new(),
                ..b.clone()
            } == *p));
        }
        assert_eq!(back.points.len(), 3);
    }
}
