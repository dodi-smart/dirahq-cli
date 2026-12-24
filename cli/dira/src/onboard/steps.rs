//! The individual steps of the waterfall.
//!
//! Every step takes `&State` plus a `&mut dyn Ui` and returns a
//! [`StepOutcome`]. None of them abort the run: a failure is recorded and the
//! wizard continues, because the steps are independent enough that one broken
//! harness config should not cost you the daemon service or the device link.

use super::detect::State;
use super::prompt::Ui;
use super::{Options, StepOutcome};
use crate::init::{self, OnUnparseable};
use dira_core::config::KnowledgeSyncMode;
use dira_core::Config;
use std::path::{Path, PathBuf};

/// Which harness ids to wire, before any of them are actually wired.
///
/// Pulled out of [`harnesses`] so target *selection* is testable without
/// paying for target *wiring*: the loop in `harnesses()` dispatches to
/// `init::wire`, which writes real harness configs (project- or
/// global-scope files under `$HOME`). A test must never call `harnesses()`
/// in-process for the same reason B1 moved `steps::knowledge` off a direct
/// `config_cmd::set_quiet` call — it is a real write with no test seam.
///
/// An explicit `--harness` list bypasses detection entirely and is returned
/// as-is, unprompted: the user has told us what they run, and a probe that
/// disagrees is the probe's problem, not theirs.
pub(crate) fn wiring_targets(state: &State, opts: &Options, ui: &mut dyn Ui) -> Vec<String> {
    if !opts.harness.is_empty() {
        return opts.harness.clone();
    }
    state
        .wirable()
        .into_iter()
        .filter(|h| {
            let how = match (h.on_path, h.has_config_dir) {
                (true, true) => "found on PATH and configured",
                (true, false) => "found on PATH",
                _ => "config directory found",
            };
            ui.confirm(&format!("Wire {} ({how})?", h.probe.label), true)
        })
        .map(|h| h.probe.id.to_string())
        .collect()
}

/// Step 2 — wire the harnesses.
///
/// Wires every harness the user confirms, in one pass. This is the step that
/// removes the "one `dira init` per harness" trap: previously nothing wired
/// more than one at a time, so the landing page had to warn people not to
/// assume a flag existed.
pub(crate) async fn harnesses(
    config: &Config,
    state: &State,
    opts: &Options,
    ui: &mut dyn Ui,
) -> Vec<(String, StepOutcome)> {
    let mut out = Vec::new();

    // Nothing to offer and nothing named explicitly: a distinct outcome from
    // "asked and the user declined everything", which `wiring_targets`
    // collapses to the same empty `Vec` — so this has to be checked before
    // calling it, not after.
    if opts.harness.is_empty() && state.wirable().is_empty() {
        let all_wired = state.harnesses.iter().any(|h| h.wired);
        return vec![(
            "harnesses".into(),
            if all_wired {
                StepOutcome::AlreadyDone("every detected harness is already wired".into())
            } else {
                StepOutcome::Skipped(
                    "no AI harness detected — install one, then re-run `dira onboard`".into(),
                )
            },
        )];
    }

    let targets = wiring_targets(state, opts, ui);

    for id in targets {
        let id = id.as_str();
        let label = super::detect::HARNESSES
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.label)
            .unwrap_or(id);

        // Two deliberate differences from a bare `dira init`:
        //
        // **Global scope.** `dira init` defaults to project scope, writing
        // `.claude/settings.json` into cwd — right for a command you run
        // inside the repo you want tracked. Onboarding is setting up a
        // *machine*, and project scope would silently wire only whichever
        // directory you happened to be standing in, leaving every other repo
        // uncaptured with no indication why. Grok ignores this and is always
        // user-level regardless.
        //
        // **`Refuse`, not `Overwrite`.** Onboarding writes several files the
        // user never named individually, so silently discarding an
        // unparseable config would be a surprise in a way it isn't for `dira
        // init`, where the user typed that exact path.
        let res = init::wire(id, config, true, false, OnUnparseable::Refuse).await;

        let outcome = match res {
            Ok(w) if w.path.is_none() => {
                StepOutcome::Skipped(w.note.unwrap_or_else(|| format!("{label} is print-only")))
            }
            Ok(w) if w.already_wired() => {
                StepOutcome::AlreadyDone(format!("{label} hooks already wired"))
            }
            Ok(w) => StepOutcome::Done(format!(
                "wired {label} ({} event(s)) → {}",
                w.events_added,
                w.path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            )),
            Err(e) => StepOutcome::Failed(format!("{label}: {e}")),
        };
        out.push((format!("harness:{id}"), outcome));
    }
    out
}

/// Step 3 — put the daemon under a service manager.
///
/// The trap this closes: `dira daemon install` cannot bind the control socket
/// while a bare-started daemon holds it (D-0009 makes the socket the
/// single-instance guard), and the old installer's Next-steps told everyone
/// to run `dira daemon start` first. So a plain "run install" here would fail
/// for exactly the users who followed the documented path. Stopping first is
/// not a convenience — it is the only ordering that works.
pub(crate) async fn daemon(
    config: &Config,
    state: &State,
    opts: &Options,
    ui: &mut dyn Ui,
) -> StepOutcome {
    // Installed or not, the daemon captures nothing until this is dealt with.
    if let Err(e) = dira_core::Store::check_compatible(&config.db_path) {
        return StepOutcome::Failed(e.to_string());
    }
    if opts.ci {
        // Before the daemon starts: from then on it may read the key.
        let store = dira_core::Store::open(&config.db_path).await;
        let kept = match &store {
            Ok(store) => dira_core::identity::keep_secrets_in_store(store).await,
            Err(e) => return StepOutcome::Failed(format!("could not open the store: {e}")),
        };
        if let Err(e) = kept {
            return StepOutcome::Failed(e.to_string());
        }
        if state.daemon_running() {
            return StepOutcome::AlreadyDone("dirad is running".into());
        }
        return match crate::daemon::start(config).await {
            Ok(()) => StepOutcome::Done("started dirad for this job".into()),
            Err(e) => StepOutcome::Failed(format!("could not start dirad: {e}")),
        };
    }
    if opts.no_service {
        return StepOutcome::Skipped("--no-service".into());
    }
    if state.supervised() {
        let how = crate::daemon::supervision_label(&state.supervision)
            .unwrap_or_else(|| "a service manager".to_string());
        return StepOutcome::AlreadyDone(format!("daemon already supervised ({how})"));
    }
    if !ui.confirm(
        "Install dirad as a login service so it survives reboots?",
        true,
    ) {
        // Declining the service is not declining the daemon: an unsupervised
        // daemon still captures for this session, which is strictly better
        // than nothing running at all.
        if state.daemon_running() {
            return StepOutcome::Skipped("declined; daemon is running unsupervised".into());
        }
        return match crate::daemon::start(config).await {
            Ok(()) => {
                StepOutcome::Done("started dirad (not supervised — dies with a reboot)".into())
            }
            Err(e) => StepOutcome::Failed(format!("could not start dirad: {e}")),
        };
    }

    // No pre-stop here any more: `daemon::install` stops an unmanaged daemon
    // itself and waits for it to exit. This step used to do it, and so did both
    // installers — while a bare `dira daemon install`, the caller that needed it
    // most, did not. The ordering is unchanged; it just lives where it cannot be
    // forgotten (#123).
    match crate::daemon::install_with_supervision(config, state.supervision.clone()).await {
        Ok(()) => StepOutcome::Done("installed dirad as a login service".into()),
        // Falling back to a bare start is the honest answer when the service
        // manager refuses (a container with no systemd session, a locked-down
        // launchd): capture works now, and the summary says it will not
        // survive a reboot.
        Err(e) if state.daemon_running() && crate::daemon::is_up(config).await => {
            StepOutcome::AlreadyDone(format!(
                "dirad is running, but not as a login service, so a reboot stops it: {e}"
            ))
        }
        Err(e) => match crate::daemon::start(config).await {
            Ok(()) => StepOutcome::Done(format!(
                "dirad is running, but not as a login service, so a reboot stops it: {e}"
            )),
            Err(e2) => StepOutcome::Failed(format!(
                "service install failed ({e}); start also failed ({e2})"
            )),
        },
    }
}

/// What the login step will do. Shared by the plan and the step.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LoginPlan {
    Linked,
    /// With the runner token of `--ci`.
    Token,
    Browser,
    Skip(String),
}

pub(crate) fn login_plan(state: &State, opts: &Options) -> LoginPlan {
    if state.device_linked {
        LoginPlan::Linked
    } else if opts.no_login {
        LoginPlan::Skip("the cloud link (--no-login)".into())
    } else if opts.ci {
        match opts.runner_token {
            Some(_) => LoginPlan::Token,
            None => LoginPlan::Skip(format!(
                "the cloud link: {} is not set, so nothing syncs",
                crate::device::ENV_RUNNER_TOKEN
            )),
        }
    } else if opts.person {
        LoginPlan::Browser
    } else {
        LoginPlan::Skip("the cloud link needs you at a terminal: run `dira login`".into())
    }
}

