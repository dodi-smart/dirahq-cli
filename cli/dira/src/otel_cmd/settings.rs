//! What `dira otel on` changes in Claude Code's user settings, and how `off`
//! puts it back (DIRASH-0091).
//!
//! Pure: a settings document goes in, a changed one and a record of the change
//! come out. The general `OTEL_EXPORTER_OTLP_ENDPOINT` is never written. dira
//! takes the logs and metrics endpoints only, so anything else the user exports
//! goes on as before.

use dira_core::otel::config::{check_url, Target};
use dira_core::otel::Signal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

const ENABLE: &str = "CLAUDE_CODE_ENABLE_TELEMETRY";
const ENDPOINT: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";
const PROTOCOL: &str = "OTEL_EXPORTER_OTLP_PROTOCOL";
const HEADERS: &str = "OTEL_EXPORTER_OTLP_HEADERS";
const HELPER: &str = "otelHeadersHelper";
/// The signals dira takes.
const OURS: [Signal; 2] = [Signal::Logs, Signal::Metrics];

fn exporter(s: Signal) -> String {
    format!("OTEL_{}_EXPORTER", s.as_str().to_uppercase())
}

/// The per-signal form of a general variable.
fn per_signal(general: &str, s: Signal) -> String {
    general.replace("OTLP_", &format!("OTLP_{}_", s.as_str().to_uppercase()))
}

/// What `on` changed, so `off` can undo exactly that. Holds endpoints and
/// exporter names, never a header.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// The settings file did not exist.
    pub created_file: bool,
    /// The settings had no `env`.
    pub created_env: bool,
    pub env: BTreeMap<String, Change>,
    pub helper: Option<Change>,
    /// Forward targets made for the endpoints that were there.
    #[serde(default)]
    pub targets: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub wrote: Value,
    /// `None`: the key was not there.
    pub before: Option<Value>,
}

/// An endpoint the user already exported to.
#[derive(Debug, Clone, PartialEq)]
pub struct Existing {
    pub name: String,
    pub target: Target,
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub settings: Value,
    pub record: Record,
    pub existing: Vec<Existing>,
}

pub struct Ask<'a> {
    /// `http://127.0.0.1:<port>` of the receiver.
    pub receiver: &'a str,
    pub port: u16,
    pub helper: &'a str,
    /// A variable from the shell, for what the settings do not set.
    pub shell: &'a dyn Fn(&str) -> Option<String>,
    /// What an earlier `on` recorded.
    pub earlier: Option<&'a Record>,
    /// Keep the endpoints that are there as forward targets.
    pub forward: bool,
}

/// Is this helper command `dira otel headers`, from whatever path?
pub fn is_our_helper(command: &str) -> bool {
    command.trim_end().ends_with("otel headers") && command.contains("dira")
}

/// Do the settings send logs and metrics to `receiver` with dira's helper?
pub fn points_here(settings: &Value, receiver: &str) -> bool {
    let env = |k: &str| settings["env"][k].as_str();
    env(ENABLE) == Some("1")
        && settings[HELPER].as_str().is_some_and(is_our_helper)
        && OURS
            .iter()
            .all(|s| env(&per_signal(ENDPOINT, *s)) == Some(&format!("{receiver}{}", s.path())))
}

