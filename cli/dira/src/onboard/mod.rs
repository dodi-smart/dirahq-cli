//! `dira onboard` — one re-runnable command from a fresh install to capturing.
//!
//! ## Why this exists
//!
//! Before it, four different surfaces told users four different getting-started
//! sequences (the root `--help`, `README.md`, `install.sh`, `install.ps1`), and
//! the two that most people actually saw — the installers — omitted `dira init`
//! entirely. Following them left you with a running daemon that captured
//! nothing, silently, forever. Worse, they recommended `dira daemon start`,
//! which takes the control socket and thereby blocks the `dira daemon install`
//! you actually wanted (D-0009).
//!
//! ## The design rules
//!
//! - **Skip, don't fail.** Every step is independent enough that one bad
//!   harness config should not cost you the daemon service. A step that cannot
//!   run reports why and the wizard continues; the summary collects what is
//!   still open.
//! - **Idempotent and resumable.** Re-running reports `AlreadyDone` for
//!   finished steps and picks up the rest. There is no state file — each step
//!   re-derives its own status from the machine, which is the only version
//!   that cannot go stale.
//! - **One plan, one question.** Everything the run would do is shown first, and
//!   the person answers once (DIRASH-0099).
//! - **Consent for content is given by name.** Knowledge content and Claude
//!   Code's telemetry are never part of a plan nobody asked them into: they need
//!   `--knowledge` and `--otel`, and the plan then says what they send.

pub(crate) mod detect;
pub(crate) mod prompt;
pub(crate) mod steps;

use anyhow::Result;
use dira_core::config::KnowledgeSyncMode;
use dira_core::Config;
use prompt::{Approved, Interactive, Ui};

/// What happened to one step. `Failed` is a record, never a control-flow
/// signal — the runner keeps going and the summary reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StepOutcome {
    Done(String),
    AlreadyDone(String),
    Skipped(String),
    Failed(String),
}

impl StepOutcome {
    pub(crate) fn message(&self) -> &str {
        match self {
            StepOutcome::Done(m)
            | StepOutcome::AlreadyDone(m)
            | StepOutcome::Skipped(m)
            | StepOutcome::Failed(m) => m,
        }
    }

    /// The marker and colour, matching `dira doctor`'s four-shape convention
    /// (`doctor::render::mark`) so onboard output reads like the rest of the
    /// CLI — and, more importantly, so the shapes still distinguish outcomes
    /// once colour is stripped by a pipe.
    fn mark(&self) -> (String, crate::theme::Role) {
        let g = crate::theme::glyphs();
        match self {
            StepOutcome::Done(_) => (g.bullet.to_string(), crate::theme::Role::Engaged),
            StepOutcome::AlreadyDone(_) => (g.dot.to_string(), crate::theme::Role::Faint),
            StepOutcome::Skipped(_) => (g.triangle.to_string(), crate::theme::Role::Compute),
            StepOutcome::Failed(_) => (g.cross.to_string(), crate::theme::Role::Negative),
        }
    }
}

/// A parsed `dira onboard` invocation, independent of clap.
#[derive(Debug, Clone, Default)]
pub(crate) struct Options {
    /// Apply the plan without asking.
    pub yes: bool,
    /// Show the plan and change nothing.
    pub print: bool,
    /// One JSON object on stdout. Never asks, so without `yes` it is the plan.
    pub json: bool,
    /// A runner with nobody at it: see [`Options::resolve`].
    pub ci: bool,
    pub no_service: bool,
    pub no_login: bool,
    pub no_skill: bool,
    pub no_zavet: bool,
    /// Don't commit cloud-agent capture wiring (`.dira/`, project hook
    /// configs) into this repo.
    pub no_cloud: bool,
    /// Receive Claude Code's telemetry. Off unless asked for.
    pub otel: bool,
    /// Wire exactly these, bypassing detection.
    pub harness: Vec<String>,
    /// The tier from `--knowledge`. `None` leaves it as it is.
    pub knowledge: Option<KnowledgeSyncMode>,
    /// What `--ci` links with.
    pub runner_token: Option<String>,
    /// Somebody can approve a login right now. Set by [`run`].
    pub person: bool,
}