/// Step — link this device, in the browser or with a runner token.
///
/// Local capture is fully functional unlinked; only sync and billables need
/// this, so a login nobody approves does not stop the rest.
///
/// Takes `state` by mutable reference and flips `device_linked` on a
/// successful link: the knowledge step's "(pending — nothing syncs until this
/// device is linked)" caveat and `print_open_items`' both-ends dashboard hint
/// both read that flag, and both run after this step in the same `run()` —
/// without the write-back, a device linked mid-run still read as unlinked to
/// everything downstream of it.
pub(crate) async fn device(
    config: &Config,
    state: &mut State,
    opts: &Options,
    ui: &mut dyn Ui,
) -> StepOutcome {
    use crate::login;
    match login_plan(state, opts) {
        LoginPlan::Linked => StepOutcome::AlreadyDone("device already linked".into()),
        LoginPlan::Skip(why) => StepOutcome::Skipped(why),
        LoginPlan::Token => {
            match crate::device::link(config, None, None, opts.runner_token.clone()).await {
                Ok(()) => {
                    state.device_linked = true;
                    StepOutcome::Done("device linked by runner token".into())
                }
                Err(e) => StepOutcome::Failed(format!("link failed: {e}")),
            }
        }
        LoginPlan::Browser => {
            let show = |a: &login::Approval| {
                let opened = crate::browser::open(&a.url);
                for line in login::approval_lines(a, opened) {
                    println!("{line}");
                }
            };
            ui.say("");
            let done = login::login(config, &Default::default(), &show, login::cancelled()).await;
            // Watching for Ctrl-C took it over for good. Give it back its meaning.
            tokio::spawn(async {
                login::cancelled().await;
                std::process::exit(130);
            });
            match done {
                Ok(login::Outcome::Linked { device_id, .. }) => {
                    state.device_linked = true;
                    StepOutcome::Done(format!("linked as {device_id}"))
                }
                Ok(login::Outcome::AlreadyLinked { .. }) => {
                    state.device_linked = true;
                    StepOutcome::AlreadyDone("device already linked".into())
                }
                Err(f) if f.kind == "cancelled" => {
                    StepOutcome::Skipped("cancelled; `dira login` links it later".into())
                }
                Err(f) => StepOutcome::Failed(f.message),
            }
        }
    }
}

/// The harnesses the skill is for: the ones named, else the ones found.
pub(crate) fn agents<'a>(state: &'a State, opts: &'a Options) -> Vec<&'a str> {
    if opts.harness.is_empty() {
        let found = state.harnesses.iter().filter(|h| h.present());
        found.map(|h| h.probe.id).collect()
    } else {
        opts.harness.iter().map(String::as_str).collect()
    }
}

/// Step — write or update the dira skill.
pub(crate) fn skill(copies: &[crate::skill::Copy], opts: &Options) -> StepOutcome {
    use crate::skill::State as S;
    if opts.no_skill {
        return StepOutcome::Skipped(if opts.ci { "--ci" } else { "--no-skill" }.into());
    }
    if copies.is_empty() {
        return StepOutcome::Skipped("no coding agent to teach".into());
    }
    let changes = copies
        .iter()
        .any(|c| matches!(c.state, S::Missing | S::Outdated));
    match crate::skill::install(copies) {
        Ok(lines) if changes => StepOutcome::Done(lines.join("; ")),
        Ok(lines) => StepOutcome::AlreadyDone(lines.join("; ")),
        Err(e) => StepOutcome::Failed(format!("{e:#}")),
    }
}

/// How onboarding turns telemetry on: reduced, and still forwarded to a
/// collector the user already had.
pub(crate) const OTEL: crate::otel_cmd::OnOptions = crate::otel_cmd::OnOptions {
    print: false,
    original: false,
    forward: true,
};

/// Step — receive Claude Code's telemetry, only with `--otel`.
pub(crate) async fn otel(
    config: &Config,
    state: &State,
    opts: &Options,
    ui: &mut dyn Ui,
) -> StepOutcome {
    if state.otel_on {
        return StepOutcome::AlreadyDone("Claude Code's telemetry already comes to dira".into());
    }
    if !opts.otel {
        return StepOutcome::Skipped("off; `dira otel on` turns it on".into());
    }
    match crate::otel_cmd::turn_on(config, OTEL).await {
        Ok(lines) => {
            for line in lines {
                ui.say(&line);
            }
            StepOutcome::Done("Claude Code sends its telemetry to dira".into())
        }
        Err(e) => StepOutcome::Failed(format!("{e:#}")),
    }
}

/// Step — this repo: its cloud wiring, and the daemon knowing about it. The
/// same as `dira repo add`.
pub(crate) async fn repo(
    config: &Config,
    state: &State,
    opts: &Options,
    ui: &mut dyn Ui,
) -> StepOutcome {
    let outcome = cloud_repo(&SystemApplier, state, opts, ui).await;
    if let Some(root) = state.repo_root.as_deref().filter(|_| !opts.no_service) {
        // Never a failure: the first session in the repo registers it too.
        if let Err(why) = crate::repo_cmd::register(config, root).await {
            ui.say(&why);
        }
    }
    outcome
}

/// The consent text for step 5's knowledge prompt.
///
/// Named, and asserted on by a test, because it is the whole justification
/// for defaulting this to `full`: the user has to be told exactly what
/// leaves the machine. There is no other consent UX for this channel — no
/// prompt, no tier in `dira status` or `dira doctor` — so if this sentence
/// is wrong or missing, nothing else catches it.
pub(crate) const KNOWLEDGE_DISCLOSURE: &str = "\
Knowledge sync is a separate channel from time tracking, with its own consent.
  metadata  decision + spec ids, titles, status, guard globs, record hashes,
            and for spec frameworks (OpenSpec, Spec Kit, BMAD, superpowers)
            their unit ids, states and counts
  full      all of the above, plus the record bodies, commit trailer values,
            and guard check commands — the text of your decisions and specs —
            and, from spec frameworks, spec framework documents (proposals,
            designs, task lists), requirement and task text, summaries and
            tracker references";

/// Step 7 — the knowledge consent tier.
///
/// Last of the mutating steps, deliberately: it writes config the daemon
/// reads at startup, and step 3 (the daemon step) may have just restarted
/// it. Running after zavet's two steps (5 and 6 — see `mod::run`) means the
/// value lands on disk before the *next* daemon start rather than racing it.
///
/// Kept apart from the plugin install and the scaffold so that declining one
/// does not decline the others: a user may well want the knowledge layer
/// locally and no content sync at all.
///
/// `write_tier` is injected rather than calling `config_cmd::set_quiet`
/// directly: that function resolves its target via `project_dirs()` and
/// ignores whatever `Config` it is handed, so an in-process unit test that
/// called it wrote the developer's real `config.toml` — `onboard_e2e.rs`'s
/// `isolate_user_dirs` only contains the real binary's *subprocess*, not
/// `cargo test --bin dira` running this function in-process. `mod::run`
/// passes a closure over the real `set_quiet`; tests pass a recording stub.
pub(crate) fn knowledge(
    state: &State,
    opts: &Options,
    ui: &mut dyn Ui,
    write_tier: &dyn Fn(&str) -> anyhow::Result<PathBuf>,
) -> StepOutcome {
    // Content is only ever sent by name (DIRASH-0099), and the plan has shown
    // `KNOWLEDGE_DISCLOSURE` for it.
    let Some(want) = opts.knowledge else {
        return StepOutcome::AlreadyDone(format!(
            "knowledge sync stays `{}` (`--knowledge` changes it)",
            state.knowledge.as_str()
        ));
    };
    ui.say(KNOWLEDGE_DISCLOSURE);

    if state.knowledge == want {
        return StepOutcome::AlreadyDone(format!("knowledge sync already `{}`", want.as_str()));
    }

    // Writes through `dira config set`'s own validation rather than editing
    // the TOML here, so there is exactly one place that decides what a valid
    // tier is.
    match write_tier(want.as_str()) {
        Ok(_) => {
            let mut msg = format!("knowledge sync set to `{}`", want.as_str());
            if !state.device_linked {
                // Honest rather than encouraging: the daemon's flush is gated
                // on a cloud URL and a linked device, so without the link
                // this setting is recorded and inert.
                msg.push_str(" (pending — nothing syncs until this device is linked)");
            } else if want == KnowledgeSyncMode::Full {
                msg.push_str(
                    " (your workspace must also be set to `full` for bodies to be stored)",
                );
            }
            StepOutcome::Done(msg)
        }
        Err(e) => StepOutcome::Failed(format!("could not set sync.knowledge: {e}")),
    }
}

/// Step 5 — install the zavet plugin.
pub(crate) fn zavet_plugin(state: &State, opts: &Options, ui: &mut dyn Ui) -> StepOutcome {
    if opts.no_zavet {
        return StepOutcome::Skipped("--no-zavet".into());
    }
    if !state.claude_present {
        return StepOutcome::Skipped(
            "`claude` not on PATH — install zavet from inside Claude Code with \
             `/plugin marketplace add dodi-smart/dirahq-zavet`"
                .into(),
        );
    }
    if state.zavet_installed {
        return StepOutcome::AlreadyDone(
            "zavet plugin already installed (`dira zavet install --update` to refresh)".into(),
        );
    }
    if !ui.confirm(
        "Install zavet, the knowledge layer that records why decisions were made?",
        true,
    ) {
        return StepOutcome::Skipped("declined".into());
    }
    match crate::zavet_install::install(crate::zavet_install::InstallArgs {
        scope: "user".into(),
        update: false,
        dry_run: false,
        no_adapters: false,
    }) {
        Ok(()) => StepOutcome::Done("zavet plugin installed (restart Claude Code to apply)".into()),
        Err(e) => StepOutcome::Failed(format!("zavet install failed: {e}")),
    }
}

