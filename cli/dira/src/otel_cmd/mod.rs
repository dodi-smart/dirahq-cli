//! `dira otel` — Claude Code's telemetry: turn it on and off, see whether it
//! arrives, compare it with the transcripts, and forward it.

pub(crate) mod settings;

use crate::format::tokens_compact;
use crate::render::plural;
use crate::theme::{self, Role};
use crate::{client, config_cmd, init};
use anyhow::{bail, Context, Result};
use clap::Subcommand;
use dira_core::instance::Instance;
use dira_core::otel::compare::{Comparison, Reason};
use dira_core::otel::config::{
    check_name, check_url, cursor_prefix, is_loopback, secret_account, Target,
};
use dira_core::otel::Signal;
use dira_core::protocol::{OtelAction, OtelView, Request, Response};
use dira_core::{Config, Store};
use serde_json::Value;
use settings::{Ask, Record};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub enum OtelCmd {
    /// Send Claude Code's telemetry to dira (user settings only).
    #[command(after_help = "\
Changes Claude Code's user settings, never a repo's. Sessions that are already
open keep their old settings, so start a new one.

An endpoint you already export to stays in use: dira forwards to it, in reduced
form unless you add --original. `dira otel off` puts everything back.")]
    On {
        /// Show what would change, and change nothing.
        #[arg(long)]
        print: bool,
        /// Forward the unreduced telemetry to the endpoint already in use.
        #[arg(long)]
        original: bool,
        /// Do not forward to the endpoint already in use.
        #[arg(long, conflicts_with = "original")]
        no_forward: bool,
    },
    /// Stop, and put the settings back the way they were.
    Off,
    /// Whether telemetry arrives, and how each forward target is doing.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Tokens and cost from telemetry against those from transcripts.
    #[command(after_help = "\
Examples:
  dira otel compare                  today
  dira otel compare --week           the last 7 days
  dira otel compare --session <id>   one session, today")]
    Compare {
        /// The last 7 days instead of today.
        #[arg(long)]
        week: bool,
        /// Only this session.
        #[arg(long, value_name = "ID")]
        session: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Print the header Claude Code authenticates with (its otelHeadersHelper).
    Headers,
    /// Your own collectors, which dira forwards to.
    Target {
        #[command(subcommand)]
        action: TargetCmd,
    },
}

#[derive(Subcommand)]
pub enum TargetCmd {
    /// Add or replace a collector (OTLP over HTTP).
    #[command(after_help = "\
Examples:
  dira otel target add local --endpoint http://localhost:4318
  echo 'signoz-ingestion-key: <key>' | dira otel target add signoz \\
      --endpoint https://ingest.eu.signoz.cloud --headers-stdin

A target gets the reduced data: numbers, model and tool names, ids. --original
sends what Claude Code sent, which can include your email and, if you turned
that on, prompts and code.")]
    Add {
        /// a-z, 0-9 and `-`.
        name: String,
        /// Base URL. /v1/logs and /v1/metrics are added to it.
        #[arg(long, value_name = "URL")]
        endpoint: String,
        /// Which signals to send: logs, metrics, traces (traces need --original).
        #[arg(long, value_delimiter = ',', default_value = "logs,metrics")]
        signals: Vec<String>,
        /// Send the telemetry unreduced.
        #[arg(long)]
        original: bool,
        /// Also send dira's own metrics: time, leverage and autonomy.
        #[arg(long)]
        dira_signals: bool,
        /// Name projects in dira's metrics instead of sending a hash.
        #[arg(long, requires = "dira_signals")]
        project_names: bool,
        /// Read `Name: value` headers from standard input, one a line.
        #[arg(long)]
        headers_stdin: bool,
    },
    /// Remove a collector and its stored headers.
    Remove { name: String },
}

pub async fn run(config: &Config, cmd: &OtelCmd) -> Result<()> {
    match cmd {
        OtelCmd::On {
            print,
            original,
            no_forward,
        } => {
            let options = OnOptions {
                print: *print,
                original: *original,
                forward: !*no_forward,
            };
            for line in turn_on(config, options).await? {
                println!("{line}");
            }
        }
        OtelCmd::Off => {
            for line in turn_off(config).await? {
                println!("{line}");
            }
        }
        OtelCmd::Status { json } => {
            show(&ask(config, OtelAction::Status).await?, *json)?;
        }
        OtelCmd::Compare {
            week,
            session,
            json,
        } => {
            let action = OtelAction::Compare {
                week: *week,
                session: session.clone(),
            };
            show(&ask(config, action).await?, *json)?;
        }
        OtelCmd::Headers => {
            let bearer = init::resolve_bearer(config).await?;
            let value = format!("Bearer {bearer}");
            println!("{}", serde_json::json!({ "Authorization": value }));
        }
        OtelCmd::Target { action } => target(config, action).await?,
    }
    Ok(())
}

async fn ask(config: &Config, action: OtelAction) -> Result<Response> {
    client::send(&config.socket_path, &Request::Otel { action }).await
}

fn show(resp: &Response, json: bool) -> Result<()> {
    let ok = if json {
        crate::render::print_json(resp)
    } else {
        crate::render::print(resp)
    };
    if !ok {
        return Err(crate::Exit::failed(1).into());
    }
    Ok(())
}

// --- on and off -----------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct OnOptions {
    pub print: bool,
    pub original: bool,
    pub forward: bool,
}