impl Options {
    /// Fold `--ci` into the other options before anything reads them.
    ///
    /// A runner gets what capture needs and nothing that outlives the job or
    /// needs a person: hooks, a daemon for this job and a link by runner token.
    /// No login service, browser, keychain, skill, plugin or change to the repo.
    pub fn resolve(&mut self) {
        if self.ci {
            self.yes = true;
            self.no_zavet = true;
            self.no_cloud = true;
            self.no_skill = true;
        }
    }
}

/// What the plan does about one thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    /// Something will change.
    Change,
    /// It is right already.
    Keep,
    /// It is not done, and the text says why or how to get it.
    Skip,
}

/// One line of the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Planned {
    /// The step it belongs to, as in the summary.
    pub step: String,
    pub action: Action,
    pub text: String,
}

fn planned(step: &str, action: Action, text: impl Into<String>) -> Planned {
    Planned {
        step: step.into(),
        action,
        text: text.into(),
    }
}

/// `dira onboard`: look at the machine, show one plan, ask once, apply it.
pub(crate) async fn run(config: &Config, mut opts: Options) -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_default();
    opts.resolve();
    let interactive = prompt::is_interactive();
    opts.person = interactive && !opts.ci && !opts.json;
    // Mutable: `steps::device` writes `device_linked` back on a successful
    // link, so the knowledge step's "pending" caveat and the closing
    // dashboard hint, both later in this same run, see it.
    let mut state = detect::run(config, &cwd).await;
    let skills = crate::skill::copies(&steps::agents(&state, &opts));
    let plan = plan(config, &state, &skills, &opts).await;
    let changes = plan.iter().any(|p| p.action == Action::Change);
    let notice = opts.person && !opts.print && crate::analytics::notice_due(config);

    // For `--json`, everything the steps print goes to stderr from here on.
    let quiet = if opts.json {
        Some(crate::stdio::StdoutToStderr::start()?)
    } else {
        print_plan(&plan, &opts);
        if notice {
            println!("\n{}", dira_core::analytics::NOTICE);
        }
        None
    };

    // Neither a terminal nor `--yes`: showing the plan and exiting 0 is the
    // only defensible behaviour. Prompting would hang a CI job forever, and
    // silently assuming every default would make persistent system changes
    // nobody asked for.
    let refused = if opts.print {
        Some("Nothing was changed.")
    } else if opts.yes || !changes {
        None
    } else if !opts.person {
        Some("Nothing was changed: this is not a terminal. Add --yes to apply the plan.")
    } else if !Interactive.confirm("\nApply this plan?", true) {
        Some(
            "Nothing was changed. `dira onboard --help` lists the --no-... options that leave \
             parts out.",
        )
    } else {
        None
    };
    if let Some(why) = refused {
        if let Some(quiet) = quiet {
            drop(quiet);
            println!("{}", report_json(&plan, None));
        } else {
            println!("\n{why}");
        }
        return Ok(());
    }

    let results = apply(config, &mut state, &skills, &opts).await;
    // Only now is there a data directory to remember it in.
    if notice {
        crate::analytics::mark_told(config);
    }
    if let Some(quiet) = quiet {
        drop(quiet);
        println!("{}", report_json(&plan, Some(&results)));
    } else {
        print_summary(&results);
        print_open_items(&state, &opts, &results);
    }
    if results
        .iter()
        .any(|(_, o)| matches!(o, StepOutcome::Failed(_)))
    {
        return Err(crate::Exit::failed(1).into());
    }
    Ok(())
}

