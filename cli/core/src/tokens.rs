//! Token-usage capture from harness transcripts + a bundled cost estimator.
//!
//! Claude Code writes a JSONL transcript per session; each assistant turn carries
//! a `message.usage` block with input/output and cache token counts. A response
//! is written as one line per content block, each repeating the usage of the
//! whole request, so we parse them into one [`TokenTurn`] per API request
//! (DIRASH-0084). Capture is idempotent: re-reading the transcript never
//! double-counts.
//!
//! Cost is **always an estimate** from the bundled per-model pricing table — a
//! label, never a billing base (the contract keeps compute out of money).

use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// One API request's token usage. `id` is the uuid of the first transcript line
/// seen for it, and the wire id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenTurn {
    pub id: String,
    /// The provider's request id (`req_…`), or the message id (`msg_…`) where
    /// the transcript records no request id. `None` when the harness has
    /// neither, and then `id` alone identifies the row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub at: String,
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_create: u64,
    /// How many of `cache_create` were written for one hour, at a higher price.
    /// Part of that count, never on top of it. 0 when the harness does not say.
    #[serde(default)]
    pub cache_create_1h: u64,
    /// The working directory the harness recorded ON THIS LINE (Claude Code writes
    /// `cwd` on every `type:"assistant"` line). Capture-time provenance only —
    /// resolved to a project by the daemon, never persisted or synced. `None` for
    /// harnesses whose transcript has no per-line cwd (grok's ACP envelopes carry
    /// it only in the session path, and decoding that encoding is unverified).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

impl TokenTurn {
    /// Merge another reading of the same request. Usage only grows while a
    /// response streams, so the larger count of each kind is the later one.
    pub fn absorb(&mut self, other: &TokenTurn) {
        self.input = self.input.max(other.input);
        self.output = self.output.max(other.output);
        self.cache_read = self.cache_read.max(other.cache_read);
        self.cache_create = self.cache_create.max(other.cache_create);
        self.cache_create_1h = self.cache_create_1h.max(other.cache_create_1h);
    }

    /// Estimated USD cost for this turn under the bundled pricing table.
    pub fn est_cost_usd(&self) -> f64 {
        let p = pricing_for(&self.model);
        let one_hour = self.cache_create_1h.min(self.cache_create);
        (self.input as f64 * p.input
            + self.output as f64 * p.output
            + self.cache_read as f64 * p.cache_read
            + (self.cache_create - one_hour) as f64 * p.cache_write
            + one_hour as f64 * p.cache_write_1h)
            / 1_000_000.0
    }
}

/// Per-million-token USD prices for a model family.
#[derive(Debug, Clone, Copy)]
pub struct ModelPricing {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub cache_write_1h: f64,
}

/// The fallback when the bundled table has no entry — mid-market sonnet shape,
/// so an unknown model still renders a plausible label rather than nothing.
/// Always paired with [`warn_if_unpriced`] so the guess is visible.
const FALLBACK: ModelPricing = ModelPricing {
    input: 3.0,
    output: 15.0,
    cache_read: 0.3,
    cache_write: 3.75,
    cache_write_1h: 6.0,
};

/// Which bundled table key a model id resolves to, or `None` when nothing
/// matched and [`FALLBACK`] is being used.
///
/// Exposed so an unpriced model can be *noticed*: a cost label must always
/// render, but silently pricing an unknown model at fallback rates is
/// indistinguishable from pricing a known one correctly.
pub fn pricing_family(model: &str) -> Option<&'static str> {
    crate::pricing::resolve(model).map(|(k, _)| k)
}

/// Log once per process for each model with no bundled price, so a silent
/// fallback-rate estimate leaves a trace. Advisory only — never affects the
/// value returned by [`pricing_for`].
pub fn warn_if_unpriced(model: &str) {
    if pricing_family(model).is_some() {
        return;
    }
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(Default::default);
    let mut guard = match seen.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if guard.insert(model.to_string()) {
        tracing::info!(
            model = %model,
            "tokens: no bundled pricing for this model — cost estimated at fallback rates"
        );
    }
}

/// Bundled, approximate pricing by model (USD per million tokens). These are
/// estimates for the compute *label* only — see the module docs and
/// [`crate::pricing`] for where the table comes from and why it may drift.
pub fn pricing_for(model: &str) -> ModelPricing {
    crate::pricing::resolve(model)
        .map(|(_, p)| ModelPricing {
            input: p.input,
            output: p.output,
            cache_read: p.cache_read,
            cache_write: p.cache_write,
            cache_write_1h: p.cache_write_1h,
        })
        .unwrap_or(FALLBACK)
}