fn receiver(config: &Config) -> String {
    format!("http://127.0.0.1:{}", config.http_port)
}

/// The record of what `on` changed, beside the config file.
fn record_path() -> Result<PathBuf> {
    let config = dira_core::config::config_file_path().context("no config directory")?;
    Ok(config.with_file_name("otel-setup.json"))
}

fn read_record(path: &Path) -> Result<Option<Record>> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .with_context(|| format!("{} is damaged", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// The settings text and its value. A missing file is `None`.
fn read_settings(path: &Path) -> Result<(Option<String>, Value)> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((None, serde_json::json!({})))
        }
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    // Not the parse error: it can quote the file.
    let value = serde_json::from_str(&text).map_err(|_| {
        anyhow::anyhow!("{} is not valid JSON. Nothing was changed", path.display())
    })?;
    Ok((Some(text), value))
}

/// Do Claude Code's user settings send telemetry to this daemon?
pub(crate) fn settings_point_here(config: &Config) -> bool {
    init::claude_user_settings_path()
        .and_then(|p| read_settings(&p))
        .is_ok_and(|(_, v)| settings::points_here(&v, &receiver(config)))
}

fn write_settings(path: &Path, text: Option<&str>, old: &Value, new: &Value) -> Result<()> {
    let out = match text {
        Some(_) if old == new => return Ok(()),
        Some(t) => crate::json_splice::merge(t, old, new),
        None => serde_json::to_string_pretty(new)? + "\n",
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, out).with_context(|| format!("write {}", path.display()))
}

/// Where an administrator's Claude Code settings live. They win over the user's.
fn managed_settings_paths() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["/Library/Application Support/ClaudeCode/managed-settings.json"]
    } else if cfg!(windows) {
        &[r"C:\Program Files\ClaudeCode\managed-settings.json"]
    } else {
        &["/etc/claude-code/managed-settings.json"]
    }
}

fn decides_telemetry(managed: &Value) -> bool {
    managed.get("otelHeadersHelper").is_some()
        || managed["env"].as_object().is_some_and(|env| {
            env.keys()
                .any(|k| k.starts_with("OTEL_") || k == "CLAUDE_CODE_ENABLE_TELEMETRY")
        })
}