/// Run every step, in dependency order. None of them ends the run.
async fn apply(
    config: &Config,
    state: &mut detect::State,
    skills: &[crate::skill::Copy],
    opts: &Options,
) -> Vec<(String, StepOutcome)> {
    // The person answered for the whole plan, so no step asks again.
    let mut ui: Box<dyn Ui> = Box::new(Approved);
    let ui = ui.as_mut();
    let mut results: Vec<(String, StepOutcome)> = Vec::new();

    results.extend(steps::harnesses(config, state, opts, ui).await);
    results.push(("skill".into(), steps::skill(skills, opts)));
    results.push((
        "daemon".into(),
        steps::daemon(config, state, opts, ui).await,
    ));
    results.push(("login".into(), steps::device(config, state, opts, ui).await));
    results.push(("zavet".into(), steps::zavet_plugin(state, opts, ui)));
    results.push((
        "zavet:repo".into(),
        steps::zavet_repo(&crate::zavet_install::SystemRunner, state, opts, ui),
    ));
    results.push((
        "zavet:specs".into(),
        steps::zavet_spec_sources(
            &crate::zavet_install::SystemRunner,
            &|| {
                crate::zavet_install::plugin_root_offline()
                    .or_else(crate::zavet_install::plugin_root)
            },
            state,
            opts,
            // Re-stat: the scaffold step above may have just created it.
            state
                .repo_root
                .as_deref()
                .is_some_and(|r| r.join(dira_core::zavet::ZAVET_DIR).is_dir()),
            ui,
        ),
    ));
    results.push(("repo".into(), steps::repo(config, state, opts, ui).await));
    results.push(("otel".into(), steps::otel(config, state, opts, ui).await));
    // Knowledge last: it writes config the daemon reads at startup, so the value
    // is on disk before the *next* start; the summary says so when a restart is
    // still needed.
    results.push((
        "knowledge".into(),
        steps::knowledge(state, opts, ui, &|raw: &str| {
            crate::config_cmd::set_quiet(config, "sync.knowledge", raw)
        }),
    ));
    results
}