/// Parse a Claude Code transcript (JSONL) into token usage, one record per API
/// request, in the order the requests first appear. Lines that don't parse,
/// aren't assistant turns, or lack usage are skipped.
pub fn parse_transcript_usage(jsonl: &str) -> Vec<TokenTurn> {
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut out: Vec<TokenTurn> = Vec::new();
    for line in jsonl.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("type").and_then(|t| t.as_str()) != Some("assistant") {
            continue;
        }
        let msg = match v.get("message") {
            Some(m) => m,
            None => continue,
        };
        let usage = match msg.get("usage") {
            Some(u) => u,
            None => continue,
        };
        let id = match v.get("uuid").and_then(|u| u.as_str()) {
            Some(s) => s.to_string(),
            None => continue,
        };
        let text = |v: Option<&serde_json::Value>| {
            v.and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let request_id = text(v.get("requestId")).or_else(|| text(msg.get("id")));
        let at = v
            .get("timestamp")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();
        let model = msg
            .get("model")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown")
            .to_string();
        let u = |k: &str| usage.get(k).and_then(|n| n.as_u64()).unwrap_or(0);
        let cache_create = u("cache_creation_input_tokens");
        let cache_create_1h = usage
            .pointer("/cache_creation/ephemeral_1h_input_tokens")
            .and_then(|n| n.as_u64())
            .unwrap_or(0)
            .min(cache_create);
        // Per-turn cwd (issue #93): Claude Code stamps every assistant line with
        // the cwd it was written from, so this is the turn's OWN provenance, not
        // the cwd of whichever event later triggers the capture pass. An empty
        // string is treated the same as absent — never a meaningful cwd.
        let cwd = v
            .get("cwd")
            .and_then(|c| c.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let turn = TokenTurn {
            id,
            request_id,
            at,
            model,
            input: u("input_tokens"),
            output: u("output_tokens"),
            cache_read: u("cache_read_input_tokens"),
            cache_create,
            cache_create_1h,
            cwd,
        };
        let key = turn.request_id.as_ref().unwrap_or(&turn.id).clone();
        match seen.entry(key) {
            std::collections::hash_map::Entry::Occupied(at) if turn.request_id.is_some() => {
                out[*at.get()].absorb(&turn);
            }
            // The same line again.
            std::collections::hash_map::Entry::Occupied(_) => {}
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(out.len());
                out.push(turn);
            }
        }
    }
    out
}

/// What a Claude transcript says started its session (DIRASH-0046).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptTrigger {
    pub trigger: dira_contract::SessionTrigger,
    /// A syntactically valid `scheduled-tasks/<slug>` slug found in the first
    /// triggered turn. NOT yet trustworthy: it is only ever kept after
    /// [`verified_task_slug`] confirms the directory exists.
    pub slug_candidate: Option<String>,
}