/// `dira otel on`. Returns what to tell the user. `dira onboard` calls it too.
pub(crate) async fn turn_on(config: &Config, options: OnOptions) -> Result<Vec<String>> {
    if let (Some(name), false) = (Instance::current().name(), options.print) {
        bail!(
            "instance `{name}` does not change Claude Code's settings, because they are shared \
             with the default instance"
        );
    }
    for path in managed_settings_paths() {
        let managed = std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok());
        if managed.is_some_and(|m| decides_telemetry(&m)) {
            bail!(
                "your administrator decides where Claude Code sends telemetry ({path}), and that \
                 wins over your own settings. Ask them to add dira, or to have their collector \
                 forward to it"
            );
        }
    }
    let settings_path = init::claude_user_settings_path()?;
    let (text, old) = read_settings(&settings_path)?;
    let record_path = record_path()?;
    let earlier = read_record(&record_path)?;
    let helper = format!(
        "{} otel headers",
        init::quote_if_needed(&init::dira_exe_path())
    );
    let mut plan = settings::plan(
        &old,
        &Ask {
            receiver: &receiver(config),
            port: config.http_port,
            helper: &helper,
            shell: &dira_core::env::non_blank,
            earlier: earlier.as_ref(),
            forward: options.forward,
        },
    )
    .map_err(anyhow::Error::msg)?;
    if earlier.is_none() {
        plan.record.created_file = text.is_none();
    }
    for e in &mut plan.existing {
        e.target.original = options.original;
        // Never replace a target the user added under the same name.
        let base = e.name.clone();
        let mut n = 2;
        while config.otel.targets.contains_key(&e.name) && !plan.record.targets.contains(&e.name) {
            e.name = format!("{base}-{n}");
            n += 1;
        }
    }

    let mut out = Vec::new();
    if options.print {
        out.push(format!("{} would get:", settings_path.display()));
        for (key, change) in &plan.record.env {
            out.push(format!("  env.{key} = {}", change.wrote));
        }
        out.push(format!("  otelHeadersHelper = {helper}"));
        for e in &plan.existing {
            out.push(format!(
                "  and dira would forward to {}",
                describe(&e.target)
            ));
        }
        return Ok(out);
    }

    // The settings go last: until then nothing points at dira.
    for e in &plan.existing {
        save_target(config, &e.name, &e.target, &e.headers).await?;
        if !plan.record.targets.contains(&e.name) {
            plan.record.targets.push(e.name.clone());
        }
        out.push(format!(
            "your current endpoint stays in use: dira forwards to {} as `{}`",
            describe(&e.target),
            e.name
        ));
    }
    write_private(&record_path, &serde_json::to_string_pretty(&plan.record)?)?;
    config_cmd::edit(|doc| config_cmd::assign(doc, "otel.enabled", toml_edit::value(true)))?;
    write_settings(&settings_path, text.as_deref(), &old, &plan.settings)?;
    out.insert(
        0,
        format!("telemetry is on: updated {}", settings_path.display()),
    );
    out.push("start a new Claude Code session to begin; open ones keep their settings".into());
    out.extend(reload(config).await);
    Ok(out)
}

/// `dira otel off`.
pub(crate) async fn turn_off(config: &Config) -> Result<Vec<String>> {
    let record_path = record_path()?;
    let mut out = Vec::new();
    if let Some(record) = read_record(&record_path)? {
        let settings_path = init::claude_user_settings_path()?;
        let (text, old) = read_settings(&settings_path)?;
        let (new, kept) = settings::restore(&old, &record);
        let gone = record.created_file && new.as_object().is_some_and(|m| m.is_empty());
        if gone && text.is_some() {
            std::fs::remove_file(&settings_path)
                .with_context(|| format!("remove {}", settings_path.display()))?;
        } else if text.is_some() {
            write_settings(&settings_path, text.as_deref(), &old, &new)?;
        }
        out.push(format!(
            "telemetry is off: restored {}",
            settings_path.display()
        ));
        for key in kept {
            out.push(format!("left {key} alone, because you changed it since"));
        }
        // Claude Code sends to these itself again.
        for name in &record.targets {
            remove_target(config, name).await?;
        }
        std::fs::remove_file(&record_path)
            .with_context(|| format!("remove {}", record_path.display()))?;
    } else {
        out.push("telemetry is off (dira had not changed Claude Code's settings)".into());
    }
    config_cmd::edit(|doc| config_cmd::assign(doc, "otel.enabled", toml_edit::value(false)))?;
    out.extend(reload(config).await);
    Ok(out)
}

/// Owner-only from the start: it can name internal hosts.
fn write_private(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("write {}", path.display()))?;
    std::io::Write::write_all(&mut file, text.as_bytes())?;
    Ok(())
}