/// Step 6 — scaffold `.zavet/` in this repo and turn the module on for it.
///
/// Shells out to the plugin's own `bin/zavet` rather than reimplementing
/// `init`. That script is ~2900 lines of POSIX sh and is also the *runtime*
/// (`gate`, `index`, `emit`), so it has to be vendored into the repo
/// regardless — a Rust reimplementation would be a second copy of logic that
/// must agree with the first, forever.
///
/// Two hard boundaries, both from DIRASH-0024:
///
/// - `zavet hooks install` is never run and `core.hooksPath` is never
///   written. That setting is exclusive and shared with Husky/lefthook; zavet
///   itself refuses to seize it, and dira silently doing so would be worse
///   than the tool that owns the feature.
/// - Nothing runs unless cwd resolves to a git toplevel, and every command is
///   pinned to that toplevel rather than inheriting the process cwd.
pub(crate) fn zavet_repo(
    runner: &dyn crate::zavet_install::Runner,
    state: &State,
    opts: &Options,
    ui: &mut dyn Ui,
) -> StepOutcome {
    if opts.no_zavet {
        return StepOutcome::Skipped("--no-zavet".into());
    }
    let Some(root) = &state.repo_root else {
        return StepOutcome::Skipped(
            "not inside a git repository — run `dira onboard` from a repo to set up its \
             knowledge layer"
                .into(),
        );
    };
    if state.has_zavet_dir {
        return StepOutcome::AlreadyDone(format!("{} already has .zavet/", root.display()));
    }
    // The scaffolder is POSIX sh. On Windows there is no interpreter for it,
    // and shipping a half-scaffolded repo would be worse than saying so.
    if cfg!(windows) {
        return StepOutcome::Skipped(
            "scaffolding needs a POSIX shell — run `/zavet:init` inside Claude Code instead".into(),
        );
    }
    // Offline first: the plugin install that just ran in `zavet_plugin`
    // wrote `installed_plugins.json`, so the cheap read answers on the common
    // path. Falling back to the spawning probe only when it cannot — each
    // `claude` invocation is a Node startup, ~0.5-2s in the middle of an
    // interactive wizard, and the previous step already paid for one.
    let Some(plugin_root) =
        crate::zavet_install::plugin_root_offline().or_else(crate::zavet_install::plugin_root)
    else {
        return StepOutcome::Skipped(
            "zavet plugin not detected yet — restart Claude Code, then run `/zavet:init`".into(),
        );
    };
    let bin = dira_core::zavet_specs::plugin_bin(Path::new(&plugin_root));
    if !bin.is_file() {
        return StepOutcome::Skipped(format!("no zavet binary at {}", bin.display()));
    }
    if !ui.confirm(
        &format!("Scaffold a .zavet/ knowledge layer in {}?", root.display()),
        true,
    ) {
        return StepOutcome::Skipped("declined".into());
    }

    let bin_str = bin.display().to_string();
    // `init` derives a sane decision-id prefix on its own when none is
    // passed; picking one is a conversation the plugin's `/zavet:init` holds,
    // not something to guess at here.
    let Some(out) = runner.run_in(root, &bin_str, &["init"]) else {
        return StepOutcome::Failed(format!("could not run {bin_str}"));
    };
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return StepOutcome::Failed(format!("zavet init failed: {}", err.trim()));
    }
    // Adapters second: AGENTS.md's marker block, the .grok rules, and the
    // git-hook scripts under .zavet/githooks/. Writing the hook *files* is
    // fine — it is pointing `core.hooksPath` at them that is off-limits.
    let adapters_ok = runner
        .run_in(root, &bin_str, &["adapters"])
        .map(|o| o.status.success())
        .unwrap_or(false);

    let mut msg = format!("scaffolded .zavet/ in {}", root.display());
    if !adapters_ok {
        msg.push_str("; adapters not refreshed (run `zavet adapters` yourself)");
    }
    StepOutcome::Done(msg)
}

// ---------------------------------------------------------------------------
// Step — zavet:specs. Link detected spec-driven frameworks to zavet.
// ---------------------------------------------------------------------------

/// What `zavet:specs` would do, from facts alone — shared by the step and the
/// plan printout so the two cannot disagree (the `cloud_plan` pattern).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SpecPlan {
    /// Nothing to do because the work is already done (or there is none),
    /// with the wording for `AlreadyDone`.
    Done(String),
    /// Cannot proceed, with the wording for `Skipped`.
    Skip(String),
    /// Frameworks present in the repo but not yet declared in `.zavet/config`.
    Link(Vec<String>),
}

/// Decide the `zavet:specs` step from the detection state. `root` is read
/// fresh by the caller where the state may be stale (the scaffold step may
/// have created `.zavet/` since detection ran).
pub(crate) fn spec_plan(opts: &Options, root: Option<&Path>, has_zavet_dir: bool) -> SpecPlan {
    if opts.no_zavet {
        return SpecPlan::Skip("--no-zavet".into());
    }
    let Some(root) = root else {
        return SpecPlan::Skip("not inside a git repository".into());
    };
    if !has_zavet_dir {
        return SpecPlan::Skip("no .zavet/ in this repo yet".into());
    }
    let (detected, declared) = super::detect::spec_frameworks(root);
    if detected.is_empty() {
        return SpecPlan::Done("no spec-driven framework detected".into());
    }
    let missing: Vec<String> = detected
        .into_iter()
        .filter(|k| !declared.contains(k))
        .collect();
    if missing.is_empty() {
        return SpecPlan::Done("spec frameworks already linked to zavet".into());
    }
    SpecPlan::Link(missing)
}

/// "OpenSpec, Spec Kit" for a list of kinds.
pub(crate) fn kind_names(kinds: &[String]) -> String {
    kinds
        .iter()
        .map(|k| dira_core::zavet_specs::kind_label(k).to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// What linking `kinds` brings into agent context, joined — "the Spec Kit
/// constitution and OpenSpec's config.yaml context and rules" — or `None` when
/// none of them carries standing rules. Pure (the `--print` plan uses it).
pub(crate) fn rule_names(kinds: &[String]) -> Option<String> {
    let names: Vec<&str> = kinds
        .iter()
        .filter_map(|k| dira_core::zavet_specs::rule_files_of(k))
        .collect();
    match names.as_slice() {
        [] => None,
        [one] => Some((*one).to_string()),
        [init @ .., last] => Some(format!("{} and {last}", init.join(", "))),
    }
}

/// The confirm question of step 6b: what is linked, what it writes, and which
/// framework rule files then show in agent context (read-only — zavet never
/// imports or edits them).
pub(crate) fn spec_link_question(missing: &[String]) -> String {
    let rules = rule_names(missing)
        .map(|r| format!("; {r} then show in agent context, read-only"))
        .unwrap_or_default();
    format!(
        "Link {} to zavet spec sources (adds spec-source lines to .zavet/config{rules})?",
        kind_names(missing)
    )
}

/// The onboarding [`Runner`](crate::zavet_install::Runner) seen as the
/// plugin runner [`dira_core::zavet_specs`] resolves through, so onboarding
/// takes the same capability gate and parse as the daemon rather than a copy.
/// The step's runner has no deadline of its own; `timeout` is not applied.
struct PluginRunner<'a>(&'a dyn crate::zavet_install::Runner);

impl dira_core::zavet_specs::SpecRunner for PluginRunner<'_> {
    fn run(
        &self,
        bin: &Path,
        cwd: &Path,
        args: &[&str],
        _timeout: std::time::Duration,
    ) -> Result<String, dira_core::zavet_specs::RunError> {
        use dira_core::zavet_specs::RunError;
        let bin = bin.display().to_string();
        let out = self
            .0
            .run_in(cwd, &bin, args)
            .ok_or_else(|| RunError::Spawn(format!("could not run {bin}")))?;
        if !out.status.success() {
            return Err(RunError::Failed(out.status.code().unwrap_or(-1)));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// The framework rule files the plugin now reports as in context, as
/// `path (label)` items — read through [`dira_core::zavet_specs::resolve_rule_sources`]
/// (gated on the plugin advertising `spec_sources_json`). Best-effort: any
/// failure is "nothing to report", never a failed step (the link itself
/// already succeeded).
fn linked_rule_files(
    runner: &dyn crate::zavet_install::Runner,
    root: &Path,
    plugin_root: &Path,
) -> Vec<String> {
    use dira_core::zavet_specs::{resolve_rule_sources, RuleSourceState};
    resolve_rule_sources(&PluginRunner(runner), plugin_root, root)
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.state != RuleSourceState::Off)
        .map(|r| {
            let mut item = format!("{} ({}", r.path, r.kind.label());
            if r.state != RuleSourceState::Ok {
                item.push_str(&format!(", {}", r.state.as_str()));
            }
            item.push(')');
            item
        })
        .collect()
}

/// Step 6b — declare detected spec frameworks (OpenSpec, Spec Kit, BMAD,
/// superpowers) as zavet spec sources, so their units become living specs.
///
/// Delegates to the installed plugin's own `zavet spec-sources --detect
/// --write` — the adapters and the config dialect live once, in zavet. Like
/// every step it returns a [`StepOutcome`] and never aborts the run
/// (DIRASH-0029); and like `zavet_repo` it runs the plugin's binary, never the
/// repo's vendored `.zavet/bin/zavet` (DIRASH-0024).
///
/// `has_zavet_dir` is re-read by the caller: the scaffold step directly above
/// may have created `.zavet/` after detection ran, and a freshly scaffolded
/// repo already had its frameworks linked by `zavet init`, which the config
/// re-read here then reports as done.
pub(crate) fn zavet_spec_sources(
    runner: &dyn crate::zavet_install::Runner,
    plugin_root: &dyn Fn() -> Option<String>,
    state: &State,
    opts: &Options,
    has_zavet_dir: bool,
    ui: &mut dyn Ui,
) -> StepOutcome {
    let missing = match spec_plan(opts, state.repo_root.as_deref(), has_zavet_dir) {
        SpecPlan::Done(why) => return StepOutcome::AlreadyDone(why),
        SpecPlan::Skip(why) => return StepOutcome::Skipped(why),
        SpecPlan::Link(missing) => missing,
    };
    let Some(root) = state.repo_root.as_deref() else {
        return StepOutcome::Skipped("not inside a git repository".into());
    };
    if cfg!(windows) {
        return StepOutcome::Skipped(
            "linking needs a POSIX shell — run `/zavet:spec-adopt` inside Claude Code instead"
                .into(),
        );
    }
    let Some(plugin_root) = plugin_root() else {
        return StepOutcome::Skipped(format!(
            "{} found, but the zavet plugin is not detected — install it, then run \
             `/zavet:spec-adopt`",
            kind_names(&missing)
        ));
    };
    let bin = dira_core::zavet_specs::plugin_bin(Path::new(&plugin_root));
    if !bin.is_file() {
        return StepOutcome::Skipped(format!("no zavet binary at {}", bin.display()));
    }
    if !ui.confirm(&spec_link_question(&missing), true) {
        return StepOutcome::Skipped("declined".into());
    }
    let bin_str = bin.display().to_string();
    let Some(out) = runner.run_in(root, &bin_str, &["spec-sources", "--detect", "--write"]) else {
        return StepOutcome::Failed(format!("could not run {bin_str}"));
    };
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return StepOutcome::Failed(format!(
            "zavet spec-sources failed ({}) — an older zavet plugin may not know it; \
             update with `dira zavet install --update`, or run `/zavet:spec-adopt`",
            err.trim()
        ));
    }
    // Report what actually landed, from the config, not from the command's
    // exit code alone.
    let declared = super::detect::declared_spec_kinds(root);
    let linked: Vec<String> = missing
        .iter()
        .filter(|k| declared.contains(k))
        .cloned()
        .collect();
    if linked.is_empty() {
        return StepOutcome::Failed(
            "zavet spec-sources ran but declared nothing — check `zavet spec-sources --detect`"
                .into(),
        );
    }
    // Linking also switched on the frameworks' rule files (they follow the
    // declarations, no extra line). Say which, as the plugin reports them.
    let rules = linked_rule_files(runner, root, Path::new(&plugin_root));
    let mut msg = format!("Linked {} \u{2192} zavet spec sources", kind_names(&linked));
    if !rules.is_empty() {
        msg.push_str(&format!("; rules in agent context: {}", rules.join(", ")));
    }
    StepOutcome::Done(msg)
}

// ---------------------------------------------------------------------------
// Step — cloud:repo. Commit the portable cloud-agent wiring for this repo.
// ---------------------------------------------------------------------------

/// The `cloud:repo` decision, computed without touching disk or the network.
///
/// Shared by [`cloud_repo`] (which acts on it) and `mod::print_plan` (which
/// only describes it), so the two can never disagree about what a run would
/// do — the failure mode a hand-duplicated `if` chain in both places would
/// otherwise invite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CloudPlan {
    /// Nothing to do, with the reason as it should be reported.
    Skip(String),
    /// Already wired at the version now running.
    Current { root: PathBuf, ver: String },
    /// Wired, but pinned to a version newer than this binary — never ours to
    /// lower.
    NewerPin { root: PathBuf, pin: String },
    /// Nothing has ever been written here.
    Wire {
        root: PathBuf,
        harnesses: Vec<&'static str>,
    },
    /// Something has been written before, but has drifted from what this
    /// binary would produce.
    Refresh {
        root: PathBuf,
        harnesses: Vec<&'static str>,
        delta: Vec<String>,
    },
}