pub fn plan(settings: &Value, ask: &Ask) -> Result<Plan, String> {
    let root = settings
        .as_object()
        .ok_or("the settings file does not hold a JSON object")?;
    let empty = Map::new();
    let env = match root.get("env") {
        None => &empty,
        Some(v) => v
            .as_object()
            .ok_or("`env` in the settings is not an object")?,
    };
    let get = |key: &str| -> Option<String> {
        match env.get(key) {
            Some(Value::String(s)) => Some(s.clone()),
            Some(v) => Some(v.to_string()),
            None => (ask.shell)(key),
        }
        .filter(|v| !v.trim().is_empty())
    };
    if let Some(h) = root.get(HELPER) {
        if !h.as_str().is_some_and(is_our_helper) {
            return Err(format!(
                "your settings already have an `{HELPER}`, which dira would have to replace. \
                 Claude Code runs only one, for every collector. Remove it, or leave telemetry \
                 to your collector and point that at dira"
            ));
        }
    }

    let words = |v: Option<String>| -> Vec<String> {
        v.unwrap_or_default()
            .split(',')
            .map(|w| w.trim().to_string())
            .filter(|w| !w.is_empty() && w != "none")
            .collect()
    };
    let was_on = matches!(get(ENABLE).as_deref(), Some("1" | "true"));
    let protocol = |s: Signal| {
        get(&per_signal(PROTOCOL, s))
            .or_else(|| get(PROTOCOL))
            .unwrap_or_else(|| "http/protobuf".into())
    };
    // The helper's headers go to every HTTP exporter and win over static ones.
    // The user's trace collector would get dira's bearer in place of its own.
    if words(get(&exporter(Signal::Traces)))
        .iter()
        .any(|w| w == "otlp")
        && protocol(Signal::Traces) != "grpc"
    {
        return Err(
            "Claude Code also exports traces, and would send them with dira's header instead of \
             yours. Turn OTEL_TRACES_EXPORTER off first, or export traces over gRPC"
                .into(),
        );
    }

    let mut record = Record {
        created_env: !root.contains_key("env"),
        ..ask.earlier.cloned().unwrap_or_default()
    };
    if let Some(e) = ask.earlier {
        record.created_env = e.created_env;
    }
    let mut new_env = env.clone();
    let mut set = |key: String, value: String| {
        let current = env.get(&key).cloned();
        let value = Value::String(value);
        // On a second `on`, what is there now is dira's own: keep what the
        // first one found. If the user changed it since, that is the new before.
        let ours = record.env.get(&key).map(|c| &c.wrote) == current.as_ref() && current.is_some();
        let before = match record.env.get(&key) {
            Some(c) if ours => c.before.clone(),
            _ => current,
        };
        record.env.insert(
            key.clone(),
            Change {
                wrote: value.clone(),
                before,
            },
        );
        new_env.insert(key, value);
    };

    let mut found: Vec<(Signal, String, BTreeMap<String, String>)> = Vec::new();
    for s in OURS {
        let mine = format!("{}{}", ask.receiver, s.path());
        let url = get(&per_signal(ENDPOINT, s))
            .or_else(|| get(ENDPOINT).map(|b| format!("{}{}", b.trim_end_matches('/'), s.path())));
        let mut list = if was_on {
            words(get(&exporter(s)))
        } else {
            vec![]
        };
        // One that is configured but not in use would start receiving data.
        let in_use = list.iter().any(|w| w == "otlp");
        if let Some(url) = url.filter(|u| *u != mine && in_use && ask.forward) {
            if protocol(s) == "grpc" {
                return Err(format!(
                    "Claude Code sends {} to your collector over gRPC, and dira forwards over \
                     HTTP. Run `dira otel on --no-forward`, then add the collector's HTTP \
                     endpoint: `dira otel target add <name> --endpoint <url>`",
                    s.as_str()
                ));
            }
            check_url(&url, ask.port)
                .map_err(|e| format!("your current {} endpoint: {e}", s.as_str()))?;
            let mut headers = parse_headers(get(HEADERS));
            headers.extend(parse_headers(get(&per_signal(HEADERS, s))));
            found.push((s, url, headers));
        }
        if !in_use {
            list.push("otlp".into());
        }
        set(exporter(s), list.join(","));
        set(per_signal(ENDPOINT, s), mine);
        set(per_signal(PROTOCOL, s), "http/protobuf".into());
    }
    set(ENABLE.into(), "1".into());

    let current = root.get(HELPER).cloned();
    let before = match &record.helper {
        Some(c) if Some(&c.wrote) == current.as_ref() => c.before.clone(),
        // Ours from an install that has moved: nothing of the user's to keep.
        _ => None,
    };
    record.helper = Some(Change {
        wrote: json!(ask.helper),
        before,
    });
    let mut out = root.clone();
    out.insert("env".into(), Value::Object(new_env));
    out.insert(HELPER.into(), json!(ask.helper));

    // One target when both signals go out with the same headers.
    let same = found.len() == 2 && found[0].2 == found[1].2;
    let mut existing: Vec<Existing> = Vec::new();
    for (s, url, headers) in found {
        if let (true, Some(first)) = (same, existing.first_mut()) {
            first.target.set_url(s, Some(url));
            continue;
        }
        let mut target = Target {
            headers: headers.keys().cloned().collect(),
            ..Target::default()
        };
        target.set_url(s, Some(url));
        existing.push(Existing {
            name: if same {
                "existing".into()
            } else {
                format!("existing-{}", s.as_str())
            },
            target,
            headers,
        });
    }
    Ok(Plan {
        settings: Value::Object(out),
        record,
        existing,
    })
}