/// Have a running daemon read the config again.
async fn reload(config: &Config) -> Vec<String> {
    match ask(config, OtelAction::Reload).await {
        Ok(Response::Otel(_)) => vec![],
        Ok(Response::Error { message }) if client::is_daemon_too_old(&message) => {
            vec!["the running daemon is older than this dira: run `dira daemon restart`".into()]
        }
        Ok(Response::Error { message }) => vec![format!("the daemon said: {message}")],
        _ => vec!["the daemon is not running: it takes effect when it starts".into()],
    }
}

// --- targets --------------------------------------------------------------------

async fn target(config: &Config, action: &TargetCmd) -> Result<()> {
    match action {
        TargetCmd::Add {
            name,
            endpoint,
            signals,
            original,
            dira_signals,
            project_names,
            headers_stdin,
        } => {
            check_name(name).map_err(anyhow::Error::msg)?;
            let mut target = Target {
                original: *original,
                dira_signals: *dira_signals,
                project_names: *project_names,
                ..Target::default()
            };
            for word in signals {
                let signal = Signal::ALL
                    .into_iter()
                    .find(|s| s.as_str() == word)
                    .with_context(|| format!("unknown signal `{word}`: logs, metrics or traces"))?;
                if signal == Signal::Traces && !original {
                    bail!(
                        "traces have no reduced form. Add --original to forward them as they are"
                    );
                }
                let url = format!("{}{}", endpoint.trim_end_matches('/'), signal.path());
                target.set_url(signal, Some(url));
            }
            if *dira_signals && target.metrics.is_none() {
                bail!("dira's own signals are metrics: add `metrics` to --signals");
            }
            target.check(config.http_port).map_err(anyhow::Error::msg)?;
            let headers = if *headers_stdin {
                parse_header_lines(&std::io::read_to_string(std::io::stdin())?)?
            } else {
                BTreeMap::new()
            };
            target.headers = headers.keys().cloned().collect();
            let url = check_url(endpoint, config.http_port).map_err(anyhow::Error::msg)?;
            save_target(config, name, &target, &headers).await?;
            println!("added `{name}`: {}", describe(&target));
            if url.scheme() == "http" && !is_loopback(&url) && !headers.is_empty() {
                println!(
                    "note: this endpoint is not encrypted, so its headers can be read on the way"
                );
            }
            if *original {
                println!("note: it gets Claude Code's telemetry unreduced, your email included");
            }
            if !config.otel.enabled {
                println!("it starts once telemetry is on: `dira otel on`");
            }
        }
        TargetCmd::Remove { name } => {
            if !config.otel.targets.contains_key(name) {
                bail!("there is no target `{name}`");
            }
            remove_target(config, name).await?;
            println!("removed `{name}`");
        }
    }
    for line in reload(config).await {
        println!("{line}");
    }
    Ok(())
}

/// The error never repeats a line: it may hold the secret.
fn parse_header_lines(text: &str) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (i, line) in text
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        let bad = || format!("header line {} is not `Name: value`", i + 1);
        let (name, value) = line.split_once(':').with_context(bad)?;
        let (name, value) = (name.trim().to_lowercase(), value.trim());
        let valid = reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_ok()
            && reqwest::header::HeaderValue::from_str(value).is_ok()
            && !value.is_empty();
        if !valid {
            bail!(bad());
        }
        out.insert(name, value.to_string());
    }
    if out.is_empty() {
        bail!("--headers-stdin got no header");
    }
    Ok(out)
}

/// Headers first, then the config that needs them. A target added again keeps its
/// cursor: correcting a key must not lose what waited for it.
async fn save_target(
    config: &Config,
    name: &str,
    target: &Target,
    headers: &BTreeMap<String, String>,
) -> Result<()> {
    let store = Store::open(&config.db_path).await?;
    if headers.is_empty() {
        dira_core::identity::named_secret_delete(&store, &secret_account(name)).await?;
    } else {
        let json = serde_json::to_string(headers)?;
        let in_keychain =
            dira_core::identity::named_secret_set(&store, &secret_account(name), &json).await?;
        if !in_keychain {
            println!(
                "note: there is no keychain here, so the headers of `{name}` are in dira's \
                 store, which only you can read"
            );
        }
    }
    let table = toml_table(&serde_json::to_value(target)?);
    config_cmd::edit(|doc| {
        config_cmd::assign(doc, &format!("otel.targets.{name}"), table);
    })?;
    Ok(())
}