impl CloudPlan {
    pub fn action(&self) -> super::Action {
        match self {
            CloudPlan::Skip(_) => super::Action::Skip,
            CloudPlan::Current { .. } | CloudPlan::NewerPin { .. } => super::Action::Keep,
            CloudPlan::Wire { .. } | CloudPlan::Refresh { .. } => super::Action::Change,
        }
    }

    /// The plan's line.
    pub fn describe(&self) -> String {
        match self {
            CloudPlan::Skip(reason) => format!("this repo's cloud wiring ({reason})"),
            CloudPlan::Current { root, ver } => {
                format!(
                    "{}'s cloud wiring is current, pinned v{ver}",
                    root.display()
                )
            }
            CloudPlan::NewerPin { root, pin } => format!(
                "{}'s cloud wiring pins v{pin}, newer than this dira",
                root.display()
            ),
            CloudPlan::Wire { root, harnesses } => format!(
                "wire {} for cloud agents (.dira/ + {})",
                root.display(),
                harnesses.join(", ")
            ),
            CloudPlan::Refresh { root, delta, .. } => format!(
                "refresh cloud wiring in {} ({})",
                root.display(),
                delta.join("; ")
            ),
        }
    }
}

/// Resolve `--harness` against [`crate::cloud_init::CLOUD_WIRABLE`], in
/// `CLOUD_WIRABLE`'s own order (not the order the flags were typed in) so the
/// report and the wire entries always read claude-then-cursor. Empty
/// `--harness` means every cloud-wirable harness.
fn select_cloud_harnesses(opts: &Options) -> Vec<&'static str> {
    if opts.harness.is_empty() {
        return crate::cloud_init::CLOUD_WIRABLE.to_vec();
    }
    let requested: std::collections::HashSet<&'static str> = opts
        .harness
        .iter()
        .filter_map(|h| dira_sources::canonical_harness_id(h))
        .collect();
    crate::cloud_init::CLOUD_WIRABLE
        .iter()
        .copied()
        .filter(|id| requested.contains(id))
        .collect()
}

/// `state.cloud` was read for every `CLOUD_WIRABLE` harness (see
/// `detect::run`); reuse it when the requested set is the same, so an
/// unrestricted run costs one read instead of two. A narrower `--harness`
/// selection re-reads for exactly the harnesses asked about.
fn cloud_status_for(
    state: &State,
    root: &Path,
    selected: &[&'static str],
) -> crate::cloud_init::RepoCloudStatus {
    if selected == crate::cloud_init::CLOUD_WIRABLE {
        if let Some(s) = &state.cloud {
            return s.clone();
        }
    }
    crate::cloud_init::status(root, selected)
}

/// The pure decision behind `cloud:repo`, in the same order the step reads
/// it in.
pub(crate) fn cloud_plan(state: &State, opts: &Options) -> CloudPlan {
    if opts.no_cloud {
        return CloudPlan::Skip("--no-cloud".into());
    }
    let Some(root) = state.repo_root.clone() else {
        return CloudPlan::Skip(
            "not inside a git repository — run `dira onboard` from a repo to wire it for \
             cloud agents"
                .into(),
        );
    };
    let selected = select_cloud_harnesses(opts);
    if selected.is_empty() {
        return CloudPlan::Skip("--harness names no cloud-capable harness (claude, cursor)".into());
    }

    let running = env!("CARGO_PKG_VERSION");
    let status = cloud_status_for(state, &root, &selected);

    if status.is_current(running) {
        return if status.pin_relation(running) == crate::cloud_init::PinRelation::Newer {
            let pin = match &status.bootstrap {
                crate::cloud_init::BootstrapState::Pinned(v) => v.clone(),
                _ => running.to_string(),
            };
            CloudPlan::NewerPin { root, pin }
        } else {
            CloudPlan::Current {
                root,
                ver: running.to_string(),
            }
        };
    }

    if status.is_fresh() {
        CloudPlan::Wire {
            root,
            harnesses: selected,
        }
    } else {
        let delta = status.describe_delta(running);
        CloudPlan::Refresh {
            root,
            harnesses: selected,
            delta,
        }
    }
}

/// The project-scope config path a cloud harness is wired through, for
/// prompt wording only — `cloud_init`'s own `harness_configs` is private to
/// that module.
fn cloud_config_path(id: &str) -> &'static str {
    match id {
        "claude" => ".claude/settings.json",
        "cursor" => ".cursor/hooks.json",
        _ => "",
    }
}

/// Seam over [`crate::cloud_init::apply`] so unit tests never write a real
/// `.dira/` or `.claude/settings.json` / `.cursor/hooks.json`. Boxed-future
/// rather than `async_trait` — the crate does not depend on it, and this is
/// the only trait in the module that needs the shape.
pub(crate) trait CloudApplier {
    fn apply<'a>(
        &'a self,
        root: &'a Path,
        req: &'a crate::cloud_init::ApplyRequest<'a>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<crate::cloud_init::Applied>> + 'a>,
    >;
}

/// The real applier: `dira onboard`'s own writes, shared with `dira cloud
/// init` and `dira cloud refresh`.
pub(crate) struct SystemApplier;

impl CloudApplier for SystemApplier {
    fn apply<'a>(
        &'a self,
        root: &'a Path,
        req: &'a crate::cloud_init::ApplyRequest<'a>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<crate::cloud_init::Applied>> + 'a>,
    > {
        Box::pin(crate::cloud_init::apply(root, req))
    }
}