/// Everything a run would do, from what detection learned. Reads, never writes.
async fn plan(
    config: &Config,
    state: &detect::State,
    skills: &[crate::skill::Copy],
    opts: &Options,
) -> Vec<Planned> {
    use Action::{Change, Keep, Skip};
    let mut out = Vec::new();

    if opts.harness.is_empty() {
        let wirable = state.wirable();
        for h in &wirable {
            let text = format!("wire {}: report its sessions to dira", h.probe.label);
            out.push(planned("harness", Change, text));
        }
        let wired: Vec<&str> = state
            .harnesses
            .iter()
            .filter(|h| h.wired)
            .map(|h| h.probe.label)
            .collect();
        if !wired.is_empty() {
            let text = format!("{} already wired", wired.join(", "));
            out.push(planned("harness", Keep, text));
        } else if wirable.is_empty() {
            out.push(planned("harness", Skip, "no coding agent found to wire"));
        }
    } else {
        for h in &opts.harness {
            out.push(planned("harness", Change, format!("wire {h}, as asked")));
        }
    }

    if opts.no_skill {
        out.push(planned("skill", Skip, "the dira skill (--no-skill)"));
    }
    for c in skills.iter().filter(|_| !opts.no_skill) {
        use crate::skill::State as S;
        let path = c.path.display();
        out.push(match c.state {
            S::Missing => planned(
                "skill",
                Change,
                format!("teach {} to use dira: {path}", c.readers),
            ),
            S::Outdated => planned("skill", Change, format!("update the dira skill in {path}")),
            S::Current => planned("skill", Keep, format!("{path} is current")),
            S::NotOurs => planned("skill", Skip, format!("{path} is yours, so it stays")),
        });
    }

    out.push(if opts.ci {
        if state.daemon_running() {
            planned("daemon", Keep, "dirad is running")
        } else {
            planned("daemon", Change, "start dirad for this job")
        }
    } else if opts.no_service {
        planned("daemon", Skip, "the daemon service (--no-service)")
    } else if state.supervised() {
        planned("daemon", Keep, "dirad already runs as a login service")
    } else {
        planned("daemon", Change, "install dirad as a login service")
    });

    out.push(match steps::login_plan(state, opts) {
        steps::LoginPlan::Linked => planned("login", Keep, "this device is already linked"),
        steps::LoginPlan::Skip(why) => planned("login", Skip, why),
        steps::LoginPlan::Token => planned("login", Change, "link this device by runner token"),
        steps::LoginPlan::Browser => planned(
            "login",
            Change,
            format!(
                "link this device: opens {} for you to approve",
                config.cloud_url.as_deref().unwrap_or("the cloud")
            ),
        ),
    });

    if opts.no_zavet {
        out.push(planned("zavet", Skip, "zavet (--no-zavet)"));
    } else {
        out.push(if state.zavet_installed {
            planned("zavet", Keep, "the zavet plugin is already installed")
        } else if !state.claude_present {
            planned("zavet", Skip, "the zavet plugin needs Claude Code on PATH")
        } else {
            planned(
                "zavet",
                Change,
                "install the zavet plugin, which records why decisions were made",
            )
        });
        out.push(match (&state.repo_root, state.has_zavet_dir) {
            (None, _) => planned("zavet:repo", Skip, "no .zavet/: not in a git repo"),
            (Some(r), true) => planned(
                "zavet:repo",
                Keep,
                format!("{} already has .zavet/", r.display()),
            ),
            (Some(_), false) if !state.zavet_installed && !state.claude_present => {
                planned("zavet:repo", Skip, "no .zavet/: it needs the zavet plugin")
            }
            (Some(r), false) => planned(
                "zavet:repo",
                Change,
                format!("scaffold .zavet/ in {}", r.display()),
            ),
        });
        // The plan reads only what detection already learned (stats and one
        // config read), never the step's own fresh re-stat, which could see
        // a `.zavet/` that does not exist yet.
        let missing: Vec<String> = state
            .spec_frameworks
            .iter()
            .filter(|k| !state.spec_declared.contains(k))
            .cloned()
            .collect();
        if !missing.is_empty() {
            // Rule files come with the link; the plan names them (a pure
            // lookup by kind, still no I/O).
            let rules = steps::rule_names(&missing)
                .map(|r| format!("; brings {r} into agent context"))
                .unwrap_or_default();
            let text = format!(
                "link {} to zavet spec sources{rules}",
                steps::kind_names(&missing)
            );
            out.push(planned("zavet:specs", Change, text));
        }
    }

    let repo = steps::cloud_plan(state, opts);
    out.push(planned("repo", repo.action(), repo.describe()));

    out.push(if state.otel_on {
        planned(
            "otel",
            Keep,
            "Claude Code's telemetry already comes to dira",
        )
    } else if !opts.otel {
        planned(
            "otel",
            Skip,
            "Claude Code's telemetry stays off (--otel turns it on, on this machine only)",
        )
    } else {
        let options = crate::otel_cmd::OnOptions {
            print: true,
            ..steps::OTEL
        };
        let text = match crate::otel_cmd::turn_on(config, options).await {
            Ok(lines) => format!("receive Claude Code's telemetry. {}", lines.join("\n    ")),
            Err(e) => format!("receive Claude Code's telemetry, which will fail: {e}"),
        };
        planned("otel", Change, text)
    });

    out.push(match opts.knowledge {
        Some(tier) if tier != state.knowledge => {
            let text = format!(
                "set knowledge sync to `{}`\n{}",
                tier.as_str(),
                steps::KNOWLEDGE_DISCLOSURE
            );
            planned("knowledge", Change, text)
        }
        _ => planned(
            "knowledge",
            Keep,
            format!("knowledge sync stays `{}`", state.knowledge.as_str()),
        ),
    });
    out
}

fn print_plan(plan: &[Planned], opts: &Options) {
    let g = crate::theme::glyphs();
    println!("dira onboard would:");
    for p in plan {
        let (mark, role) = match p.action {
            Action::Change => (g.bullet.to_string(), crate::theme::Role::Engaged),
            Action::Keep => (g.dot.to_string(), crate::theme::Role::Faint),
            Action::Skip => (g.triangle.to_string(), crate::theme::Role::Compute),
        };
        let word = match p.action {
            Action::Change => "",
            Action::Keep => "keep: ",
            Action::Skip => "skip: ",
        };
        println!("  {} {word}{}", crate::theme::paint(&mark, role), p.text);
    }
    if opts.yes && !opts.print {
        println!();
    }
}