/// Is `s` a scheduled-task slug: `[a-z0-9][a-z0-9_-]{0,63}`?
pub fn is_task_slug(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

/// The first `scheduled-tasks/<slug>` in `text` whose slug is valid. The run
/// after the marker is taken through `[A-Za-z0-9._-]` and validated whole, so
/// `../x`, `Upper` or `a.b` yield nothing rather than a trimmed lookalike.
fn first_task_slug(text: &str) -> Option<String> {
    const MARKER: &str = "scheduled-tasks/";
    let mut rest = text;
    while let Some(i) = rest.find(MARKER) {
        rest = &rest[i + MARKER.len()..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-'))
            .unwrap_or(rest.len());
        if is_task_slug(&rest[..end]) {
            return Some(rest[..end].to_string());
        }
    }
    None
}

/// Does this `user` record say a schedule fired the turn? Reads two metadata
/// fields only.
fn is_scheduled_record(v: &serde_json::Value) -> bool {
    v.get("turnOrigin").and_then(|t| t.as_str()) == Some("scheduled")
        || v.get("origin")
            .and_then(|o| o.get("subkind"))
            .and_then(|k| k.as_str())
            == Some("scheduled-trigger")
}

/// Derive-then-drop (DIRASH-0041, DIRASH-0046): find out whether a Claude
/// transcript tail starts with a scheduled run and, if so, which task slug its
/// first triggered turn names. Reads the origin metadata of `user` records, and
/// that one record's message text only to match the slug. The text is never
/// returned, stored or logged.
pub fn parse_transcript_trigger(jsonl: &str) -> Option<TranscriptTrigger> {
    for line in jsonl.lines() {
        // Cheap prefilter: the transcript is large and almost none of it is
        // scheduled. Both signals contain this word.
        if !line.contains("scheduled") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        if v.get("type").and_then(|t| t.as_str()) != Some("user") || !is_scheduled_record(&v) {
            continue;
        }
        let content = v.get("message").and_then(|m| m.get("content"));
        let slug_candidate = match content {
            Some(serde_json::Value::String(s)) => first_task_slug(s),
            Some(serde_json::Value::Array(parts)) => parts
                .iter()
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .find_map(first_task_slug),
            _ => None,
        };
        return Some(TranscriptTrigger {
            trigger: dira_contract::SessionTrigger::Scheduled,
            slug_candidate,
        });
    }
    None
}

/// Where Claude Desktop keeps its scheduled tasks, under `home`.
pub fn scheduled_tasks_root(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".claude").join("scheduled-tasks")
}

/// Keep `candidate` only if it is a valid slug AND names an existing directory
/// under `tasks_root`. This is what stops prompt text from becoming a name.
pub fn verified_task_slug(tasks_root: &std::path::Path, candidate: &str) -> Option<String> {
    (is_task_slug(candidate) && tasks_root.join(candidate).is_dir()).then(|| candidate.to_string())
}

/// Parse a grok-build session transcript (`~/.grok/sessions/<encoded-cwd>/<id>/updates.jsonl`,
/// JSONL) into per-turn token usage.
///
/// Each line is an envelope `{"timestamp": <unix_secs>, "method": "...", "params": {...}}`.
/// Only lines where `method == "_x.ai/session/update"` and
/// `params.update.sessionUpdate == "turn_completed"` carry usage; per-turn usage is
/// otherwise absent from the file entirely. `params.update.usage` is itself optional
/// (omitted on some error/cancel paths) — such lines are skipped rather than treated
/// as zero usage. Lines that don't parse, aren't turn-completion records, or lack
/// usage are skipped.
///
/// Idempotency key: `params._meta.eventId` when present, else
/// `grok:{prompt_id}:{envelope timestamp}` built from `update.prompt_id` and the
/// envelope's `timestamp`. A line with neither is skipped — there's no stable key to
/// dedup or upsert by. De-duplicated by that id within a single parse call.
pub fn parse_grok_updates_usage(jsonl: &str) -> Vec<TokenTurn> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for line in jsonl.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("method").and_then(|m| m.as_str()) != Some("_x.ai/session/update") {
            continue;
        }
        let Some(params) = v.get("params") else {
            continue;
        };
        let Some(update) = params.get("update") else {
            continue;
        };
        if update.get("sessionUpdate").and_then(|s| s.as_str()) != Some("turn_completed") {
            continue;
        }
        let Some(usage) = update.get("usage").filter(|u| u.is_object()) else {
            continue; // usage is optional (error/cancel paths) — skip, never zero
        };

        let envelope_ts = v.get("timestamp").and_then(|t| t.as_i64());
        // `_meta` rides inside `params` (the ACP notification), not the envelope.
        let meta = params.get("_meta");
        let event_id = meta
            .and_then(|m| m.get("eventId"))
            .and_then(|e| e.as_str())
            .map(|s| s.to_string());
        let prompt_id = update.get("prompt_id").and_then(|p| p.as_str());
        let id = match (&event_id, prompt_id, envelope_ts) {
            (Some(id), _, _) => id.clone(),
            (None, Some(pid), Some(ts)) => format!("grok:{pid}:{ts}"),
            _ => continue, // no stable key to dedup or upsert by
        };
        if !seen.insert(id.clone()) {
            continue;
        }

        let at = meta
            .and_then(|m| m.get("agentTimestampMs"))
            .and_then(|ms| ms.as_i64())
            .and_then(|ms| OffsetDateTime::from_unix_timestamp_nanos(ms as i128 * 1_000_000).ok())
            .or_else(|| envelope_ts.and_then(|ts| OffsetDateTime::from_unix_timestamp(ts).ok()))
            .and_then(|t| t.format(&Rfc3339).ok())
            .unwrap_or_default();

        let u64_of =
            |obj: &serde_json::Value, k: &str| obj.get(k).and_then(|n| n.as_u64()).unwrap_or(0);
        // TokenTurn.input follows Claude semantics of non-cached input tokens; grok's
        // inputTokens includes cache reads, so we subtract them out here.
        // reasoningTokens are informational only and not separately priced.
        let model_usage = usage
            .get("modelUsage")
            .and_then(|m| m.as_object())
            .filter(|m| !m.is_empty());
        if let Some(model_usage) = model_usage {
            for (model, m) in model_usage {
                let input_tokens = u64_of(m, "inputTokens");
                let cache_read = u64_of(m, "cachedReadTokens");
                out.push(TokenTurn {
                    id: format!("{id}:{model}"),
                    request_id: None,
                    at: at.clone(),
                    model: model.clone(),
                    input: input_tokens.saturating_sub(cache_read),
                    output: u64_of(m, "outputTokens"),
                    cache_read,
                    cache_create: 0,
                    cache_create_1h: 0,
                    // Grok's cwd lives only in the session PATH
                    // (`~/.grok/sessions/<encoded-cwd>/<id>/updates.jsonl`), not in
                    // any per-line field. Decoding that encoding is unverified
                    // guesswork (issue #93) — pinned to `None` until it's real.
                    cwd: None,
                });
            }
        } else {
            let input_tokens = u64_of(usage, "inputTokens");
            let cache_read = u64_of(usage, "cachedReadTokens");
            out.push(TokenTurn {
                id,
                request_id: None,
                at,
                model: "grok".to_string(),
                input: input_tokens.saturating_sub(cache_read),
                output: u64_of(usage, "outputTokens"),
                cache_read,
                cache_create: 0,
                cache_create_1h: 0,
                cwd: None, // see the model_usage branch above
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
{"type":"user","uuid":"u1","message":{"role":"user"}}
{"type":"assistant","uuid":"a1","timestamp":"2026-06-27T15:18:07.732Z","message":{"model":"claude-opus-4-8","usage":{"input_tokens":2,"output_tokens":1120,"cache_read_input_tokens":344876,"cache_creation_input_tokens":3751}}}
not-json
{"type":"assistant","uuid":"a1","timestamp":"2026-06-27T15:18:09Z","message":{"model":"claude-opus-4-8","usage":{"input_tokens":5,"output_tokens":5}}}
{"type":"assistant","uuid":"a2","timestamp":"2026-06-27T15:20:00Z","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":1000,"output_tokens":2000}}}
"#;

    #[test]
    fn parses_assistant_usage_dedup_by_uuid() {
        let turns = parse_transcript_usage(SAMPLE);
        assert_eq!(turns.len(), 2, "user/malformed skipped, a1 deduped");
        assert_eq!(turns[0].id, "a1");
        assert_eq!(turns[0].input, 2);
        assert_eq!(turns[0].output, 1120);
        assert_eq!(turns[0].cache_read, 344876);
        assert_eq!(turns[0].cache_create, 3751);
        assert_eq!(turns[1].id, "a2");
        assert_eq!(turns[1].model, "claude-sonnet-4-6");
    }

    /// Claude Code writes one line per content block and repeats the request's
    /// usage on each (DIRASH-0084). Shapes are from a real transcript, values
    /// synthetic. Keyed by line, this counted request `a` three times.
    #[test]
    fn a_request_written_as_several_lines_counts_once() {
        let line = |uuid: &str, ids: &str, msg: &str, output: u64| {
            format!(
                r#"{{"type":"assistant","uuid":"{uuid}",{ids}"timestamp":"2026-12-23T10:00:00Z","message":{{{msg}"model":"claude-opus-5","usage":{{"input_tokens":2,"output_tokens":{output},"cache_read_input_tokens":1000,"cache_creation_input_tokens":10}}}}}}"#
            )
        };
        let jsonl = [
            line("a1", r#""requestId":"req_a","#, r#""id":"msg_a","#, 539),
            line("a2", r#""requestId":"req_a","#, r#""id":"msg_a","#, 539),
            line("b1", r#""requestId":"req_b","#, r#""id":"msg_b","#, 1),
            line("a3", r#""requestId":"req_a","#, r#""id":"msg_a","#, 539),
            // Usage that grew while the response streamed: the last word wins.
            line("b2", r#""requestId":"req_b","#, r#""id":"msg_b","#, 80),
            // No request id recorded: the message id does the same job.
            line("c1", "", r#""id":"msg_c","#, 5),
            line("c2", "", r#""id":"msg_c","#, 5),
            // Neither: every line stands alone.
            line("d1", "", "", 4),
            line("d2", "", "", 4),
        ]
        .join("\n");
        let turns = parse_transcript_usage(&jsonl);
        let got: Vec<(&str, Option<&str>, u64)> = turns
            .iter()
            .map(|t| (t.id.as_str(), t.request_id.as_deref(), t.output))
            .collect();
        assert_eq!(
            got,
            [
                ("a1", Some("req_a"), 539),
                ("b1", Some("req_b"), 80),
                ("c1", Some("msg_c"), 5),
                ("d1", None, 4),
                ("d2", None, 4),
            ]
        );
        assert_eq!(turns.iter().map(|t| t.cache_read).sum::<u64>(), 5000);
    }

    /// Issue #93: the transcript's own per-line `cwd` must be parsed, absent
    /// and empty-string both collapse to `None`, and everything else on the
    /// line is unaffected by whether `cwd` is present.
    #[test]
    fn per_turn_cwd_is_parsed_absent_and_empty_both_yield_none() {
        let sample = r#"
{"type":"assistant","uuid":"with-cwd","timestamp":"2026-06-27T15:18:07.732Z","cwd":"/Users/dev/api","message":{"model":"claude-opus-4-8","usage":{"input_tokens":2,"output_tokens":10,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}
{"type":"assistant","uuid":"no-cwd","timestamp":"2026-06-27T15:18:08Z","message":{"model":"claude-opus-4-8","usage":{"input_tokens":2,"output_tokens":10,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}
{"type":"assistant","uuid":"empty-cwd","timestamp":"2026-06-27T15:18:09Z","cwd":"","message":{"model":"claude-opus-4-8","usage":{"input_tokens":2,"output_tokens":10,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}
"#;
        let turns = parse_transcript_usage(sample);
        assert_eq!(turns.len(), 3);
        let by_id: std::collections::HashMap<&str, &TokenTurn> =
            turns.iter().map(|t| (t.id.as_str(), t)).collect();
        assert_eq!(by_id["with-cwd"].cwd.as_deref(), Some("/Users/dev/api"));
        assert_eq!(by_id["no-cwd"].cwd, None);
        assert_eq!(
            by_id["empty-cwd"].cwd, None,
            "an empty string is never a meaningful cwd"
        );
        // Other fields are unaffected by the presence/absence of `cwd`.
        assert_eq!(by_id["with-cwd"].output, 10);
        assert_eq!(by_id["no-cwd"].output, 10);
    }

    #[test]
    fn opus_cost_uses_opus_pricing() {
        let t = TokenTurn {
            id: "x".into(),
            request_id: None,
            at: "t".into(),
            model: "claude-opus-4-8".into(),
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 0,
            cache_create: 0,
            cache_create_1h: 0,
            cwd: None,
        };
        // 1M input @ $5 + 1M output @ $25 = $30.
        assert!((t.est_cost_usd() - 30.0).abs() < 1e-9);
    }

    /// Generation, not just family, decides the price — and getting this wrong is
    /// not a rounding error. A single "contains opus" rule priced `opus-4-8` at
    /// `opus-4-1`'s rate, i.e. 3× too high, across the bulk of a typical store.
    #[test]
    fn pricing_splits_on_generation_not_just_family() {
        // opus: 4-1 is the expensive legacy generation; 4-5 onward is not.
        assert_eq!(pricing_for("claude-opus-4-1").input, 15.0);
        assert_eq!(pricing_for("claude-opus-4-1-20250805").input, 15.0);
        for m in [
            "claude-opus-4-5",
            "claude-opus-4-6",
            "claude-opus-4-7",
            "claude-opus-4-8",
            "claude-opus-5",
        ] {
            assert_eq!(pricing_for(m).input, 5.0, "{m}");
            assert_eq!(pricing_for(m).output, 25.0, "{m}");
            assert_eq!(pricing_for(m).cache_read, 0.5, "{m}");
        }

        // haiku: 3-5 is cheaper than 4-5.
        assert_eq!(pricing_for("claude-3-5-haiku").input, 0.8);
        assert_eq!(pricing_for("claude-haiku-4-5-20251001").input, 1.0);

        // sonnet: 5 is cheaper than the 4-x line.
        assert_eq!(pricing_for("claude-sonnet-4-6").input, 3.0);
        assert_eq!(pricing_for("claude-sonnet-5").input, 2.0);
    }

    /// `claude-fable-5` used to match nothing and fall through to the sonnet-shaped
    /// fallback, which under-estimated it by ~3×. It is a real family with its own
    /// price, and it must not be reported as unpriced.
    ///
    /// `claude-fable-5-1` must be pinned separately, not folded into the
    /// `claude-fable-5` case above: its `cache_read` is 0.25, a quarter of
    /// `claude-fable-5`'s 1.0, while every other rate matches. If the two ever
    /// collapsed onto one table key, cache reads on the newer model would be
    /// priced 4x too high.
    #[test]
    fn fable_is_priced_and_recognised() {
        let p = pricing_for("claude-fable-5");
        assert_eq!(
            (p.input, p.output, p.cache_read, p.cache_write),
            (10.0, 50.0, 1.0, 12.5)
        );
        assert_eq!(pricing_family("claude-fable-5"), Some("claude-fable-5"));

        let p1 = pricing_for("claude-fable-5-1");
        assert_eq!(
            (p1.input, p1.output, p1.cache_read, p1.cache_write),
            (10.0, 50.0, 0.25, 12.5)
        );
        assert_eq!(pricing_family("claude-fable-5-1"), Some("claude-fable-5-1"));
    }

    #[test]
    fn an_unknown_model_falls_back_and_is_reported_as_unpriced() {
        assert_eq!(pricing_family("some-new-llm-9"), None);
        assert_eq!(pricing_for("some-new-llm-9").input, FALLBACK.input);
        // Everything the bundled table (or an override) covers resolves, so
        // nothing known is ever warned about.
        for m in [
            "claude-opus-5",
            "claude-sonnet-5",
            "claude-haiku-4-5",
            "claude-fable-5",
            "claude-fable-5-1",
            "grok",
        ] {
            assert!(pricing_family(m).is_some(), "{m}");
        }
    }

    #[test]
    fn unknown_model_falls_back_to_sonnet_pricing() {
        let p = pricing_for("some-future-model");
        assert_eq!(p.input, 3.0);
        assert_eq!(p.output, 15.0);
    }

    #[test]
    fn parsing_an_appended_tail_yields_only_the_new_turns() {
        // Simulates the daemon's offset-watermark capture: parse the whole file
        // once, then parse only the bytes appended afterward. The tail must yield
        // exactly the new turn, and re-parsing from a byte offset that lands on a
        // line boundary must not lose or duplicate it.
        let head = "{\"type\":\"assistant\",\"uuid\":\"a1\",\"timestamp\":\"2026-06-27T15:18:07Z\",\"message\":{\"model\":\"claude-opus-4-8\",\"usage\":{\"input_tokens\":2,\"output_tokens\":10}}}\n";
        let appended = "{\"type\":\"assistant\",\"uuid\":\"a2\",\"timestamp\":\"2026-06-27T15:20:00Z\",\"message\":{\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":5,\"output_tokens\":20}}}\n";

        let first = parse_transcript_usage(head);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].id, "a1");

        // The watermark advances to the end of `head` (a line boundary); the next
        // capture parses only the appended slice.
        let offset = head.len();
        let full = format!("{head}{appended}");
        let tail = &full[offset..];
        let second = parse_transcript_usage(tail);
        assert_eq!(second.len(), 1, "only the appended turn is parsed");
        assert_eq!(second[0].id, "a2");
        assert_eq!(second[0].input, 5);
        assert_eq!(second[0].output, 20);
    }

    #[test]
    fn cache_tokens_are_priced() {
        let t = TokenTurn {
            id: "x".into(),
            request_id: None,
            at: "t".into(),
            model: "claude-opus-4-8".into(),
            input: 0,
            output: 0,
            cache_read: 1_000_000,
            cache_create: 1_000_000,
            cache_create_1h: 0,
            cwd: None,
        };
        // 1M cache_read @ $0.5 + 1M cache_write @ $6.25 = $6.75.
        // cache_read dominates real usage (1.24B of 1.32B tokens in one observed
        // store), so this rate is the single biggest lever on the estimate — and
        // it was 3× too high while opus matched a family-wide rule.
        assert!((t.est_cost_usd() - 6.75).abs() < 1e-9);
    }

    /// Claude Code keeps much of its cache for an hour, which costs more.
    #[test]
    fn one_hour_cache_writes_are_read_and_priced_apart() {
        let line = |uuid: &str, req: &str, total: u64, split: &str| {
            format!(
                r#"{{"type":"assistant","uuid":"{uuid}","requestId":"{req}","timestamp":"2026-12-23T10:00:00Z","message":{{"model":"claude-opus-5","usage":{{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":{total}{split}}}}}}}"#
            )
        };
        let split = |h: u64, m: u64| {
            format!(
                r#","cache_creation":{{"ephemeral_1h_input_tokens":{h},"ephemeral_5m_input_tokens":{m}}}"#
            )
        };
        let turns = parse_transcript_usage(
            &[
                line("a", "mixed", 1_000_000, &split(400_000, 600_000)),
                line("b", "grows", 10, &split(4, 6)),
                line("c", "grows", 30, &split(24, 6)),
                line("d", "silent", 1_000_000, ""),
                line("e", "odd", 5, &split(9, 0)),
            ]
            .join("\n"),
        );
        let got: Vec<_> = turns
            .iter()
            .map(|t| (t.cache_create, t.cache_create_1h))
            .collect();
        assert_eq!(
            got,
            [(1_000_000, 400_000), (30, 24), (1_000_000, 0), (5, 5)]
        );
        // 0.6M at $6.25 and 0.4M at $10; all at $6.25 when nobody says.
        assert!((turns[0].est_cost_usd() - 7.75).abs() < 1e-9);
        assert!((turns[2].est_cost_usd() - 6.25).abs() < 1e-9);
    }

    const GROK_SAMPLE: &str = r#"
{"timestamp":1753420000,"method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk"}}}
not-json
{"timestamp":1753420100,"method":"_x.ai/session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"turn_completed","prompt_id":"p-1"}}}
{"timestamp":1753420412,"method":"_x.ai/session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"turn_completed","prompt_id":"p-17","agent_result":"Done.","usage":{"inputTokens":15234,"outputTokens":842,"cachedReadTokens":12000,"modelUsage":{"grok-4-fast":{"inputTokens":15234,"outputTokens":842,"cachedReadTokens":12000}}}},"_meta":{"eventId":"ev_9f2a","agentTimestampMs":1753420412873}}}
{"timestamp":1753420500,"method":"_x.ai/session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"turn_completed","prompt_id":"p-18","usage":{"inputTokens":5000,"outputTokens":300,"cachedReadTokens":1000}},"_meta":{"eventId":"ev_abcd"}}}
"#;

    #[test]
    fn parses_grok_turn_completed_usage() {
        let turns = parse_grok_updates_usage(GROK_SAMPLE);
        assert_eq!(
            turns.len(),
            2,
            "plain session/update, malformed line, and no-usage turn are all skipped"
        );

        assert_eq!(turns[0].id, "ev_9f2a:grok-4-fast");
        assert_eq!(turns[0].model, "grok-4-fast");
        assert_eq!(turns[0].input, 15234 - 12000);
        assert_eq!(turns[0].output, 842);
        assert_eq!(turns[0].cache_read, 12000);
        assert_eq!(turns[0].cache_create, 0);

        assert_eq!(turns[1].id, "ev_abcd");
        assert_eq!(
            turns[1].model, "grok",
            "no modelUsage falls back to \"grok\""
        );
        assert_eq!(turns[1].input, 5000 - 1000);
        assert_eq!(turns[1].output, 300);
        assert_eq!(turns[1].cache_read, 1000);

        // Issue #93: grok's cwd lives only in the session PATH, never a per-line
        // field, so every turn is pinned to `None` rather than guessing at a
        // decoding that's unverified.
        assert_eq!(turns[0].cwd, None);
        assert_eq!(turns[1].cwd, None);
    }

    #[test]
    fn grok_duplicate_event_id_is_deduped() {
        let sample = r#"
{"timestamp":1753420412,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p-1","usage":{"inputTokens":10,"outputTokens":5}},"_meta":{"eventId":"ev_dup"}}}
{"timestamp":1753420500,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p-1","usage":{"inputTokens":99,"outputTokens":99}},"_meta":{"eventId":"ev_dup"}}}
"#;
        let turns = parse_grok_updates_usage(sample);
        assert_eq!(turns.len(), 1, "same eventId is deduped within the parse");
        assert_eq!(turns[0].input, 10);
    }

    #[test]
    fn grok_missing_meta_falls_back_to_prompt_id_and_timestamp() {
        let sample = r#"
{"timestamp":1700000000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p-99","usage":{"inputTokens":100,"outputTokens":50}}}}
"#;
        let turns = parse_grok_updates_usage(sample);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].id, "grok:p-99:1700000000");
        let want_at = OffsetDateTime::from_unix_timestamp(1_700_000_000)
            .unwrap()
            .format(&Rfc3339)
            .unwrap();
        assert_eq!(turns[0].at, want_at);
    }

    /// `parse_grok_updates_usage` synthesizes the bare label `grok` when a turn
    /// carries no per-model breakdown. That string is dira's own invention and
    /// models.dev has never heard of it, so it lives in `overrides.json` — the
    /// case the override layer exists for.
    #[test]
    fn the_synthesized_grok_label_is_priced_by_the_override() {
        let p = pricing_for("grok");
        assert_eq!(p.input, 3.0);
        assert_eq!(p.output, 15.0);
        assert_eq!(p.cache_read, 0.75);
        assert_eq!(
            pricing_family("grok"),
            Some("grok"),
            "the override must resolve, not fall through to the generic fallback"
        );

        let t = TokenTurn {
            id: "x".into(),
            request_id: None,
            at: "t".into(),
            model: "grok".into(),
            input: 0,
            output: 0,
            cache_read: 1_000_000,
            cache_create: 0,
            cache_create_1h: 0,
            cwd: None,
        };
        // 1M cache_read @ $0.75 = $0.75.
        assert!((t.est_cost_usd() - 0.75).abs() < 1e-9);
    }

    // --- DIRASH-0046: session trigger from the transcript ---------------------

    const SCHEDULED_USER: &str = r#"{"type":"user","turnOrigin":"scheduled","promptSource":"system","origin":{"kind":"task-notification","subkind":"scheduled-trigger","fireReason":"scheduled"},"message":{"role":"user","content":"Run the task described in ~/.claude/scheduled-tasks/dodi-smart-triage-refresh/SKILL.md now."}}"#;

    #[test]
    fn an_interactive_transcript_has_no_trigger() {
        let jsonl = [
            r#"{"type":"user","turnOrigin":"human","message":{"role":"user","content":"see scheduled-tasks/x/SKILL.md"}}"#,
            r#"{"type":"user","turnOrigin":"sdk","message":{"content":"scheduled run"}}"#,
            r#"{"type":"user","turnOrigin":"task_notification","message":{"content":"x"}}"#,
        ]
        .join("\n");
        assert_eq!(parse_transcript_trigger(&jsonl), None);
    }

    #[test]
    fn a_scheduled_turn_yields_the_trigger_and_a_slug_candidate() {
        let jsonl = format!("{{\"type\":\"summary\"}}\nnot json\n{SCHEDULED_USER}\n");
        assert_eq!(
            parse_transcript_trigger(&jsonl),
            Some(TranscriptTrigger {
                trigger: dira_contract::SessionTrigger::Scheduled,
                slug_candidate: Some("dodi-smart-triage-refresh".into()),
            })
        );
    }

    #[test]
    fn either_origin_signal_marks_it_and_array_content_is_read_for_the_slug() {
        let by_subkind = r#"{"type":"user","origin":{"subkind":"scheduled-trigger"},"message":{"content":[{"type":"tool_result","content":"scheduled-tasks/ignored"},{"type":"text","text":"open scheduled-tasks/nightly_9/SKILL.md"}]}}"#;
        let t = parse_transcript_trigger(by_subkind).unwrap();
        assert_eq!(t.slug_candidate.as_deref(), Some("nightly_9"));
        // A non-user record that merely carries the field is not a turn.
        let assistant = r#"{"type":"assistant","turnOrigin":"scheduled","message":{"content":"scheduled-tasks/a"}}"#;
        assert_eq!(parse_transcript_trigger(assistant), None);
    }

    #[test]
    fn a_scheduled_turn_without_a_slug_is_still_a_trigger() {
        let line =
            r#"{"type":"user","turnOrigin":"scheduled","message":{"content":"do the thing"}}"#;
        let t = parse_transcript_trigger(line).unwrap();
        assert_eq!(t.trigger, dira_contract::SessionTrigger::Scheduled);
        assert_eq!(t.slug_candidate, None);
    }

    #[test]
    fn a_slug_that_is_not_exactly_a_slug_is_rejected() {
        for bad in [
            "",
            "../x",
            "a/b",
            "Upper",
            "-lead",
            "_lead",
            "a.b",
            "a b",
            "ünï",
            &"a".repeat(65),
        ] {
            assert!(!is_task_slug(bad), "{bad:?} must be rejected");
        }
        assert!(is_task_slug("a"));
        assert!(is_task_slug("9-x_y"));
        assert!(is_task_slug(&"a".repeat(64)));
        // In prompt text: no trimmed lookalike is ever extracted.
        for text in [
            "scheduled-tasks/../x/SKILL.md",
            "scheduled-tasks/Upper/SKILL.md",
            "scheduled-tasks/a.b/SKILL.md",
            "scheduled-tasks//etc",
            "scheduled-tasks/",
        ] {
            assert_eq!(first_task_slug(text), None, "{text:?}");
        }
        // `a/b` is the slug `a` followed by a path, never the slug `a/b`.
        assert_eq!(first_task_slug("scheduled-tasks/a/b").as_deref(), Some("a"));
        // The first VALID occurrence wins.
        assert_eq!(
            first_task_slug("scheduled-tasks/Bad then scheduled-tasks/ok-1/x").as_deref(),
            Some("ok-1")
        );
    }

    #[test]
    fn a_slug_survives_only_when_its_directory_exists() {
        let home = tempfile::tempdir().unwrap();
        let root = scheduled_tasks_root(home.path());
        std::fs::create_dir_all(root.join("real-task")).unwrap();
        std::fs::write(root.join("a-file"), "x").unwrap();
        assert_eq!(
            verified_task_slug(&root, "real-task").as_deref(),
            Some("real-task")
        );
        assert_eq!(verified_task_slug(&root, "missing"), None);
        assert_eq!(
            verified_task_slug(&root, "a-file"),
            None,
            "a file is not a task dir"
        );
        assert_eq!(verified_task_slug(&root, "../real-task"), None);
        assert_eq!(verified_task_slug(&root.join("nope"), "real-task"), None);
    }

    #[test]
    fn the_prompt_text_never_surfaces_in_the_parsed_trigger() {
        let line = r#"{"type":"user","turnOrigin":"scheduled","message":{"content":"SECRET-PROMPT scheduled-tasks/ok/SKILL.md more SECRET text"}}"#;
        let t = parse_transcript_trigger(line).unwrap();
        let dump = format!("{t:?}");
        assert!(!dump.contains("SECRET"), "{dump}");
    }
}
