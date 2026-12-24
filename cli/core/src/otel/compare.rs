//! What the harness's telemetry says against what its transcripts say.
//!
//! Both describe the same API requests and are joined on `request_id`. The
//! difference is split into named reasons, and the reasons always add up to it.

use super::reduce::{ApiRequest, Outcome, Source};
use crate::tokens::{pricing_family, TokenTurn};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use time::OffsetDateTime;

/// A `token_usage` row: one request as the transcript records it.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptRequest {
    pub session_id: String,
    pub turn: TokenTurn,
    pub est_cost_usd: f64,
}

#[derive(Debug, Default)]
pub struct Input {
    pub telemetry: Vec<ApiRequest>,
    pub transcript: Vec<TranscriptRequest>,
    /// When each session's telemetry began, over all time.
    pub telemetry_since: HashMap<String, OffsetDateTime>,
    /// Sessions dira captured by hook or transcript, over all time.
    pub captured: HashSet<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Amount {
    pub requests: u64,
    pub tokens: i64,
    pub cost_usd: f64,
}

impl Amount {
    fn add(&mut self, tokens: i64, cost_usd: f64) {
        self.requests += 1;
        self.tokens += tokens;
        self.cost_usd += cost_usd;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// The transcript's session sent no telemetry at all.
    SessionWithoutTelemetry,
    /// The request came before the session's first telemetry.
    BeforeTelemetry,
    /// The transcript line has no request id to join on.
    NoRequestId,
    /// Telemetry was on, and this request is not in it.
    MissingTelemetry,
    /// Telemetry from a session dira's hooks never reported.
    SessionNotCaptured,
    /// A failed, cancelled or refused request. Transcripts leave those out.
    Failed,
    /// A key, quota or model check, or other request the harness makes for itself.
    Background,
    /// A finished conversation or subagent request the transcript does not have (yet).
    NotInTranscript,
    /// The same request logged again. Each event is a real attempt.
    LoggedAgain,
    /// The two sources give different token counts for one request.
    CountsDiffer,
    /// The two sources agree on how much was cached and not on how much of it
    /// for an hour, which costs more.
    OneHourCache,
    /// Fast mode has its own price.
    FastMode,
    /// dira has no price for the model and used a stand-in.
    UnpricedModel,
    /// The harness gave no cost.
    NoCost,
    /// The harness's price differs from dira's table in some other way.
    OtherPrice,
}

/// One reason, with what it adds to telemetry minus transcript.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Explained {
    pub reason: Reason,
    #[serde(flatten)]
    pub amount: Amount,
}

/// Claude Code's own active time beside dira's, over the same sessions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ActiveTime {
    pub sessions: u64,
    pub telemetry_user_seconds: i64,
    pub telemetry_agent_seconds: i64,
    pub dira_human_seconds: i64,
    pub dira_agent_seconds: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Comparison {
    pub telemetry: Amount,
    pub transcript: Amount,
    /// Requests both sources have.
    pub matched: u64,
    /// Of those, how many agree on every token count.
    pub identical: u64,
    pub reasons: Vec<Explained>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_time: Option<ActiveTime>,
}

fn counts(r: &ApiRequest) -> [i64; 4] {
    [r.input, r.output, r.cache_read, r.cache_create].map(|n| n.unwrap_or(0))
}

fn tokens(c: [i64; 4]) -> i64 {
    c.iter().sum()
}

/// The transcript's request with telemetry's counts in place of its own, to be
/// priced by the same code.
fn recounted(turn: &TokenTurn, r: &ApiRequest) -> TokenTurn {
    let n = |v: Option<i64>| v.unwrap_or(0).max(0) as u64;
    TokenTurn {
        input: n(r.input),
        output: n(r.output),
        cache_read: n(r.cache_read),
        cache_create: n(r.cache_create),
        cache_create_1h: n(r.cache_create_1h),
        ..turn.clone()
    }
}

pub fn compare(input: &Input) -> Comparison {
    let mut out = Comparison::default();
    let mut reasons: BTreeMap<Reason, Amount> = BTreeMap::new();
    let mut explain = |reason: Reason, tokens: i64, cost: f64| {
        reasons.entry(reason).or_default().add(tokens, cost);
    };

    let mut by_request: BTreeMap<&str, Vec<&ApiRequest>> = BTreeMap::new();
    let mut alone: Vec<&ApiRequest> = Vec::new();
    for r in &input.telemetry {
        out.telemetry
            .add(tokens(counts(r)), r.cost_usd.unwrap_or(0.0));
        match r.request_id.as_deref() {
            Some(id) => by_request.entry(id).or_default().push(r),
            None => alone.push(r),
        }
    }

    for t in &input.transcript {
        let turn = &t.turn;
        let theirs =
            [turn.input, turn.output, turn.cache_read, turn.cache_create].map(|n| n as i64);
        out.transcript.add(tokens(theirs), t.est_cost_usd);
        let group = turn
            .request_id
            .as_deref()
            .and_then(|id| by_request.remove(id));
        let Some(mut group) = group else {
            let since = input.telemetry_since.get(&t.session_id);
            let at =
                OffsetDateTime::parse(&turn.at, &time::format_description::well_known::Rfc3339);
            let reason = match (since, &turn.request_id, at) {
                (None, _, _) => Reason::SessionWithoutTelemetry,
                (Some(since), _, Ok(at)) if at < *since => Reason::BeforeTelemetry,
                (_, None, _) => Reason::NoRequestId,
                _ => Reason::MissingTelemetry,
            };
            explain(reason, -tokens(theirs), -t.est_cost_usd);
            continue;
        };

        // The event that finished the request is the transcript's counterpart.
        group.sort_by_key(|r| (r.outcome == Outcome::Ok, tokens(counts(r)), r.at));
        let main = group.pop().expect("a group has at least one event");
        for again in group {
            explain(
                Reason::LoggedAgain,
                tokens(counts(again)),
                again.cost_usd.unwrap_or(0.0),
            );
        }

        out.matched += 1;
        let ours = counts(main);
        let recounted = recounted(turn, main);
        let extra = recounted.est_cost_usd() - turn.est_cost_usd();
        let priced = t.est_cost_usd + extra;
        if ours != theirs {
            explain(Reason::CountsDiffer, tokens(ours) - tokens(theirs), extra);
        } else {
            out.identical += 1;
            if recounted.cache_create_1h != turn.cache_create_1h {
                explain(Reason::OneHourCache, 0, extra);
            }
        }
        let Some(cost) = main.cost_usd else {
            explain(Reason::NoCost, 0, -priced);
            continue;
        };
        let rest = cost - priced;
        let reason = match () {
            () if rest == 0.0 => continue,
            () if main.fast => Reason::FastMode,
            () if pricing_family(&turn.model).is_none() => Reason::UnpricedModel,
            () => Reason::OtherPrice,
        };
        explain(reason, 0, rest);
    }

    for r in by_request.into_values().flatten().chain(alone) {
        let reason = match (r.outcome, r.source) {
            _ if !input.captured.contains(&r.session_id) => Reason::SessionNotCaptured,
            (o, _) if o != Outcome::Ok => Reason::Failed,
            (_, Some(Source::Check | Source::Other)) => Reason::Background,
            _ => Reason::NotInTranscript,
        };
        explain(reason, tokens(counts(r)), r.cost_usd.unwrap_or(0.0));
    }

    out.reasons = reasons
        .into_iter()
        .map(|(reason, amount)| Explained { reason, amount })
        // Float noise, not a price.
        .filter(|e| e.reason != Reason::OtherPrice || e.amount.cost_usd.abs() > 1e-7)
        .collect();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const MODEL: &str = "claude-haiku-5-5";

    fn at(secs: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_798_000_000 + secs).unwrap()
    }