/// The `--json` answer. `results` is `None` when nothing was applied.
fn report_json(plan: &[Planned], results: Option<&[(String, StepOutcome)]>) -> serde_json::Value {
    let plan: Vec<_> = plan
        .iter()
        .map(|p| {
            let action = match p.action {
                Action::Change => "change",
                Action::Keep => "keep",
                Action::Skip => "skip",
            };
            serde_json::json!({ "step": p.step, "action": action, "text": p.text })
        })
        .collect();
    let failed = |o: &StepOutcome| matches!(o, StepOutcome::Failed(_));
    let steps: Vec<_> = results
        .unwrap_or_default()
        .iter()
        .map(|(step, o)| {
            let status = match o {
                StepOutcome::Done(_) => "done",
                StepOutcome::AlreadyDone(_) => "already_done",
                StepOutcome::Skipped(_) => "skipped",
                StepOutcome::Failed(_) => "failed",
            };
            serde_json::json!({ "step": step, "status": status, "message": o.message() })
        })
        .collect();
    serde_json::json!({
        "applied": results.is_some(),
        "ok": !results.unwrap_or_default().iter().any(|(_, o)| failed(o)),
        "plan": plan,
        "steps": steps,
    })
}

fn print_summary(results: &[(String, StepOutcome)]) {
    println!("\nonboarding summary");
    for (name, outcome) in results {
        let (mark, role) = outcome.mark();
        println!(
            "  {} {:<14} {}",
            crate::theme::paint(&mark, role),
            name,
            outcome.message()
        );
    }
}

/// How to go on after `step` failed.
fn next_command(step: &str) -> &'static str {
    match step.split(':').next().unwrap_or(step) {
        "harness" => "dira init <harness> --global",
        "skill" => "dira skill install",
        "daemon" => "dira daemon install",
        "login" => "dira login",
        "zavet" => "dira zavet install",
        "repo" => "dira repo add",
        "otel" => "dira otel on",
        "knowledge" => "dira config set sync.knowledge <tier>",
        _ => "dira onboard",
    }
}

/// The closing block: what is still open, in the order it should be dealt
/// with. Only genuinely-open items appear — a run with nothing outstanding
/// ends on the summary.
fn print_open_items(state: &detect::State, opts: &Options, results: &[(String, StepOutcome)]) {
    let mut open: Vec<String> = Vec::new();

    for (name, _) in results
        .iter()
        .filter(|(_, o)| matches!(o, StepOutcome::Failed(_)))
    {
        open.push(format!(
            "{name} failed, see above. Go on with `{}`, or run `dira onboard` again",
            next_command(name)
        ));
    }

    if !state.device_linked
        && results
            .iter()
            .any(|(n, o)| n == "login" && matches!(o, StepOutcome::Skipped(_)))
    {
        let how = if opts.ci {
            "set DIRA_RUNNER_TOKEN"
        } else {
            "run `dira login`"
        };
        open.push(format!(
            "to link this device, {how} (local capture works meanwhile)"
        ));
    }

    // The scaffold is structurally complete but semantically empty: RULES.md
    // ships with a placeholder line. Saying so is the difference between a
    // knowledge layer and an untouched template.
    if results
        .iter()
        .any(|(n, o)| n == "zavet:repo" && matches!(o, StepOutcome::Done(_)))
    {
        open.push(
            "restart Claude Code, then run `/zavet:init` to write this repo's standing rules \
             — the scaffold ships with a placeholder"
                .into(),
        );
        open.push(
            "git hooks are staged but not active: dira never sets core.hooksPath. \
             Run `git config core.hooksPath .zavet/githooks` yourself if you want them"
                .into(),
        );
    }

    if results
        .iter()
        .any(|(n, o)| n == "repo" && matches!(o, StepOutcome::Done(_)))
    {
        open.push(
            "commit the cloud wiring (.dira/, .claude/settings.json, .cursor/hooks.json) so \
             cloud agents pick it up"
                .into(),
        );
        open.push(
            "per cloud environment (not per repo): set DIRA_RUNNER_TOKEN and allow the cloud \
             host — `dira cloud init --print` shows the snippets; see docs/cloud-runtimes.md"
                .into(),
        );
    }

    if results
        .iter()
        .any(|(n, o)| n == "otel" && matches!(o, StepOutcome::Done(_)))
    {
        open.push("start a new Claude Code session: open ones send no telemetry yet".into());
    }

    if let Some((_, StepOutcome::Done(_))) = results.iter().find(|(n, _)| n == "knowledge") {
        if state.device_linked {
            open.push(
                "set your workspace's knowledge tier to the same in the dashboard \
                 (ZAVET · KNOWLEDGE SYNC) — both ends must agree before bodies are stored"
                    .into(),
            );
        }
        open.push("restart the daemon to pick up the new config: `dira daemon restart`".into());
    }

    if !open.is_empty() {
        println!("\nstill to do");
        for item in &open {
            println!("  {} {item}", crate::theme::glyphs().arrow);
        }
    }

    println!("\nverify anytime with `dira doctor` (add --probe to prove capture end to end).");
}