/// `k=v,k2=v2`, percent-encoded, as the OpenTelemetry variables hold headers.
fn parse_headers(raw: Option<String>) -> BTreeMap<String, String> {
    let decode = |s: &str| {
        let b = s.trim().as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            let hex = b
                .get(i + 1..i + 3)
                .filter(|_| b[i] == b'%')
                .and_then(|h| std::str::from_utf8(h).ok())
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            out.push(hex.unwrap_or(b[i]));
            i += if hex.is_some() { 3 } else { 1 };
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    raw.unwrap_or_default()
        .split(',')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.trim().to_lowercase(), decode(v)))
        .filter(|(k, _)| !k.is_empty())
        .collect()
}

/// Undo `record`. A key the user has changed since is theirs and stays; its
/// name is returned.
pub fn restore(settings: &Value, record: &Record) -> (Value, Vec<String>) {
    let mut out = settings.clone();
    let mut kept = Vec::new();
    let Some(root) = out.as_object_mut() else {
        return (out, kept);
    };
    let mut undo = |map: &mut Map<String, Value>, key: &str, change: &Change| {
        match map.get(key) {
            None => return,
            Some(now) if *now != change.wrote => {
                kept.push(key.to_string());
                return;
            }
            Some(_) => {}
        }
        match &change.before {
            Some(v) => map.insert(key.to_string(), v.clone()),
            None => map.remove(key),
        };
    };
    if let Some(env) = root.get_mut("env").and_then(Value::as_object_mut) {
        for (key, change) in &record.env {
            undo(env, key, change);
        }
        if env.is_empty() && record.created_env {
            root.remove("env");
        }
    }
    if let Some(change) = &record.helper {
        undo(root, HELPER, change);
    }
    (out, kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECEIVER: &str = "http://127.0.0.1:8723";
    const CMD: &str = "/usr/local/bin/dira otel headers";

    fn on(settings: &Value, earlier: Option<&Record>) -> Result<Plan, String> {
        on_with(settings, earlier, &|_| None, true)
    }

    fn on_with(
        settings: &Value,
        earlier: Option<&Record>,
        shell: &dyn Fn(&str) -> Option<String>,
        forward: bool,
    ) -> Result<Plan, String> {
        let ask = Ask {
            receiver: RECEIVER,
            port: 8723,
            helper: CMD,
            shell,
            earlier,
            forward,
        };
        plan(settings, &ask)
    }

    #[test]
    fn fresh_settings_get_the_receiver_and_off_gives_them_back() {
        for before in [
            json!({}),
            json!({ "model": "opus", "env": { "A": "1" } }),
            json!({ "env": {} }),
        ] {
            let p = on(&before, None).unwrap();
            assert!(points_here(&p.settings, RECEIVER), "{:?}", p.settings);
            assert!(p.existing.is_empty());
            assert_eq!(
                p.settings["env"]["OTEL_EXPORTER_OTLP_LOGS_PROTOCOL"],
                "http/protobuf"
            );
            assert_eq!(restore(&p.settings, &p.record), (before, vec![]));
        }
    }

    #[test]
    fn an_endpoint_in_use_is_kept_as_a_target_and_never_overwritten() {
        let before = json!({ "env": {
            "CLAUDE_CODE_ENABLE_TELEMETRY": "1",
            "OTEL_LOGS_EXPORTER": "console,otlp",
            "OTEL_METRICS_EXPORTER": "otlp",
            "OTEL_EXPORTER_OTLP_ENDPOINT": "https://ingest.example.com/",
            "OTEL_EXPORTER_OTLP_HEADERS": "X-Key=a%20b,other=1",
            "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT": "https://metrics.example.com/custom",
        }});
        let p = on(&before, None).unwrap();
        let env = &p.settings["env"];
        assert_eq!(env[ENDPOINT], "https://ingest.example.com/");
        assert_eq!(env["OTEL_LOGS_EXPORTER"], "console,otlp");
        assert_eq!(p.existing.len(), 1, "same headers, one target");
        let e = &p.existing[0];
        assert_eq!(
            e.target.logs.as_deref(),
            Some("https://ingest.example.com/v1/logs")
        );
        assert_eq!(
            e.target.metrics.as_deref(),
            Some("https://metrics.example.com/custom")
        );
        assert!(!e.target.original, "reduced unless asked");
        assert_eq!(e.target.headers, ["other", "x-key"]);
        assert_eq!(e.headers["x-key"], "a b");
        // The record says what to put back and holds no secret.
        let record = serde_json::to_string(&p.record).unwrap();
        assert!(record.contains("metrics.example.com") && !record.contains("a b"));
        assert_eq!(restore(&p.settings, &p.record).0, before);
    }

    #[test]
    fn a_second_on_changes_nothing_and_remembers_the_first() {
        let before = json!({ "env": {
            "CLAUDE_CODE_ENABLE_TELEMETRY": "1", "OTEL_LOGS_EXPORTER": "otlp",
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT": "http://localhost:4318/v1/logs",
        }});
        let first = on(&before, None).unwrap();
        assert_eq!(first.existing[0].name, "existing-logs");
        let second = on(&first.settings, Some(&first.record)).unwrap();
        assert_eq!(second.settings, first.settings);
        assert_eq!(second.record, first.record);
        assert!(
            second.existing.is_empty(),
            "its own receiver is not a target"
        );
        assert_eq!(restore(&second.settings, &second.record).0, before);
    }

    #[test]
    fn a_value_the_user_changed_since_stays() {
        let p = on(&json!({}), None).unwrap();
        let mut now = p.settings.clone();
        now["env"]["OTEL_EXPORTER_OTLP_LOGS_ENDPOINT"] = json!("http://localhost:9/v1/logs");
        let (after, kept) = restore(&now, &p.record);
        assert_eq!(kept, ["OTEL_EXPORTER_OTLP_LOGS_ENDPOINT"]);
        assert_eq!(
            after,
            json!({ "env": { "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT": "http://localhost:9/v1/logs" } })
        );
    }

    #[test]
    fn an_endpoint_not_in_use_gets_nothing() {
        for env in [
            json!({ "OTEL_EXPORTER_OTLP_ENDPOINT": "http://localhost:4318" }),
            json!({ "CLAUDE_CODE_ENABLE_TELEMETRY": "1", "OTEL_LOGS_EXPORTER": "none",
                    "OTEL_EXPORTER_OTLP_ENDPOINT": "http://localhost:4318" }),
        ] {
            let p = on(&json!({ "env": env }), None).unwrap();
            assert!(p.existing.is_empty());
            assert_eq!(p.settings["env"]["OTEL_LOGS_EXPORTER"], "otlp");
        }
        // Turning telemetry on must not start another exporter with it.
        let p = on(
            &json!({ "env": { "OTEL_METRICS_EXPORTER": "prometheus" } }),
            None,
        )
        .unwrap();
        assert_eq!(p.settings["env"]["OTEL_METRICS_EXPORTER"], "otlp");
    }

    #[test]
    fn an_endpoint_from_the_shell_is_kept_too() {
        let shell = |k: &str| {
            [
                (ENABLE, "1"),
                ("OTEL_LOGS_EXPORTER", "otlp"),
                (ENDPOINT, "http://localhost:4318"),
            ]
            .iter()
            .find(|(n, _)| *n == k)
            .map(|(_, v)| v.to_string())
        };
        let p = on_with(&json!({}), None, &shell, true).unwrap();
        assert_eq!(
            p.existing[0].target.logs.as_deref(),
            Some("http://localhost:4318/v1/logs")
        );
        assert_eq!(restore(&p.settings, &p.record).0, json!({}));
    }

    #[test]
    fn what_cannot_be_kept_working_is_refused() {
        let base = |extra: Value| {
            let mut env = json!({ "CLAUDE_CODE_ENABLE_TELEMETRY": "1", "OTEL_LOGS_EXPORTER": "otlp",
                "OTEL_EXPORTER_OTLP_ENDPOINT": "http://localhost:4317" });
            env.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!({ "env": env })
        };
        let grpc = base(json!({ "OTEL_EXPORTER_OTLP_PROTOCOL": "grpc" }));
        assert!(on(&grpc, None).unwrap_err().contains("gRPC"));
        let p = on_with(&grpc, None, &|_| None, false).unwrap();
        assert!(p.existing.is_empty());
        assert_eq!(p.settings["env"]["OTEL_EXPORTER_OTLP_PROTOCOL"], "grpc");

        let traces = base(json!({ "OTEL_TRACES_EXPORTER": "otlp" }));
        assert!(on(&traces, None).unwrap_err().contains("traces"));

        let secret =
            base(json!({ "OTEL_EXPORTER_OTLP_ENDPOINT": "https://u:hunter2@example.com" }));
        let e = on(&secret, None).unwrap_err();
        assert!(e.contains("credentials") && !e.contains("hunter2"), "{e}");

        for bad in [
            json!([]),
            json!({ "env": 1 }),
            json!({ "otelHeadersHelper": "/opt/mine.sh" }),
        ] {
            assert!(on(&bad, None).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_moved_install_replaces_its_own_helper() {
        let old = json!({ "otelHeadersHelper": "\"/old place/dira\" otel headers" });
        let p = on(&old, None).unwrap();
        assert_eq!(p.settings[HELPER], CMD);
        assert_eq!(restore(&p.settings, &p.record).0, json!({}));
    }
}