    fn event(request: &str, secs: i64) -> ApiRequest {
        ApiRequest {
            id: format!("{request}-{secs}"),
            at: at(secs),
            session_id: "s1".into(),
            prompt_id: None,
            request_id: Some(request.into()),
            model: Some(MODEL.into()),
            source: Some(Source::Main),
            outcome: Outcome::Ok,
            status_code: None,
            attempt: None,
            duration_ms: None,
            input: Some(2),
            output: Some(77),
            cache_read: Some(13_891),
            cache_create: Some(11_723),
            cache_create_1h: Some(11_723),
            fast: false,
            cost_usd: Some(0.00252221),
        }
    }

    fn line(request: Option<&str>, secs: i64) -> TranscriptRequest {
        let turn = TokenTurn {
            id: format!("line-{secs}"),
            request_id: request.map(str::to_string),
            at: at(secs)
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap(),
            model: MODEL.into(),
            input: 2,
            output: 77,
            cache_read: 13_891,
            cache_create: 11_723,
            cache_create_1h: 11_723,
            cwd: None,
        };
        TranscriptRequest {
            session_id: "s1".into(),
            est_cost_usd: turn.est_cost_usd(),
            turn,
        }
    }

    fn input(telemetry: Vec<ApiRequest>, transcript: Vec<TranscriptRequest>) -> Input {
        Input {
            telemetry_since: [("s1".to_string(), at(0))].into(),
            captured: ["s1".to_string()].into(),
            telemetry,
            transcript,
        }
    }