/// Parse `--knowledge`.
pub(crate) fn parse_knowledge(raw: &str) -> Result<KnowledgeSyncMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Ok(KnowledgeSyncMode::Off),
        "metadata" => Ok(KnowledgeSyncMode::Metadata),
        "full" => Ok(KnowledgeSyncMode::Full),
        other => Err(anyhow::anyhow!(
            "--knowledge must be one of: off, metadata, full (got `{other}`)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knowledge_parses_the_three_tiers_and_rejects_others() {
        assert_eq!(parse_knowledge("off").unwrap(), KnowledgeSyncMode::Off);
        assert_eq!(
            parse_knowledge("METADATA").unwrap(),
            KnowledgeSyncMode::Metadata
        );
        assert_eq!(parse_knowledge(" full ").unwrap(), KnowledgeSyncMode::Full);
        assert!(parse_knowledge("everything").is_err());
    }

    /// The four outcomes must be visually distinct without colour, because
    /// piped output loses it — the same reason `dira doctor` uses four shapes.
    #[test]
    fn every_outcome_has_a_distinct_glyph() {
        let outcomes = [
            StepOutcome::Done("a".into()),
            StepOutcome::AlreadyDone("b".into()),
            StepOutcome::Skipped("c".into()),
            StepOutcome::Failed("d".into()),
        ];
        let marks: Vec<String> = outcomes.iter().map(|o| o.mark().0).collect();
        let unique: std::collections::HashSet<&String> = marks.iter().collect();
        assert_eq!(unique.len(), marks.len(), "glyphs collide: {marks:?}");
    }

    /// `--yes` accepts the plan, and content sync is only in it by name.
    #[tokio::test]
    async fn yes_never_turns_on_what_nobody_asked_for() {
        let mut opts = Options {
            yes: true,
            ..Options::default()
        };
        opts.resolve();
        assert_eq!(opts.knowledge, None);
        let plan = plan(&Config::default(), &base_cloud_state(), &[], &opts).await;
        for step in ["knowledge", "otel"] {
            let p = plan.iter().find(|p| p.step == step).unwrap();
            assert_ne!(p.action, Action::Change, "{p:?}");
        }
    }

    /// The plan is where the person consents to content, so it says what goes.
    #[tokio::test]
    async fn a_plan_that_sends_content_names_the_content() {
        let opts = Options {
            knowledge: Some(KnowledgeSyncMode::Full),
            ..Options::default()
        };
        let plan = plan(&Config::default(), &base_cloud_state(), &[], &opts).await;
        let p = plan.iter().find(|p| p.step == "knowledge").unwrap();
        assert_eq!(p.action, Action::Change);
        for phrase in ["record bodies", "trailer", "check commands"] {
            assert!(p.text.contains(phrase), "{phrase}: {}", p.text);
        }
    }

    /// A runner's plan has nothing that needs a person or outlives the job.
    #[tokio::test]
    async fn a_ci_plan_starts_a_daemon_and_nothing_that_outlives_the_job() {
        let mut opts = Options {
            ci: true,
            ..Options::default()
        };
        opts.resolve();
        assert!(opts.yes);
        let state = detect::State {
            claude_present: true,
            repo_root: Some("/tmp/dira-ci-plan".into()),
            ..base_cloud_state()
        };
        let changes = |opts: Options, state: detect::State| async move {
            plan(&Config::default(), &state, &[], &opts)
                .await
                .into_iter()
                .filter(|p| p.action == Action::Change)
                .map(|p| p.text)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            changes(opts.clone(), state.clone()).await,
            ["start dirad for this job"]
        );
        opts.runner_token = Some("rt".into());
        assert_eq!(
            changes(opts, state).await,
            [
                "start dirad for this job",
                "link this device by runner token"
            ]
        );
    }

    #[test]
    fn the_json_report_says_whether_anything_was_applied_and_what_failed() {
        let plan = [planned("daemon", Action::Change, "x")];
        let v = report_json(&plan, None);
        assert_eq!((&v["applied"], &v["ok"]), (&false.into(), &true.into()));
        assert_eq!(v["plan"][0]["action"], "change");
        let results = [
            ("harness:claude".to_string(), StepOutcome::Done("a".into())),
            ("daemon".to_string(), StepOutcome::Failed("b".into())),
        ];
        let v = report_json(&plan, Some(&results));
        assert_eq!((&v["applied"], &v["ok"]), (&true.into(), &false.into()));
        assert_eq!(v["steps"][1]["status"], "failed");
        assert_eq!(v["steps"][0]["status"], "done", "a failure hides nothing");
        assert_eq!(
            next_command("harness:claude"),
            "dira init <harness> --global"
        );
    }

    fn base_cloud_state() -> detect::State {
        detect::State::empty()
    }

    /// `print_plan`'s cloud line and `cloud_repo`'s outcome must never
    /// disagree about what a run would do — both are read off
    /// `steps::cloud_plan` rather than re-deriving the decision, so this pins
    /// that a skip reason from the plan is exactly the reason the step
    /// reports. The applier panics on any call, proving the step never
    /// reaches it for a skip.
    #[tokio::test]
    async fn cloud_plan_and_cloud_repo_agree_on_skips() {
        use super::prompt::test_ui::ScriptedUi;

        struct Boom;
        impl steps::CloudApplier for Boom {
            fn apply<'a>(
                &'a self,
                _root: &'a std::path::Path,
                _req: &'a crate::cloud_init::ApplyRequest<'a>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = anyhow::Result<crate::cloud_init::Applied>>
                        + 'a,
                >,
            > {
                panic!("a skip must never reach the applier")
            }
        }

        // --no-cloud.
        let opts = Options {
            no_cloud: true,
            ..Options::default()
        };
        let state = base_cloud_state();
        assert_eq!(
            steps::cloud_plan(&state, &opts),
            steps::CloudPlan::Skip("--no-cloud".into())
        );
        let mut ui = ScriptedUi::new();
        assert_eq!(
            steps::cloud_repo(&Boom, &state, &opts, &mut ui).await,
            StepOutcome::Skipped("--no-cloud".into())
        );

        // Not inside a git repository.
        let opts = Options::default();
        let state = base_cloud_state();
        let plan_reason = match steps::cloud_plan(&state, &opts) {
            steps::CloudPlan::Skip(r) => r,
            other => panic!("expected Skip, got {other:?}"),
        };
        assert!(plan_reason.contains("not inside a git repository"));
        let mut ui = ScriptedUi::new();
        match steps::cloud_repo(&Boom, &state, &opts, &mut ui).await {
            StepOutcome::Skipped(r) => assert_eq!(r, plan_reason),
            other => panic!("expected Skipped, got {other:?}"),
        }

        // --harness names no cloud-capable harness.
        let opts = Options {
            harness: vec!["codex".into()],
            ..Options::default()
        };
        let state = detect::State {
            repo_root: Some(std::path::PathBuf::from("/tmp/dira-cloud-plan-test")),
            ..base_cloud_state()
        };
        let plan_reason = match steps::cloud_plan(&state, &opts) {
            steps::CloudPlan::Skip(r) => r,
            other => panic!("expected Skip, got {other:?}"),
        };
        assert!(plan_reason.contains("no cloud-capable harness"));
        let mut ui = ScriptedUi::new();
        match steps::cloud_repo(&Boom, &state, &opts, &mut ui).await {
            StepOutcome::Skipped(r) => assert_eq!(r, plan_reason),
            other => panic!("expected Skipped, got {other:?}"),
        }
    }
}