/// Run `apply`, report its warnings, and turn the result into a
/// [`StepOutcome`]. `fresh`/`delta` decide the wording: a first wire names
/// what got written, a refresh names the delta it was asked about before
/// applying (not a second `describe_delta` call, which after a write would
/// read empty and say nothing).
async fn apply_cloud(
    applier: &dyn CloudApplier,
    root: &Path,
    harnesses: &[&'static str],
    ui: &mut dyn Ui,
    fresh: bool,
    delta: &[String],
) -> StepOutcome {
    let req = crate::cloud_init::ApplyRequest {
        harnesses,
        no_pin: false,
        on_unparseable: OnUnparseable::Refuse,
    };
    let applied = match applier.apply(root, &req).await {
        Ok(a) => a,
        Err(e) => return StepOutcome::Failed(format!("cloud wiring: {e:#}")),
    };
    for w in &applied.warnings {
        ui.say(&format!("warning: {w}"));
    }
    if !applied.changed() {
        // Defensive: the plan said there was work, but the apply landed on a
        // fixpoint anyway (a concurrent run finished it first, say).
        return StepOutcome::AlreadyDone(format!(
            "{} already wired for cloud agents (pinned v{})",
            root.display(),
            applied.pinned_version
        ));
    }

    if fresh {
        let mut parts = vec![format!(
            ".dira/ (pinned v{}{})",
            applied.pinned_version,
            if applied.digests_pinned {
                ""
            } else {
                ", unpinned digests"
            }
        )];
        for (id, w) in harnesses.iter().zip(applied.wired.iter()) {
            if w.events_added > 0 {
                parts.push(format!("{id} {} event(s)", w.events_added));
            }
        }
        StepOutcome::Done(format!(
            "wired {} for cloud agents: {}",
            root.display(),
            parts.join(", ")
        ))
    } else {
        StepOutcome::Done(format!(
            "refreshed cloud wiring in {}: {}",
            root.display(),
            delta.join(", ")
        ))
    }
}

/// Step — commit this repo's portable cloud-agent wiring: `.dira/hook.sh` +
/// `.dira/bootstrap.sh` (pinned to this binary's version) and hook entries in
/// `.claude/settings.json` / `.cursor/hooks.json`, so Claude Code on the web
/// and Cursor cloud agents capture the repo too, not just this machine.
///
/// On by default and delta-only: a re-run reports `AlreadyDone` once the
/// pinned version and every requested harness's config match what this
/// binary would write, and a stale repo is offered exactly the lines that
/// changed, never a blind rewrite. See `cli/dira/src/cloud_init.rs`.
pub(crate) async fn cloud_repo(
    applier: &dyn CloudApplier,
    state: &State,
    opts: &Options,
    ui: &mut dyn Ui,
) -> StepOutcome {
    match cloud_plan(state, opts) {
        CloudPlan::Skip(reason) => StepOutcome::Skipped(reason),
        CloudPlan::NewerPin { root, pin } => StepOutcome::AlreadyDone(format!(
            "{} pins v{pin}, newer than this dira v{} — left alone",
            root.display(),
            env!("CARGO_PKG_VERSION")
        )),
        CloudPlan::Current { root, ver } => StepOutcome::AlreadyDone(format!(
            "{} already wired for cloud agents (pinned v{ver})",
            root.display()
        )),
        CloudPlan::Wire { root, harnesses } => {
            let paths: Vec<&str> = harnesses.iter().map(|id| cloud_config_path(id)).collect();
            let question = format!(
                "Wire {} for cloud agents? Writes .dira/ and portable hook entries in {} \
                 (commit them afterwards)",
                root.display(),
                paths.join(" + ")
            );
            if !ui.confirm(&question, true) {
                return StepOutcome::Skipped("declined".into());
            }
            apply_cloud(applier, &root, &harnesses, ui, true, &[]).await
        }
        CloudPlan::Refresh {
            root,
            harnesses,
            delta,
        } => {
            let question = format!(
                "Refresh cloud wiring in {}? ({})",
                root.display(),
                delta.join("; ")
            );
            if !ui.confirm(&question, true) {
                return StepOutcome::Skipped("declined".into());
            }
            apply_cloud(applier, &root, &harnesses, ui, false, &delta).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onboard::detect::{Harness, HarnessProbe, HARNESSES};
    use crate::onboard::prompt::test_ui::ScriptedUi;

    fn cfg() -> Config {
        Config::default()
    }

    fn state() -> State {
        State::empty()
    }

    fn present(probe: HarnessProbe) -> Harness {
        Harness {
            probe,
            on_path: true,
            has_config_dir: false,
            wired: false,
        }
    }

    /// A `set_quiet` stand-in that records the tier it was asked to write
    /// instead of touching disk.
    ///
    /// Every `knowledge()` test uses this, never `config_cmd::set_quiet`
    /// directly: that function resolves `project_dirs()` regardless of the
    /// `Config` passed to it, so calling it in-process (as `cargo test --bin
    /// dira` does, unlike the e2e suite's isolated subprocess) wrote the
    /// developer's real `config.toml`. See DIRASH-0030's B1 fix.
    struct RecordingWriter(std::cell::RefCell<Vec<String>>);

    impl RecordingWriter {
        fn new() -> Self {
            Self(std::cell::RefCell::new(Vec::new()))
        }

        /// Every tier this was asked to write, in call order.
        fn calls(&self) -> Vec<String> {
            self.0.borrow().clone()
        }

        /// Borrows `self`, so the returned closure — and the `&dyn Fn` made
        /// from it — cannot outlive this recorder.
        fn as_fn(&self) -> impl Fn(&str) -> anyhow::Result<PathBuf> + '_ {
            move |raw: &str| {
                self.0.borrow_mut().push(raw.to_string());
                Ok(PathBuf::from("/dev/null/recording-writer-stub"))
            }
        }
    }

    /// Whoever names a tier is told what it sends.
    #[test]
    fn the_knowledge_prompt_names_what_it_sends() {
        let mut ui = ScriptedUi::new();
        let opts = Options {
            knowledge: Some(KnowledgeSyncMode::Full),
            ..Options::default()
        };
        let writer = RecordingWriter::new();
        let _ = knowledge(&state(), &opts, &mut ui, &writer.as_fn());
        let t = ui.transcript();
        for phrase in [
            "record bodies",
            "trailer values",
            "check commands",
            "spec framework documents (proposals,",
            "designs, task lists), requirement and task text, summaries and",
            "tracker references",
        ] {
            assert!(
                t.contains(phrase),
                "consent text must mention {phrase:?}; got:\n{t}"
            );
        }
    }

    /// Nobody named a tier, so nothing about content changes, with `--yes` too.
    #[test]
    fn without_a_named_tier_knowledge_sync_is_left_alone() {
        for yes in [true, false] {
            let mut ui = ScriptedUi::new();
            let opts = Options {
                yes,
                ..Options::default()
            };
            let writer = RecordingWriter::new();
            let outcome = knowledge(&state(), &opts, &mut ui, &writer.as_fn());
            assert!(
                matches!(&outcome, StepOutcome::AlreadyDone(m) if m.contains("`off`")),
                "{outcome:?}"
            );
            assert!(writer.calls().is_empty());
            assert!(ui.transcript().is_empty(), "nothing is asked");
        }
    }

    /// Setting a tier without a linked device is recorded but inert — the
    /// daemon's flush is gated on the link. Saying "done" without that caveat
    /// would be a lie.
    ///
    /// Uses an explicit tier + stub writer so the write actually happens
    /// (`state.knowledge` starts `Off`, distinct from the requested `Full`):
    /// the previous version of this test fixed `state.knowledge` to the
    /// requested tier, which forced the `AlreadyDone` early return and so
    /// never reached the "pending" wording at all.
    #[test]
    fn an_unlinked_device_reports_the_tier_as_pending() {
        let mut ui = ScriptedUi::new();
        let st = State {
            knowledge: KnowledgeSyncMode::Off,
            device_linked: false,
            ..state()
        };
        let writer = RecordingWriter::new();
        let outcome = knowledge(
            &st,
            &Options {
                knowledge: Some(KnowledgeSyncMode::Full),
                ..Options::default()
            },
            &mut ui,
            &writer.as_fn(),
        );
        assert_eq!(writer.calls(), vec!["full".to_string()]);
        match &outcome {
            StepOutcome::Done(m) => assert!(
                m.contains("pending"),
                "an unlinked device must caveat the tier as pending: {m}"
            ),
            other => panic!("expected Done, got {other:?}"),
        }
    }

    /// The linked twin of the test above: once the device is linked, the
    /// caveat shifts from "pending" (the daemon can't flush at all) to the
    /// workspace side of the double-ended gate (the daemon can flush, but
    /// bodies still need the workspace to also say `full`).
    #[test]
    fn a_linked_device_reports_the_workspace_caveat_instead() {
        let mut ui = ScriptedUi::new();
        let st = State {
            knowledge: KnowledgeSyncMode::Off,
            device_linked: true,
            ..state()
        };
        let writer = RecordingWriter::new();
        let outcome = knowledge(
            &st,
            &Options {
                knowledge: Some(KnowledgeSyncMode::Full),
                ..Options::default()
            },
            &mut ui,
            &writer.as_fn(),
        );
        assert_eq!(writer.calls(), vec!["full".to_string()]);
        match &outcome {
            StepOutcome::Done(m) => {
                assert!(
                    !m.contains("pending"),
                    "a linked device must not say pending: {m}"
                );
                assert!(
                    m.contains("workspace must also be set to `full`"),
                    "a linked device must state the workspace caveat: {m}"
                );
            }
            other => panic!("expected Done, got {other:?}"),
        }
    }

    /// Who can link this device decides how, or why not.
    #[test]
    fn the_login_step_needs_a_person_or_a_runner_token() {
        let person = Options {
            person: true,
            ..Options::default()
        };
        assert_eq!(login_plan(&state(), &person), LoginPlan::Browser);
        let linked = State {
            device_linked: true,
            ..state()
        };
        assert_eq!(login_plan(&linked, &person), LoginPlan::Linked);
        let skipped = |opts: Options| match login_plan(&state(), &opts) {
            LoginPlan::Skip(why) => why,
            other => panic!("{other:?}"),
        };
        assert!(skipped(Options::default()).contains("dira login"));
        assert!(skipped(Options {
            no_login: true,
            ..person
        })
        .contains("--no-login"));
        // A runner never gets a browser, and a token alone is not `--ci`.
        let ci = Options {
            ci: true,
            ..Options::default()
        };
        assert!(skipped(ci.clone()).contains("DIRA_RUNNER_TOKEN"));
        let token = Some("rt".to_string());
        assert!(skipped(Options {
            runner_token: token.clone(),
            ..Options::default()
        })
        .contains("dira login"));
        let ci = Options {
            runner_token: token,
            ..ci
        };
        assert_eq!(login_plan(&state(), &ci), LoginPlan::Token);
    }

    /// An already-linked device is never re-prompted — the idempotency
    /// property, on the step where re-running would be most annoying.
    #[tokio::test]
    async fn an_already_linked_device_is_not_prompted() {
        let mut st = State {
            device_linked: true,
            ..state()
        };
        let mut ui = ScriptedUi::new();
        assert!(matches!(
            device(&cfg(), &mut st, &Options::default(), &mut ui).await,
            StepOutcome::AlreadyDone(_)
        ));
        assert!(ui.transcript().is_empty(), "must ask nothing");
    }

    #[test]
    fn zavet_repo_outside_a_git_repo_does_nothing() {
        struct Boom;
        impl crate::zavet_install::Runner for Boom {
            fn run(&self, _p: &str, _a: &[&str]) -> Option<std::process::Output> {
                panic!("no command may run outside a repo (DIRASH-0024)")
            }
        }
        let mut ui = ScriptedUi::new();
        let outcome = zavet_repo(&Boom, &state(), &Options::default(), &mut ui);
        assert!(
            matches!(&outcome, StepOutcome::Skipped(m) if m.contains("not inside a git repository")),
            "got {outcome:?}"
        );
    }

    #[test]
    fn zavet_repo_is_a_noop_when_the_dir_already_exists() {
        struct Boom;
        impl crate::zavet_install::Runner for Boom {
            fn run(&self, _p: &str, _a: &[&str]) -> Option<std::process::Output> {
                panic!("must not re-scaffold an existing .zavet/")
            }
        }
        let st = State {
            repo_root: Some(std::path::PathBuf::from("/tmp/repo")),
            has_zavet_dir: true,
            ..state()
        };
        let mut ui = ScriptedUi::new();
        assert!(matches!(
            zavet_repo(&Boom, &st, &Options::default(), &mut ui),
            StepOutcome::AlreadyDone(_)
        ));
    }

    #[test]
    fn no_zavet_skips_both_zavet_steps() {
        let opts = Options {
            no_zavet: true,
            ..Options::default()
        };
        let mut ui = ScriptedUi::new();
        assert!(matches!(
            zavet_plugin(&state(), &opts, &mut ui),
            StepOutcome::Skipped(_)
        ));
        struct Boom;
        impl crate::zavet_install::Runner for Boom {
            fn run(&self, _p: &str, _a: &[&str]) -> Option<std::process::Output> {
                panic!("--no-zavet must not spawn anything")
            }
        }
        assert!(matches!(
            zavet_repo(&Boom, &state(), &opts, &mut ui),
            StepOutcome::Skipped(_)
        ));
    }

    /// Without `claude` there is nothing to shell out to, and the step has to
    /// hand back the manual recipe rather than fail the run.
    #[test]
    fn zavet_plugin_without_claude_hands_back_the_manual_recipe() {
        let mut ui = ScriptedUi::new();
        let outcome = zavet_plugin(&state(), &Options::default(), &mut ui);
        match outcome {
            StepOutcome::Skipped(m) => {
                assert!(m.contains("dodi-smart/dirahq-zavet"), "got {m}");
            }
            other => panic!("expected a skip, got {other:?}"),
        }
    }

    /// The `--harness` list is an override: detection is not consulted and no
    /// confirmation is asked — even when the detected candidates disagree
    /// with what was named explicitly.
    ///
    /// Drives `wiring_targets` (the pure selection logic `harnesses()`
    /// dispatches to), not `harnesses()` itself: the latter ends by calling
    /// `init::wire`, which writes real per-harness config files, and no unit
    /// test may pay that cost or fake it away in-process (the same hazard
    /// class B1 closed for `config_cmd::set_quiet`).
    #[test]
    fn an_explicit_harness_list_bypasses_detection() {
        let st = State {
            harnesses: vec![present(HARNESSES[0])],
            ..state()
        };
        assert_eq!(st.wirable().len(), 1, "claude is present and unwired");

        let opts = Options {
            harness: vec!["gemini".into()],
            ..Options::default()
        };
        let mut ui = ScriptedUi::new();
        let targets = wiring_targets(&st, &opts, &mut ui);
        assert_eq!(
            targets,
            vec!["gemini".to_string()],
            "the explicit list wins even though claude, not gemini, is what was detected"
        );
        assert!(
            ui.transcript().is_empty(),
            "an explicit list must not prompt"
        );
    }

    /// The complement: with no explicit `--harness`, detection drives
    /// selection and each wirable harness gets its own confirmation.
    #[test]
    fn detection_prompts_once_per_wirable_harness() {
        let st = State {
            harnesses: vec![present(HARNESSES[0]), present(HARNESSES[2])],
            ..state()
        };
        assert_eq!(st.wirable().len(), 2, "both claude and gemini are present");

        // Accept the first, decline the second.
        let mut ui = ScriptedUi::new().with_confirms(&[true, false]);
        let targets = wiring_targets(&st, &Options::default(), &mut ui);
        assert_eq!(targets, vec![HARNESSES[0].id.to_string()]);
        assert_eq!(
            ui.asked.len(),
            2,
            "must ask once per wirable harness, got: {:?}",
            ui.asked
        );
    }

    // -----------------------------------------------------------------
    // cloud:repo
    // -----------------------------------------------------------------

    use crate::cloud_init::{
        Applied, ArtifactState, BootstrapState, HarnessCloudWiring, RepoCloudStatus,
    };
    use crate::init::{Kind, Wired};
    use crate::onboard::prompt::Approved;
    use std::cell::RefCell;

    fn running() -> &'static str {
        env!("CARGO_PKG_VERSION")
    }

    fn repo_root() -> PathBuf {
        PathBuf::from("/tmp/dira-onboard-cloud-repo-test")
    }

    fn harness_wiring(id: &'static str, current: bool) -> HarnessCloudWiring {
        HarnessCloudWiring {
            id,
            path: PathBuf::from(cloud_config_path(id)),
            config_present: current,
            parseable: true,
            events_missing: if current { 0 } else { 8 },
        }
    }

    /// Everything already matches what this binary would write.
    fn current_status() -> RepoCloudStatus {
        RepoCloudStatus {
            dir_present: true,
            hook_sh: ArtifactState::Current,
            bootstrap: BootstrapState::Pinned(running().to_string()),
            gitattributes: ArtifactState::Current,
            harnesses: crate::cloud_init::CLOUD_WIRABLE
                .iter()
                .map(|id| harness_wiring(id, true))
                .collect(),
        }
    }

    /// Pinned to a version newer than this binary — never ours to lower.
    fn newer_status() -> RepoCloudStatus {
        RepoCloudStatus {
            bootstrap: BootstrapState::Pinned("99.0.0".to_string()),
            ..current_status()
        }
    }

    /// Nothing has ever been written.
    fn fresh_status() -> RepoCloudStatus {
        RepoCloudStatus {
            dir_present: false,
            hook_sh: ArtifactState::Missing,
            bootstrap: BootstrapState::Missing,
            gitattributes: ArtifactState::Missing,
            harnesses: crate::cloud_init::CLOUD_WIRABLE
                .iter()
                .map(|id| harness_wiring(id, false))
                .collect(),
        }
    }

    /// Written before, but the hook script and the pin have both drifted.
    fn stale_status() -> RepoCloudStatus {
        RepoCloudStatus {
            dir_present: true,
            hook_sh: ArtifactState::Stale,
            bootstrap: BootstrapState::Pinned("0.1.0".to_string()),
            gitattributes: ArtifactState::Current,
            harnesses: crate::cloud_init::CLOUD_WIRABLE
                .iter()
                .map(|id| harness_wiring(id, true))
                .collect(),
        }
    }

    /// An applier that panics if called — proves a skip/already-done path
    /// never reaches the writer.
    struct Boom;
    impl CloudApplier for Boom {
        fn apply<'a>(
            &'a self,
            _root: &'a Path,
            _req: &'a crate::cloud_init::ApplyRequest<'a>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<crate::cloud_init::Applied>> + 'a>,
        > {
            panic!("must not apply")
        }
    }

    /// Records the harness set it was asked to apply and returns a canned
    /// `Applied`, so a test can assert both what was requested and what the
    /// step reports without touching disk.
    struct RecordingApplier {
        applied: Applied,
        requested: RefCell<Vec<String>>,
    }

    impl RecordingApplier {
        fn new(applied: Applied) -> Self {
            Self {
                applied,
                requested: RefCell::new(Vec::new()),
            }
        }
    }

    impl CloudApplier for RecordingApplier {
        fn apply<'a>(
            &'a self,
            _root: &'a Path,
            req: &'a crate::cloud_init::ApplyRequest<'a>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<crate::cloud_init::Applied>> + 'a>,
        > {
            *self.requested.borrow_mut() = req.harnesses.iter().map(|s| s.to_string()).collect();
            let applied = self.applied.clone();
            Box::pin(async move { Ok(applied) })
        }
    }

    fn fresh_applied() -> Applied {
        Applied {
            wrote_hook_sh: true,
            wrote_bootstrap: true,
            wrote_gitattributes: true,
            pinned_version: running().to_string(),
            digests_pinned: true,
            wired: vec![
                Wired {
                    label: "Claude Code",
                    kind: Kind::Hooks,
                    path: Some(PathBuf::from(".claude/settings.json")),
                    command: "dira hook claude".into(),
                    events_added: 8,
                    note: None,
                },
                Wired {
                    label: "Cursor",
                    kind: Kind::Hooks,
                    path: Some(PathBuf::from(".cursor/hooks.json")),
                    command: "dira hook cursor".into(),
                    events_added: 7,
                    note: None,
                },
            ],
            warnings: Vec::new(),
        }
    }

    #[tokio::test]
    async fn cloud_repo_outside_a_git_repository_is_skipped() {
        let mut ui = ScriptedUi::new();
        let outcome = cloud_repo(&Boom, &state(), &Options::default(), &mut ui).await;
        assert!(
            matches!(&outcome, StepOutcome::Skipped(m) if m.contains("not inside a git repository")),
            "got {outcome:?}"
        );
    }

    #[tokio::test]
    async fn no_cloud_skips_the_step() {
        let opts = Options {
            no_cloud: true,
            ..Options::default()
        };
        let st = State {
            repo_root: Some(repo_root()),
            cloud: Some(fresh_status()),
            ..state()
        };
        let mut ui = ScriptedUi::new();
        let outcome = cloud_repo(&Boom, &st, &opts, &mut ui).await;
        assert_eq!(outcome, StepOutcome::Skipped("--no-cloud".into()));
    }

    #[tokio::test]
    async fn already_current_is_already_done_and_never_applies() {
        let st = State {
            repo_root: Some(repo_root()),
            cloud: Some(current_status()),
            ..state()
        };
        let mut ui = ScriptedUi::new();
        let outcome = cloud_repo(&Boom, &st, &Options::default(), &mut ui).await;
        assert!(
            matches!(&outcome, StepOutcome::AlreadyDone(m) if m.contains("already wired for cloud agents")),
            "got {outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_newer_pin_is_already_done_and_says_so() {
        let st = State {
            repo_root: Some(repo_root()),
            cloud: Some(newer_status()),
            ..state()
        };
        let mut ui = ScriptedUi::new();
        let outcome = cloud_repo(&Boom, &st, &Options::default(), &mut ui).await;
        assert!(
            matches!(&outcome, StepOutcome::AlreadyDone(m) if m.contains("newer")),
            "got {outcome:?}"
        );
    }

    #[tokio::test]
    async fn declining_the_prompt_skips_without_applying() {
        let st = State {
            repo_root: Some(repo_root()),
            cloud: Some(fresh_status()),
            ..state()
        };
        let mut ui = ScriptedUi::new().with_confirms(&[false]);
        let outcome = cloud_repo(&Boom, &st, &Options::default(), &mut ui).await;
        assert_eq!(outcome, StepOutcome::Skipped("declined".into()));
    }

    #[tokio::test]
    async fn a_fresh_wire_names_dira_and_the_per_harness_event_counts() {
        let st = State {
            repo_root: Some(repo_root()),
            cloud: Some(fresh_status()),
            ..state()
        };
        let applier = RecordingApplier::new(fresh_applied());
        let mut ui = ScriptedUi::new().with_confirms(&[true]);
        let outcome = cloud_repo(&applier, &st, &Options::default(), &mut ui).await;
        match &outcome {
            StepOutcome::Done(m) => {
                assert!(m.contains(".dira/"), "must name .dira/: {m}");
                assert!(m.contains("claude 8 event(s)"), "got {m}");
                assert!(m.contains("cursor 7 event(s)"), "got {m}");
            }
            other => panic!("expected Done, got {other:?}"),
        }
        let expected: Vec<String> = crate::cloud_init::CLOUD_WIRABLE
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(*applier.requested.borrow(), expected);
    }

    #[tokio::test]
    async fn a_refresh_names_the_pre_apply_delta() {
        let status = stale_status();
        let expected_delta = status.describe_delta(running()).join(", ");
        let st = State {
            repo_root: Some(repo_root()),
            cloud: Some(status),
            ..state()
        };
        let applied = Applied {
            wrote_hook_sh: true,
            wrote_bootstrap: true,
            wrote_gitattributes: false,
            pinned_version: running().to_string(),
            digests_pinned: true,
            wired: vec![
                Wired {
                    label: "Claude Code",
                    kind: Kind::Hooks,
                    path: Some(PathBuf::from(".claude/settings.json")),
                    command: "dira hook claude".into(),
                    events_added: 0,
                    note: None,
                },
                Wired {
                    label: "Cursor",
                    kind: Kind::Hooks,
                    path: Some(PathBuf::from(".cursor/hooks.json")),
                    command: "dira hook cursor".into(),
                    events_added: 0,
                    note: None,
                },
            ],
            warnings: Vec::new(),
        };
        let applier = RecordingApplier::new(applied);
        let mut ui = ScriptedUi::new().with_confirms(&[true]);
        let outcome = cloud_repo(&applier, &st, &Options::default(), &mut ui).await;
        match &outcome {
            StepOutcome::Done(m) => {
                assert!(m.contains("refreshed cloud wiring"), "got {m}");
                assert!(
                    m.contains(&expected_delta),
                    "got {m}, wanted {expected_delta}"
                );
            }
            other => panic!("expected Done, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_harness_with_no_cloud_capable_id_is_skipped() {
        let st = State {
            repo_root: Some(repo_root()),
            ..state()
        };
        let opts = Options {
            harness: vec!["codex".into()],
            ..Options::default()
        };
        let mut ui = ScriptedUi::new();
        let outcome = cloud_repo(&Boom, &st, &opts, &mut ui).await;
        assert!(
            matches!(&outcome, StepOutcome::Skipped(m) if m.contains("no cloud-capable harness")),
            "got {outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_cursor_only_harness_list_narrows_the_apply_request() {
        // No `state.cloud` fixture: the selected set differs from
        // `CLOUD_WIRABLE`, so the step re-reads via `cloud_init::status`
        // against a repo root that does not exist on disk — a read-only,
        // deterministic "nothing here yet" for a path that never resolves.
        let st = State {
            repo_root: Some(repo_root()),
            ..state()
        };
        let opts = Options {
            harness: vec!["cursor".into()],
            ..Options::default()
        };
        let applied = Applied {
            wrote_hook_sh: true,
            wrote_bootstrap: true,
            wrote_gitattributes: true,
            pinned_version: running().to_string(),
            digests_pinned: true,
            wired: vec![Wired {
                label: "Cursor",
                kind: Kind::Hooks,
                path: Some(PathBuf::from(".cursor/hooks.json")),
                command: "dira hook cursor".into(),
                events_added: 7,
                note: None,
            }],
            warnings: Vec::new(),
        };
        let applier = RecordingApplier::new(applied);
        let mut ui = ScriptedUi::new().with_confirms(&[true]);
        let outcome = cloud_repo(&applier, &st, &opts, &mut ui).await;
        assert!(matches!(outcome, StepOutcome::Done(_)), "got {outcome:?}");
        assert_eq!(*applier.requested.borrow(), vec!["cursor".to_string()]);
    }

    #[tokio::test]
    async fn an_approved_plan_accepts_the_fresh_wire_prompt() {
        let st = State {
            repo_root: Some(repo_root()),
            cloud: Some(fresh_status()),
            ..state()
        };
        let applier = RecordingApplier::new(fresh_applied());
        let mut ui = Approved;
        let outcome = cloud_repo(&applier, &st, &Options::default(), &mut ui).await;
        assert!(matches!(outcome, StepOutcome::Done(_)), "got {outcome:?}");
    }

    /// An applier error (a corrupt config under `Refuse`, say) is recorded
    /// as `Failed` and never propagates: the run must go on to the knowledge
    /// step, and the summary names what went wrong.
    #[tokio::test]
    async fn an_apply_error_is_a_failed_outcome_never_a_panic_or_abort() {
        struct Broken;
        impl CloudApplier for Broken {
            fn apply<'a>(
                &'a self,
                _root: &'a Path,
                _req: &'a crate::cloud_init::ApplyRequest<'a>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = anyhow::Result<crate::cloud_init::Applied>>
                        + 'a,
                >,
            > {
                Box::pin(async {
                    Err(anyhow::anyhow!(
                        ".cursor/hooks.json is not valid JSON — refusing to overwrite it"
                    ))
                })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let st = State {
            repo_root: Some(dir.path().to_path_buf()),
            cloud: Some(crate::cloud_init::status(
                dir.path(),
                crate::cloud_init::CLOUD_WIRABLE,
            )),
            ..state()
        };
        let mut ui = ScriptedUi::new();
        let outcome = cloud_repo(&Broken, &st, &Options::default(), &mut ui).await;
        match outcome {
            StepOutcome::Failed(m) => {
                assert!(m.starts_with("cloud wiring:"), "{m}");
                assert!(m.contains("hooks.json"), "{m}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    /// The applier's advisories reach the user through the wizard's own
    /// channel, not a stderr line lost between prompts.
    #[tokio::test]
    async fn applier_warnings_are_said_through_the_ui() {
        struct Warns;
        impl CloudApplier for Warns {
            fn apply<'a>(
                &'a self,
                _root: &'a Path,
                _req: &'a crate::cloud_init::ApplyRequest<'a>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = anyhow::Result<crate::cloud_init::Applied>>
                        + 'a,
                >,
            > {
                Box::pin(async {
                    let mut a = fresh_applied();
                    a.warnings
                        .push(".dira/hook.sh is excluded by this repo's .gitignore".into());
                    Ok(a)
                })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let st = State {
            repo_root: Some(dir.path().to_path_buf()),
            cloud: Some(crate::cloud_init::status(
                dir.path(),
                crate::cloud_init::CLOUD_WIRABLE,
            )),
            ..state()
        };
        let mut ui = ScriptedUi::new();
        let outcome = cloud_repo(&Warns, &st, &Options::default(), &mut ui).await;
        assert!(matches!(outcome, StepOutcome::Done(_)), "{outcome:?}");
        // `ScriptedUi` records `say` lines alongside the questions it was asked.
        assert!(
            ui.asked
                .iter()
                .any(|l| l.contains("warning:") && l.contains(".gitignore")),
            "said: {:?}",
            ui.asked
        );
    }

    // --- zavet:specs -------------------------------------------------------

    /// A plugin stand-in: records the argv and, like the real `spec-sources
    /// --detect --write`, appends the missing lines to `.zavet/config`.
    #[cfg(unix)]
    struct LinkingPlugin {
        calls: std::cell::RefCell<Vec<Vec<String>>>,
        write: Option<&'static str>,
        exit: i32,
        /// stdout of `version --json` / `spec-sources --json` (empty = an
        /// older plugin that advertises nothing).
        version: &'static str,
        rules: &'static str,
    }

    #[cfg(unix)]
    impl LinkingPlugin {
        fn new(write: Option<&'static str>, exit: i32) -> Self {
            Self {
                calls: Default::default(),
                write,
                exit,
                version: "",
                rules: "",
            }
        }
    }

    #[cfg(unix)]
    impl crate::zavet_install::Runner for LinkingPlugin {
        fn run(&self, _p: &str, _a: &[&str]) -> Option<std::process::Output> {
            panic!("the step must pin the repo with run_in")
        }
        fn run_in(&self, dir: &Path, _prog: &str, args: &[&str]) -> Option<std::process::Output> {
            self.calls
                .borrow_mut()
                .push(args.iter().map(|s| s.to_string()).collect());
            let stdout = match args {
                ["version", "--json"] => self.version.as_bytes().to_vec(),
                ["spec-sources", "--json"] => self.rules.as_bytes().to_vec(),
                _ => Vec::new(),
            };
            if let (Some(lines), true) = (self.write, args.contains(&"--write")) {
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new()
                    .append(true)
                    .open(dir.join(".zavet/config"))
                    .unwrap();
                f.write_all(lines.as_bytes()).unwrap();
            }
            #[cfg(unix)]
            let status = {
                use std::os::unix::process::ExitStatusExt;
                std::process::ExitStatus::from_raw(self.exit << 8)
            };
            #[cfg(not(unix))]
            let status = std::process::Command::new("cmd")
                .arg("/C")
                .arg("exit 0")
                .status()
                .unwrap();
            Some(std::process::Output {
                status,
                stdout,
                stderr: b"boom".to_vec(),
            })
        }
    }

    /// A repo with `.zavet/`, an `openspec/` dir and a fake plugin root.
    fn spec_fixture(config: &str) -> (tempfile::TempDir, tempfile::TempDir, State) {
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".zavet")).unwrap();
        std::fs::write(repo.path().join(".zavet/config"), config).unwrap();
        std::fs::create_dir_all(repo.path().join("openspec")).unwrap();
        let plugin = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(plugin.path().join("bin")).unwrap();
        std::fs::write(plugin.path().join("bin/zavet"), "#!/bin/sh\n").unwrap();
        let st = State {
            repo_root: Some(repo.path().to_path_buf()),
            has_zavet_dir: true,
            ..state()
        };
        (repo, plugin, st)
    }

    #[cfg(unix)]
    #[test]
    fn spec_step_links_detected_frameworks_through_the_plugin_binary() {
        let (repo, plugin, st) = spec_fixture("prefix: D\n");
        let root = plugin.path().display().to_string();
        let runner = LinkingPlugin::new(Some("spec-source: openspec openspec\n"), 0);
        let mut ui = ScriptedUi::new();
        let out = zavet_spec_sources(
            &runner,
            &|| Some(root.clone()),
            &st,
            &Options::default(),
            true,
            &mut ui,
        );
        assert!(
            matches!(&out, StepOutcome::Done(m) if m.contains("Linked OpenSpec")),
            "got {out:?}"
        );
        assert_eq!(
            runner.calls.borrow()[0],
            vec![
                "spec-sources".to_string(),
                "--detect".into(),
                "--write".into()
            ]
        );
        // An older plugin advertises no `spec_sources_json`: it is never asked
        // for `spec-sources --json`, and the report just says "Linked".
        assert_eq!(
            runner.calls.borrow()[1..],
            [vec!["version".to_string(), "--json".into()]]
        );
        // A second run finds the line and does nothing.
        let again = zavet_spec_sources(
            &runner,
            &|| Some(root.clone()),
            &st,
            &Options::default(),
            true,
            &mut ScriptedUi::new(),
        );
        assert!(
            matches!(again, StepOutcome::AlreadyDone(_)),
            "got {again:?}"
        );
        assert_eq!(runner.calls.borrow().len(), 2, "no second spawn");
        drop(repo);
    }

    #[test]
    fn spec_step_never_spawns_when_there_is_nothing_to_link_or_no_plugin() {
        struct Boom;
        impl crate::zavet_install::Runner for Boom {
            fn run(&self, _p: &str, _a: &[&str]) -> Option<std::process::Output> {
                panic!("must not spawn")
            }
        }
        // Already declared.
        let (_r, plugin, st) = spec_fixture("spec-source: openspec openspec\n");
        let root = plugin.path().display().to_string();
        let o = zavet_spec_sources(
            &Boom,
            &|| Some(root.clone()),
            &st,
            &Options::default(),
            true,
            &mut ScriptedUi::new(),
        );
        assert!(matches!(o, StepOutcome::AlreadyDone(_)), "got {o:?}");
        // Plugin not found: skipped with the manual route, not failed.
        let (_r, _p, st) = spec_fixture("prefix: D\n");
        let o = zavet_spec_sources(
            &Boom,
            &|| None,
            &st,
            &Options::default(),
            true,
            &mut ScriptedUi::new(),
        );
        assert!(
            matches!(&o, StepOutcome::Skipped(m) if m.contains("/zavet:spec-adopt")),
            "got {o:?}"
        );
        // No .zavet/ yet.
        let o = zavet_spec_sources(
            &Boom,
            &|| None,
            &st,
            &Options::default(),
            false,
            &mut ScriptedUi::new(),
        );
        assert!(matches!(o, StepOutcome::Skipped(_)), "got {o:?}");
        // --no-zavet.
        let opts = Options {
            no_zavet: true,
            ..Options::default()
        };
        let o = zavet_spec_sources(&Boom, &|| None, &st, &opts, true, &mut ScriptedUi::new());
        assert!(matches!(o, StepOutcome::Skipped(_)), "got {o:?}");
        // No framework at all.
        let bare = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(bare.path().join(".zavet")).unwrap();
        let st = State {
            repo_root: Some(bare.path().to_path_buf()),
            has_zavet_dir: true,
            ..state()
        };
        let o = zavet_spec_sources(
            &Boom,
            &|| None,
            &st,
            &Options::default(),
            true,
            &mut ScriptedUi::new(),
        );
        assert!(matches!(o, StepOutcome::AlreadyDone(_)), "got {o:?}");
    }

    #[cfg(unix)]
    #[test]
    fn spec_step_reports_a_failing_plugin_without_aborting() {
        let (_r, plugin, st) = spec_fixture("prefix: D\n");
        let root = plugin.path().display().to_string();
        let runner = LinkingPlugin::new(None, 2);
        let o = zavet_spec_sources(
            &runner,
            &|| Some(root.clone()),
            &st,
            &Options::default(),
            true,
            &mut ScriptedUi::new(),
        );
        assert!(
            matches!(&o, StepOutcome::Failed(m) if m.contains("boom")),
            "got {o:?}"
        );
        // Exit 0 but nothing declared is also a failure, not a false "linked".
        let runner = LinkingPlugin::new(None, 0);
        let o = zavet_spec_sources(
            &runner,
            &|| Some(root.clone()),
            &st,
            &Options::default(),
            true,
            &mut ScriptedUi::new(),
        );
        assert!(matches!(o, StepOutcome::Failed(_)), "got {o:?}");
    }

    #[test]
    fn the_link_question_names_the_rule_files_that_come_with_it() {
        let q = spec_link_question(&["openspec".into(), "speckit".into()]);
        assert!(
            q.starts_with("Link OpenSpec, Spec Kit to zavet spec sources"),
            "{q}"
        );
        assert!(q.contains("adds spec-source lines to .zavet/config"), "{q}");
        assert!(
            q.contains("OpenSpec's config.yaml context and rules and the Spec Kit constitution"),
            "{q}"
        );
        assert!(q.contains("agent context, read-only"), "{q}");
        // A framework without standing rules adds no clause.
        let q = spec_link_question(&["superpowers".into()]);
        assert_eq!(
            q,
            "Link superpowers to zavet spec sources (adds spec-source lines to .zavet/config)?"
        );
        assert_eq!(
            rule_names(&["bmad".into(), "openspec".into(), "speckit".into()]).as_deref(),
            Some(
                "the BMAD project context, OpenSpec's config.yaml context and rules and the \
                 Spec Kit constitution"
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn spec_step_reports_the_rule_files_linking_switched_on() {
        let (_r, plugin, st) = spec_fixture("prefix: D\n");
        let root = plugin.path().display().to_string();
        let mut runner = LinkingPlugin::new(Some("spec-source: openspec openspec\n"), 0);
        runner.version = r#"{"v":1,"version":"1.9.0","specs_json":1,"spec_sources_json":1}"#;
        runner.rules = concat!(
            r#"{"v":1,"type":"spec-source","kind":"openspec","root":"openspec","state":"ok"}"#,
            "\n",
            r#"{"v":1,"type":"rule-source","kind":"openspec-config","path":"openspec/config.yaml","enabled":true,"state":"ok"}"#,
            "\n",
            r#"{"v":1,"type":"rule-source","kind":"openspec-project-md","path":"openspec/project.md","enabled":true,"state":"legacy"}"#,
            "\n",
            r#"{"v":1,"type":"rule-source","kind":"bmad-agents-block","path":"AGENTS.md","enabled":false,"state":"off"}"#,
            "\n",
        );
        let mut ui = ScriptedUi::new();
        let out = zavet_spec_sources(
            &runner,
            &|| Some(root.clone()),
            &st,
            &Options::default(),
            true,
            &mut ui,
        );
        let StepOutcome::Done(msg) = &out else {
            panic!("got {out:?}")
        };
        assert!(msg.starts_with("Linked OpenSpec"), "{msg}");
        assert!(
            msg.contains(
                "rules in agent context: openspec/config.yaml (OpenSpec config), \
                 openspec/project.md (OpenSpec project.md, legacy)"
            ),
            "{msg}"
        );
        assert!(
            !msg.contains("AGENTS.md"),
            "an `off` source is not in context: {msg}"
        );
        assert!(
            ui.asked
                .iter()
                .any(|q| q.contains("OpenSpec's config.yaml context and rules")),
            "{:?}",
            ui.asked
        );
        let calls = runner.calls.borrow();
        assert_eq!(
            calls.last().unwrap(),
            &vec!["spec-sources".to_string(), "--json".into()]
        );
    }
}