    fn reasons(c: &Comparison) -> Vec<Reason> {
        c.reasons.iter().map(|e| e.reason).collect()
    }

    /// The numbers of a real 2.1.357 request: dira's estimate is Claude Code's
    /// own figure, so there is nothing to explain.
    #[test]
    fn a_real_request_agrees_on_tokens_and_cost() {
        let c = compare(&input(vec![event("r1", 1)], vec![line(Some("r1"), 1)]));
        assert_eq!((c.matched, c.identical), (1, 1));
        assert_eq!(c.telemetry.tokens, c.transcript.tokens);
        assert!((c.telemetry.cost_usd - c.transcript.cost_usd).abs() < 1e-9);
        assert_eq!(c.reasons, []);
    }

    #[test]
    fn a_transcript_that_does_not_mark_one_hour_writes_is_explained() {
        let mut l = line(Some("r1"), 1);
        l.turn.cache_create_1h = 0;
        l.est_cost_usd = l.turn.est_cost_usd();
        let c = compare(&input(vec![event("r1", 1)], vec![l]));
        assert_eq!(c.identical, 1);
        assert_eq!(reasons(&c), [Reason::OneHourCache]);
        let gap = c.telemetry.cost_usd - c.transcript.cost_usd;
        assert!(gap > 0.0 && (c.reasons[0].amount.cost_usd - gap).abs() < 1e-9);
    }

    #[test]
    fn a_request_logged_twice_counts_twice_and_is_explained() {
        let mut first = event("r1", 1);
        first.outcome = Outcome::Error;
        first.output = Some(5);
        let c = compare(&input(
            vec![first, event("r1", 2)],
            vec![line(Some("r1"), 2)],
        ));
        assert_eq!(c.telemetry.requests, 2);
        assert_eq!(c.identical, 1, "the finished event is the counterpart");
        assert!(reasons(&c).contains(&Reason::LoggedAgain));
    }

    #[test]
    fn each_one_sided_request_says_why() {
        let mut check = event("r2", 1);
        check.source = Some(Source::Check);
        let mut failed = event("r3", 1);
        failed.outcome = Outcome::Error;
        let mut stranger = event("r4", 1);
        stranger.session_id = "elsewhere".into();
        let mut silent = line(Some("r6"), 1);
        silent.session_id = "no-telemetry".into();
        let c = compare(&input(
            vec![check, failed, stranger, event("r5", 1)],
            vec![
                silent,
                line(Some("r7"), -5),
                line(None, 5),
                line(Some("r8"), 5),
            ],
        ));
        assert_eq!(
            reasons(&c),
            [
                Reason::SessionWithoutTelemetry,
                Reason::BeforeTelemetry,
                Reason::NoRequestId,
                Reason::MissingTelemetry,
                Reason::SessionNotCaptured,
                Reason::Failed,
                Reason::Background,
                Reason::NotInTranscript,
            ]
        );
    }

    proptest! {
        /// Whatever the two sides hold, the reasons add up to the difference.
        #[test]
        fn the_reasons_add_up(
            ev in proptest::collection::vec((0u8..6, 0i64..9, 0i64..5000, 0i64..900, any::<bool>(), any::<bool>(), proptest::option::of(0.0f64..2.0)), 0..25),
            li in proptest::collection::vec((0u8..8, -3i64..9, 0u64..5000), 0..8),
        ) {
            let telemetry = ev.iter().map(|(r, t, out, hour, ok, fast, cost)| ApiRequest {
                output: Some(*out), cache_create_1h: Some(*hour), fast: *fast, cost_usd: *cost,
                outcome: if *ok { Outcome::Ok } else { Outcome::Error },
                request_id: (*r > 0).then(|| format!("r{r}")),
                ..event("x", *t)
            }).collect();
            let mut seen = HashSet::new();
            let transcript = li.iter().filter(|(r, ..)| *r == 0 || seen.insert(*r)).map(|(r, t, out)| {
                let request = format!("r{r}");
                let mut l = line((*r > 0).then_some(request.as_str()), *t);
                l.turn.output = *out;
                l.est_cost_usd = l.turn.est_cost_usd();
                l
            }).collect();
            let c = compare(&input(telemetry, transcript));
            let tokens: i64 = c.reasons.iter().map(|e| e.amount.tokens).sum();
            let cost: f64 = c.reasons.iter().map(|e| e.amount.cost_usd).sum();
            prop_assert_eq!(tokens, c.telemetry.tokens - c.transcript.tokens);
            prop_assert!((cost - (c.telemetry.cost_usd - c.transcript.cost_usd)).abs() < 1e-6);
        }
    }
}