/// A flat JSON object of strings, booleans and string lists as a TOML table.
fn toml_table(v: &Value) -> toml_edit::Item {
    let mut table = toml_edit::Table::new();
    for (k, v) in v.as_object().into_iter().flatten() {
        let item = match v {
            Value::Bool(b) => toml_edit::value(*b),
            Value::Array(a) => toml_edit::value(
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<toml_edit::Array>(),
            ),
            v => toml_edit::value(v.as_str().unwrap_or_default()),
        };
        table.insert(k, item);
    }
    toml_edit::Item::Table(table)
}

async fn remove_target(config: &Config, name: &str) -> Result<()> {
    config_cmd::edit(|doc| {
        let targets = doc
            .get_mut("otel")
            .and_then(|o| o.get_mut("targets"))
            .and_then(toml_edit::Item::as_table_like_mut);
        if let Some(t) = targets {
            t.remove(name);
        }
    })?;
    let store = Store::open(&config.db_path).await?;
    dira_core::identity::named_secret_delete(&store, &secret_account(name)).await?;
    store.meta_delete_prefix(&cursor_prefix(name)).await?;
    Ok(())
}

/// Host and what goes there. Never a header or a path.
fn describe(t: &Target) -> String {
    let url = Signal::ALL.iter().find_map(|s| t.url(*s));
    let host = url
        .and_then(|u| reqwest::Url::parse(u).ok())
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();
    format!("{host} ({})", profile(t.original, t.dira_signals))
}

fn profile(original: bool, dira_signals: bool) -> String {
    let data = if original {
        "original data"
    } else {
        "reduced data"
    };
    let own = if dira_signals {
        " and dira's own metrics"
    } else {
        ""
    };
    format!("{data}{own}")
}

// --- what the user reads ----------------------------------------------------------

/// `detailed` is `dira otel status`; otherwise the lines `dira status` adds.
pub(crate) fn status_lines(v: &OtelView, detailed: bool) -> Vec<String> {
    let muted = |s: &str| theme::paint(s, Role::Muted);
    if !v.enabled {
        return vec![muted("telemetry: off. Turn it on with `dira otel on`")];
    }
    let now = time::OffsetDateTime::now_utc();
    let arrived = match &v.last_received_at {
        Some(at) => match crate::format::age_compact(at, now).as_str() {
            "" => "arriving".to_string(),
            age => format!("last arrived {age} ago"),
        },
        None => "on, but nothing has arrived yet. Start a new Claude Code session".to_string(),
    };
    let mut out = vec![muted(&format!("telemetry: {arrived}"))];
    if v.lost > 0 {
        let n = plural(v.lost, "export");
        out.push(theme::paint(
            &format!("  {n} could not be stored"),
            Role::Negative,
        ));
    }
    if detailed && v.refused > 0 {
        out.push(format!(
            "  {} refused (too large, damaged or too many at once)",
            plural(v.refused, "export")
        ));
    }
    for t in &v.targets {
        let failing = t.signals.iter().find(|l| l.error.is_some());
        if !detailed && failing.is_none() {
            continue;
        }
        if detailed {
            let host = t.signals.first().map_or("", |l| l.host.as_str());
            out.push(format!(
                "  {} → {host}: {}",
                t.name,
                profile(t.original, t.dira_signals)
            ));
        }
        for l in &t.signals {
            let mut parts = Vec::new();
            match &l.error {
                Some(e) => parts.push(format!("failing: {e}")),
                None if l.sent > 0 => parts.push(format!("{} delivered", plural(l.sent, "export"))),
                None => parts.push("nothing to send yet".into()),
            }
            if l.waiting > 0 {
                parts.push(format!("{} waiting", l.waiting));
            }
            if l.dropped > 0 {
                parts.push(format!("{} dropped", l.dropped));
            }
            let line = parts.join(", ");
            if detailed {
                out.push(format!("      {:<8} {line}", l.signal.as_str()));
            } else if l.error.is_some() {
                let line = format!("  forward to {} ({}) {line}", t.name, l.signal.as_str());
                out.push(theme::paint(&line, Role::Negative));
            }
        }
    }
    out
}

fn why(r: Reason) -> &'static str {
    match r {
        Reason::SessionWithoutTelemetry => "from sessions that sent no telemetry",
        Reason::BeforeTelemetry => "before the session's telemetry began",
        Reason::NoRequestId => "in a transcript line without a request id",
        Reason::MissingTelemetry => "missing from telemetry",
        Reason::SessionNotCaptured => "from sessions dira's hooks did not report",
        Reason::Failed => "failed or cancelled, which transcripts leave out",
        Reason::Background => "Claude Code's own background requests and checks",
        Reason::NotInTranscript => "not in a transcript dira has read (yet)",
        Reason::LoggedAgain => "logged more than once: each is a separate attempt",
        Reason::CountsDiffer => "with different token counts",
        Reason::OneHourCache => "one-hour cache writes that the transcript does not mark",
        Reason::FastMode => "fast mode, which dira prices as normal",
        Reason::UnpricedModel => "a model dira has no price for",
        Reason::NoCost => "without a cost from Claude Code",
        Reason::OtherPrice => "priced differently by Claude Code",
    }
}

/// Dollars with enough digits that a small difference is not zero.
fn dollars(v: f64) -> String {
    let sign = if v < 0.0 { "-" } else { "" };
    match v.abs() {
        a if a < 0.00005 => "$0".into(),
        a if a < 1.0 => format!("{sign}${a:.4}"),
        a => format!("{sign}${a:.2}"),
    }
}

fn signed(text: String) -> String {
    if text.starts_with('-') {
        text
    } else {
        format!("+{text}")
    }
}

fn signed_tokens(n: i64) -> String {
    let sign = if n < 0 { "-" } else { "+" };
    format!("{sign}{} tok", tokens_compact(n.unsigned_abs()))
}

pub(crate) fn compare_lines(c: &Comparison) -> Vec<String> {
    if c.telemetry.requests == 0 && c.transcript.requests == 0 {
        return vec!["nothing to compare in this window yet".into()];
    }
    if c.telemetry.requests == 0 {
        return vec![format!(
            "no telemetry in this window; transcripts have {}. Check `dira otel status`",
            plural(c.transcript.requests, "request")
        )];
    }
    let tokens = c.telemetry.tokens - c.transcript.tokens;
    let cost = c.telemetry.cost_usd - c.transcript.cost_usd;
    let mut out = vec![match (tokens, cost.abs() < 0.00005) {
        (0, true) => "Telemetry and transcripts agree.".to_string(),
        (0, false) => format!(
            "Tokens agree. Claude Code puts the cost {} {} than dira's estimate.",
            dollars(cost.abs()),
            if cost > 0.0 { "higher" } else { "lower" },
        ),
        _ => format!(
            "They differ by {} and {}. The reasons are below.",
            signed_tokens(tokens),
            signed(dollars(cost))
        ),
    }];
    out.push(String::new());
    let row = |name: &str, a: &dira_core::otel::compare::Amount| {
        format!(
            "  {name:<12} {:>6} requests  {:>8} tok  {:>9}",
            a.requests,
            tokens_compact(a.tokens.max(0) as u64),
            dollars(a.cost_usd)
        )
    };
    out.push(row("telemetry", &c.telemetry));
    out.push(row("transcripts", &c.transcript));
    out.push(format!(
        "  {} of {} in both have the same token counts",
        c.identical, c.matched
    ));
    if !c.reasons.is_empty() {
        out.push(String::new());
        out.push(theme::paint(
            "WHERE THE DIFFERENCE IS (telemetry minus transcripts)",
            Role::Muted,
        ));
        for e in &c.reasons {
            out.push(format!(
                "  {:>10}  {:>9}  {} {}",
                signed_tokens(e.amount.tokens),
                signed(dollars(e.amount.cost_usd)),
                plural(e.amount.requests, "request"),
                why(e.reason)
            ));
        }
    }
    if let Some(t) = &c.active_time {
        let hms = crate::format::hms;
        out.push(String::new());
        out.push(theme::paint(
            &format!(
                "ACTIVE TIME ({} with telemetry)",
                plural(t.sessions, "session")
            ),
            Role::Muted,
        ));
        out.push(format!(
            "  {:<12} you {:>8}   agent {:>8}",
            "Claude Code",
            hms(t.telemetry_user_seconds),
            hms(t.telemetry_agent_seconds)
        ));
        out.push(format!(
            "  {:<12} you {:>8}   agent {:>8}",
            "dira",
            hms(t.dira_human_seconds),
            hms(t.dira_agent_seconds)
        ));
        out.push(
            "  Claude Code counts only time at its prompt. dira also counts the time between \
             your prompts, up to the idle limit."
                .into(),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use dira_core::otel::compare::{Amount, Explained};
    use dira_core::protocol::{OtelLaneView, OtelTargetView};

    fn view() -> OtelView {
        let lane = |signal, error: Option<&str>| OtelLaneView {
            signal,
            host: "ingest.example.com".into(),
            sent: 3,
            dropped: 0,
            waiting: if error.is_some() { 12 } else { 0 },
            last_success_at: None,
            error: error.map(str::to_string),
        };
        OtelView {
            enabled: true,
            last_received_at: None,
            refused: 1,
            lost: 0,
            targets: vec![OtelTargetView {
                name: "signoz".into(),
                original: false,
                dira_signals: true,
                signals: vec![
                    lane(Signal::Logs, Some("http 401")),
                    lane(Signal::Metrics, None),
                ],
            }],
        }
    }

    #[test]
    fn status_says_whether_telemetry_arrives_and_what_fails() {
        let short = status_lines(&view(), false).join("\n");
        assert!(short.contains("nothing has arrived yet"), "{short}");
        assert!(
            short.contains("forward to signoz (logs) failing: http 401, 12 waiting"),
            "{short}"
        );
        assert!(
            !short.contains("metrics"),
            "a healthy signal is quiet: {short}"
        );
        let long = status_lines(&view(), true).join("\n");
        assert!(
            long.contains("reduced data and dira's own metrics"),
            "{long}"
        );
        assert!(long.contains("3 exports delivered"), "{long}");
        assert!(status_lines(&OtelView::default(), true)[0].contains("dira otel on"));
    }

    #[test]
    fn compare_opens_with_the_answer() {
        let amount = |requests, tokens, cost_usd| Amount {
            requests,
            tokens,
            cost_usd,
        };
        let mut c = Comparison {
            telemetry: amount(2, 100, 0.0028),
            transcript: amount(2, 100, 0.0019),
            matched: 2,
            identical: 2,
            reasons: vec![Explained {
                reason: Reason::OneHourCache,
                amount: amount(2, 0, 0.0009),
            }],
            active_time: None,
        };
        let text = compare_lines(&c);
        assert_eq!(
            text[0],
            "Tokens agree. Claude Code puts the cost $0.0009 higher than dira's estimate."
        );
        assert!(
            text.join("\n")
                .contains("+$0.0009  2 requests one-hour cache writes"),
            "{text:#?}"
        );
        c.telemetry = c.transcript;
        c.reasons.clear();
        assert_eq!(compare_lines(&c)[0], "Telemetry and transcripts agree.");
        c.telemetry = Amount::default();
        assert!(compare_lines(&c)[0].starts_with("no telemetry"));
        assert!(compare_lines(&Comparison::default())[0].starts_with("nothing to compare"));
    }

    #[test]
    fn a_bad_header_line_is_not_repeated() {
        let ok = parse_header_lines("X-Key: a: b\n\nother: 1\n").unwrap();
        assert_eq!(ok["x-key"], "a: b");
        for bad in ["hunter2", "na me: hunter2", "x: hunter2\u{7f}", "x:"] {
            let e = parse_header_lines(bad).unwrap_err().to_string();
            assert!(!e.contains("hunter2"), "{e}");
        }
    }

    #[test]
    fn managed_settings_that_mention_telemetry_decide_it() {
        assert!(decides_telemetry(
            &serde_json::json!({ "env": { "OTEL_LOGS_EXPORTER": "otlp" } })
        ));
        assert!(!decides_telemetry(
            &serde_json::json!({ "env": { "HTTP_PROXY": "x" } })
        ));
    }
}
