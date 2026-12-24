//! `dira init` — wire a harness's hooks so this machine reports to the daemon.
//!
//! - **Claude Code** (default): standard **command hooks**: each configured event
//!   runs `dira hook claude`, which reads the event JSON on stdin and forwards it
//!   to the daemon over the socket. Merged idempotently into `.claude/settings.json`
//!   (project) or `~/.claude/settings.json` (`--global`), preserving existing keys.
//! - **Gemini CLI** (`dira init gemini`): Gemini's hooks live under a `hooks` object
//!   in `~/.gemini/settings.json` (or `.gemini/settings.json`) with the same nested
//!   shape as Claude; each event runs `dira hook gemini` over the stdin→socket shim.
//! - **Cursor** (`dira init cursor`): Cursor reads `~/.cursor/hooks.json` (or
//!   `.cursor/hooks.json`); each event maps to an array of `{ command }` entries
//!   running `dira hook cursor`.
//! - **Codex** (`dira init codex`): Codex reads command hooks from
//!   `~/.codex/config.toml` `[[hooks.<Event>]]` (honouring `CODEX_HOME`); we merge
//!   the hook tables with `toml_edit` so events flow over the same stdin→socket shim.
//! - **OpenCode** (`dira init opencode`): OpenCode has no command hooks, so we
//!   write a tiny forwarder **plugin** to `~/.config/opencode/plugin/dira.js`
//!   that HTTP-POSTs to the daemon's `/hooks/opencode` route.
//! - **Grok Build** (`dira init grok`): grok-build merges every `*.json` in
//!   `~/.grok/hooks/`, so we write a dedicated hooks file
//!   `~/.grok/hooks/dira.json` (user scope is always trusted); each event runs
//!   `dira hook grok` over the stdin→socket shim.

use anyhow::{bail, Context, Result};
use dira_core::{Config, Store};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// What a single harness's wiring actually did.
///
/// The `run*` functions used to print their own three-line report and return
/// `Result<()>`, which made them unusable from anything that needs to
/// summarise several harnesses at once (`dira onboard` wires every detected
/// harness in one pass and prints one block at the end). Printing therefore
/// moved to the callers; `dira init`'s own output is unchanged, rendered by
/// [`Wired::print`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wired {
    /// Human label, as it appears in the report (`Claude Code`).
    pub label: &'static str,
    /// How this harness is wired, which is the whole reason the report has
    /// two wordings: five harnesses merge hook entries, OpenCode gets a
    /// forwarder plugin instead.
    pub kind: Kind,
    /// Where the config was written. `None` when nothing was written —
    /// `--print`.
    pub path: Option<PathBuf>,
    /// The hook command embedded in the config — or, for a [`Kind::Plugin`]
    /// harness, the URL its forwarder posts to.
    pub command: String,
    /// How many events this run newly added. Zero with a `Some(path)` means
    /// every event was already wired — the idempotent re-run case.
    pub events_added: usize,
    /// Harness-specific aside (grok's user-level-only note).
    pub note: Option<String>,
}

/// How a harness receives its wiring.
///
/// The distinction is real, not cosmetic — it decides whether `events_added`
/// counts merged events or a single rewritten file — and it is what the two
/// report wordings are derived from, so neither wording has to be carried on
/// the instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Hook entries merged into the harness's own JSON config.
    Hooks,
    /// A forwarder plugin file written whole (OpenCode).
    Plugin,
}

impl Wired {
    /// Nothing was added because everything was already there.
    pub fn already_wired(&self) -> bool {
        self.path.is_some() && self.events_added == 0
    }

    /// The report's first-line verb and second-line label, derived from
    /// [`Kind`] rather than carried per instance.
    ///
    /// Split out of [`print`] so it is assertable without capturing stdout —
    /// the wording is the part worth pinning, and it has no other guard.
    ///
    /// [`print`]: Wired::print
    fn headline(&self) -> (String, &'static str) {
        match self.kind {
            Kind::Hooks => (format!("wired {} hooks", self.label), "hook command"),
            Kind::Plugin => (format!("wrote {} forwarder plugin", self.label), "posts to"),
        }
    }

    /// The report `dira init` has always printed, byte for byte.
    pub fn print(&self) {
        let Some(path) = &self.path else {
            return; // --print / codex already emitted the payload itself
        };
        if let Some(note) = &self.note {
            println!("{note}");
        }
        let (written, command_label) = self.headline();
        println!(
            "{written} {} {}",
            crate::theme::glyphs().arrow,
            path.display()
        );
        println!("{command_label}: {}", self.command);
        println!("start the daemon with `dira daemon start`, then work as usual.");
    }
}

/// What to do when a harness's existing config file is not valid JSON.
///
/// The historical behaviour is [`OnUnparseable::Overwrite`]: parse failure
/// falls back to `{}`, so writing back silently discards whatever the file
/// held. That is defensible for `dira init`, where the user typed the
/// command at that exact file. It is not defensible for `dira onboard`,
/// which touches several files the user never named — hence
/// [`OnUnparseable::Refuse`], which reports the file and leaves it alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnUnparseable {
    /// Start from `{}` and overwrite (the `dira init` default).
    Overwrite,
    /// Error out, touching nothing.
    Refuse,
}

/// Claude Code events we hook and whether they need a tool matcher. Not every
/// Claude Code can be given all of them: see [`claude_code_events`].
pub(crate) const CLAUDE_EVENTS: &[(&str, bool)] = &[
    ("SessionStart", false),
    ("SessionEnd", false),
    ("UserPromptSubmit", false),
    ("Stop", false),
    ("SubagentStop", false),
    ("Notification", false),
    ("PreToolUse", true),
    ("PostToolUse", true),
    ("PostToolUseFailure", true),
    ("StopFailure", false),
    ("SubagentStart", false),
    ("PostCompact", false),
];

/// The part of [`CLAUDE_EVENTS`] every Claude Code knows. The rest came later.
const CLAUDE_BASE_EVENTS: &[(&str, bool)] = CLAUDE_EVENTS.split_at(8).0;

/// The first Claude Code that skips a hook event it does not know. Before it,
/// one unknown name in `settings.json` made it ignore the whole file: every
/// hook, and the user's permissions with them.
const CLAUDE_TOLERANT: semver::Version = semver::Version::new(2, 1, 101);

/// The events to wire for the Claude Code installed here (DIRASH-0083). One too
/// old for the newer events gets the others, and so does one that will not say
/// its version. With no `claude` on `PATH` (the desktop app alone) it is taken to
/// be current, because Claude Code updates itself.
///
/// Runs `claude --version` once per process, so never on a hook's path or in a
/// detection pass that promises to run nothing.
pub(crate) fn claude_code_events() -> &'static [(&'static str, bool)] {
    static OLD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let old = *OLD.get_or_init(|| {
        crate::which::on_path("claude")
            .is_some_and(|exe| version_line(&exe).is_none_or(|line| rejects_unknown_events(&line)))
    });
    if old {
        CLAUDE_BASE_EVENTS
    } else {
        CLAUDE_EVENTS
    }
}

/// What everyone who uses a committed `.claude/settings.json` needs to know
/// once it holds the newer events.
pub(crate) fn committed_claude_note() -> String {
    format!(
        "note: .claude/settings.json now needs Claude Code {CLAUDE_TOLERANT} or newer for \
         everyone who works in this repo; an older one ignores the whole file."
    )
}

/// The first line of `<exe> --version`, or `None` if it says nothing within
/// three seconds: a wrapper that hangs must not hang `dira doctor`.
fn version_line(exe: &Path) -> Option<String> {
    let mut child = std::process::Command::new(exe)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    // One line, not the end of the stream: a process the wrapper left behind can
    // hold the pipe open long after the answer.
    std::thread::spawn(move || {
        let mut line = String::new();
        let read = std::io::BufRead::read_line(&mut std::io::BufReader::new(stdout), &mut line);
        let _ = tx.send(read.ok().filter(|n| *n > 0).map(|_| line));
    });
    let line = rx.recv_timeout(std::time::Duration::from_secs(3));
    let _ = child.kill();
    let _ = child.wait();
    line.ok().flatten()
}

/// Does `claude --version` output (`2.1.357 (Claude Code)`) name a version from
/// before [`CLAUDE_TOLERANT`], or none at all?
fn rejects_unknown_events(version: &str) -> bool {
    version
        .split_whitespace()
        .next()
        .and_then(|v| semver::Version::parse(v).ok())
        .is_none_or(|v| v < CLAUDE_TOLERANT)
}

/// Gemini CLI events we hook and whether they need a tool matcher. Gemini's
/// lifecycle names differ from Claude's (`BeforeAgent`/`AfterAgent`/`BeforeTool`/
/// `AfterTool`); see `dira_sources::gemini`.
const GEMINI_EVENTS: &[(&str, bool)] = &[
    ("SessionStart", false),
    ("SessionEnd", false),
    ("BeforeAgent", false),
    ("AfterAgent", false),
    ("BeforeTool", true),
    ("AfterTool", true),
    ("Notification", false),
];

/// Cursor hook event names (camelCase). Mapped in `dira_sources::cursor`.
pub(crate) const CURSOR_EVENTS: &[&str] = &[
    "sessionStart",
    "sessionEnd",
    "beforeSubmitPrompt",
    "beforeShellExecution",
    "afterShellExecution",
    "afterFileEdit",
    "stop",
];

/// Grok Build events we hook and whether they need a tool matcher. grok-build's
/// event vocabulary is a superset of Claude Code's (values are mapped in
/// `dira_sources::grok`); no matcher — grok hooks fire for all tools without one.
const GROK_EVENTS: &[(&str, bool)] = &[
    ("SessionStart", false),
    ("SessionEnd", false),
    ("UserPromptSubmit", false),
    ("Stop", false),
    ("StopFailure", false),
    ("SubagentStop", false),
    ("PreToolUse", false),
    ("PostToolUse", false),
    ("PostToolUseFailure", false),
    ("PermissionDenied", false),
    ("Notification", false),
];

/// Every harness `wire` can actually wire, in help/report order.
///
/// This is deliberately **not** `dira_sources::canonical_harness_id`'s domain:
/// that table also resolves `generic`, a wire id used by the hook ingest path
/// for payloads from an unrecognised harness. There is nothing to write for
/// it, so accepting it here would mean a caller validating against the alias
/// table and then failing at dispatch — which is exactly what `dira onboard
/// --harness generic` used to do, passing its up-front check and then failing
/// mid-run, five steps deep.
pub const WIRABLE: &[&str] = &["claude", "codex", "gemini", "cursor", "opencode", "grok"];

/// Whether [`wire`] accepts this canonical id.
pub fn is_wirable(id: &str) -> bool {
    WIRABLE.contains(&id)
}

/// Wire one harness by canonical id — the single dispatch point.
///
/// `dira init` and `dira onboard` differ only in the three policy arguments,
/// so they share this rather than each carrying a six-arm match that has to
/// be updated in lockstep when a harness is added.
pub async fn wire(
    id: &str,
    config: &Config,
    global: bool,
    print_only: bool,
    on_unparseable: OnUnparseable,
) -> Result<Wired> {
    let instance = dira_core::instance::Instance::current();
    if let (Some(name), false) = (instance.name(), print_only) {
        // A harness has one config, and it belongs to the default instance:
        // rewriting it from a dev copy would point live capture at that copy.
        bail!(
            "instance `{name}` does not wire harnesses, because their config is shared with \
             the default instance. A harness started with DIRA_INSTANCE={name} already reports \
             to this instance through the wired `dira hook`. OpenCode is the exception: its \
             plugin holds one instance's port. Use --print to see the config."
        );
    }
    match id {
        "claude" => run(global, print_only, on_unparseable),
        "codex" => run_codex(print_only),
        "gemini" => run_gemini(global, print_only, on_unparseable),
        "cursor" => run_cursor(global, print_only, on_unparseable),
        "opencode" => run_opencode(config, print_only).await,
        "grok" => run_grok(global, print_only, on_unparseable),
        other => bail!(
            "unknown harness '{other}' (expected: {})",
            WIRABLE.join(", ")
        ),
    }
}

/// `dira init` (default) — wire Claude Code command hooks.
pub fn run(global: bool, print_only: bool, on_unparseable: OnUnparseable) -> Result<Wired> {
    let (command, legacy_command) = hook_commands("claude");
    let path = if global {
        claude_user_settings_path()?
    } else {
        PathBuf::from(".claude/settings.json")
    };
    let mut note = None;
    let mut short = false;
    let wired = apply_json_settings(
        path,
        print_only,
        on_unparseable,
        "Claude Code",
        &command,
        |s| {
            let events = claude_code_events();
            short = events.len() < CLAUDE_EVENTS.len();
            let added = inject_nested_hooks(
                s,
                events,
                "*",
                &HookWrite {
                    command_for: &|_| command.clone(),
                    legacy_command: Some(&legacy_command),
                    replace_dira: None,
                    harness: "claude",
                    timeout_for: None,
                },
            );
            if added == 0 {
                note = portable_wrapper_note(s, "claude");
            }
            added
        },
    )?;
    if !short && !global && wired.events_added > 0 {
        note.get_or_insert_with(committed_claude_note);
    }
    if short {
        note.get_or_insert_with(|| {
            format!(
                "note: this Claude Code is older than {CLAUDE_TOLERANT}, or did not say its version, so some hooks were \
                 left out. Update it and run `dira init` again."
            )
        });
    }
    Ok(Wired { note, ..wired })
}

/// `dira init gemini` — wire Gemini CLI command hooks into `~/.gemini/settings.json`
/// (or `.gemini/settings.json` without `--global`).
pub fn run_gemini(global: bool, print_only: bool, on_unparseable: OnUnparseable) -> Result<Wired> {
    let (command, legacy_command) = hook_commands("gemini");
    let path = if global {
        dira_core::config::home_dir()
            .context("resolve home directory")?
            .join(".gemini/settings.json")
    } else {
        PathBuf::from(".gemini/settings.json")
    };
    // Gemini matches tool events by regex, so the catch-all is `.*` (not Claude's `*`).
    apply_json_settings(
        path,
        print_only,
        on_unparseable,
        "Gemini CLI",
        &command,
        |s| {
            inject_nested_hooks(
                s,
                GEMINI_EVENTS,
                ".*",
                &HookWrite {
                    command_for: &|_| command.clone(),
                    legacy_command: Some(&legacy_command),
                    replace_dira: None,
                    harness: "gemini",
                    timeout_for: None,
                },
            )
        },
    )
}

/// `dira init cursor` — wire Cursor agent hooks into `~/.cursor/hooks.json`
/// (or `.cursor/hooks.json` without `--global`).
pub fn run_cursor(global: bool, print_only: bool, on_unparseable: OnUnparseable) -> Result<Wired> {
    let (command, legacy_command) = hook_commands("cursor");
    let path = if global {
        dira_core::config::home_dir()
            .context("resolve home directory")?
            .join(".cursor/hooks.json")
    } else {
        PathBuf::from(".cursor/hooks.json")
    };
    let mut note = None;
    let wired = apply_json_settings(path, print_only, on_unparseable, "Cursor", &command, |s| {
        let added = inject_flat_hooks(
            s,
            CURSOR_EVENTS,
            &HookWrite {
                command_for: &|_| command.clone(),
                legacy_command: Some(&legacy_command),
                replace_dira: None,
                harness: "cursor",
                timeout_for: None,
            },
        );
        if added == 0 {
            note = portable_wrapper_note(s, "cursor");
        }
        added
    })?;
    Ok(Wired { note, ..wired })
}

/// `dira init grok` — wire Grok Build hooks into `~/.grok/hooks/dira.json`.
/// grok-build has no equivalent project-local scope we can write without a
/// folder-trust prompt, so hooks are always written user-level regardless of
/// `--global`. Home resolves via `home_dir()` (USERPROFILE-aware) and the
/// command goes through `hook_commands` like every other harness — grok-build
/// runs natively on windows too, with the same `%USERPROFILE%\.grok` layout.
pub fn run_grok(global: bool, print_only: bool, on_unparseable: OnUnparseable) -> Result<Wired> {
    let (command, legacy_command) = hook_commands("grok");
    let path = dira_core::config::home_dir()
        .context("resolve home directory")?
        .join(".grok/hooks/dira.json");
    // Carried on the result rather than printed here, so the caller decides
    // ordering — `Wired::print` emits it above the wired line exactly as
    // before, and `dira onboard` folds it into its own summary.
    let note = (!global && !print_only).then(|| {
        format!(
            "note: grok hooks are user-level only (no trusted project scope); writing {}",
            path.display()
        )
    });
    let wired = apply_json_settings(
        path,
        print_only,
        on_unparseable,
        "Grok Build",
        &command,
        |s| {
            inject_nested_hooks(
                s,
                GROK_EVENTS,
                "*",
                &HookWrite {
                    command_for: &|_| command.clone(),
                    legacy_command: Some(&legacy_command),
                    replace_dira: None,
                    harness: "grok",
                    timeout_for: None,
                },
            )
        },
    )?;
    Ok(Wired { note, ..wired })
}

/// Resolve the path to this `dira` executable, canonicalized and normalized
/// for embedding into generated hook command strings.
///
/// Uses `dunce::canonicalize` instead of `std::fs::canonicalize`: on Windows,
/// std's canonicalize returns a `\\?\C:\...` verbatim-prefixed path, which —
/// once embedded into a hook config — breaks both Git Bash and PowerShell
/// (neither treats `\\?\` as an ordinary path). `dunce` strips the prefix
/// when it's safe to and is a no-op on unix.
pub(crate) fn dira_exe_path() -> String {
    let raw = std::env::current_exe()
        .ok()
        .and_then(|p| dunce::canonicalize(&p).ok())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "dira".to_string());
    normalize_exe_path(raw)
}

/// On Windows, rewrite backslashes to forward slashes: `C:/Users/.../dira.exe`
/// is valid input to Win32, cmd.exe, PowerShell, and Git Bash alike, and it
/// keeps the printed Codex TOML snippet free of `\`-escape issues (TOML basic
/// strings treat `\` as an escape character, so a raw Windows path would need
/// every backslash doubled).
#[cfg(windows)]
fn normalize_exe_path(path: String) -> String {
    path.replace('\\', "/")
}

#[cfg(not(windows))]
fn normalize_exe_path(path: String) -> String {
    path
}

/// Quote `path` for embedding into a generated command string when it
/// contains whitespace (e.g. `/Users/John Doe/.local/bin/dira`). This was
/// broken on every platform before (not just Windows) — fixed once here for
/// every call site that builds a hook command string.
pub(crate) fn quote_if_needed(path: &str) -> String {
    if path.chars().any(char::is_whitespace) {
        format!("\"{path}\"")
    } else {
        path.to_string()
    }
}

/// Build the `dira hook <harness>` command string in both forms an
/// idempotency check must recognize:
/// - `command` — the current, quoted-if-needed form actually written today.
/// - `legacy_command` — the always-unquoted form earlier `dira init` builds
///   wrote, so re-running `init` after an upgrade recognizes its own
///   previously-installed (unquoted) entry instead of adding a duplicate.
fn hook_commands(harness: &str) -> (String, String) {
    let exe = dira_exe_path();
    let command = format!("{} hook {harness}", quote_if_needed(&exe));
    let legacy_command = format!("{exe} hook {harness}");
    (command, legacy_command)
}

/// Does this hook group already carry a command the predicate accepts?
///
/// The single source of truth for "is dira wired here", shared by `dira init`'s
/// idempotency check and `dira doctor`'s reader — they cannot disagree about
/// what a wired entry looks like if they ask the same function.
fn group_has_matching(group: &Value, current: impl Fn(&str) -> bool) -> bool {
    group
        .get("hooks")
        .and_then(|h| h.as_array())
        .map(|hs| {
            hs.iter().any(|h| {
                matches!(
                    h.get("command").and_then(|c| c.as_str()),
                    Some(c) if current(c)
                )
            })
        })
        .unwrap_or(false)
}

/// Does this command string invoke *some* `dira hook <harness>`, whatever
/// binary it names?
///
/// This — not an exact string match — is the right question for "are hooks
/// wired". The path in a working config is routinely not this process's path:
/// the user may be running a dev build, a different install prefix, or a
/// command with a shell variable in it (`$HOME/.local/bin/dira hook claude`,
/// which the harness expands and we cannot). Whether the configured binary is
/// the right one is a separate question, and `hooks.exe_path` answers it.
/// Matched on the command's *suffix* rather than by parsing out the executable
/// first. The pre-upgrade unquoted form can itself contain spaces
/// (`/Users/John Doe/bin/dira hook claude`), so splitting on whitespace
/// mis-reads exactly the configs that most need recognising. Requiring a
/// non-empty prefix keeps a bare `hook claude` from matching, and anchoring
/// the end keeps `dira hook claude --dry-run` from doing so either.
pub(crate) fn command_invokes_hook(command: &str, harness: &str) -> bool {
    let command = command.trim();
    let suffix = format!(" hook {harness}");
    if command.ends_with(&suffix) && command.len() > suffix.len() {
        return true;
    }
    // The repo-committed portable wrappers `dira cloud init` writes are
    // dira-wired too — the reader must recognise them or `doctor` reports a
    // teleport-ready repo as unwired.
    command_is_portable_wrapper(command, harness)
}

/// Is `command` one of the repo-committed portable wrappers `dira cloud init`
/// writes (`sh …/.dira/hook.sh <harness>`, or `bootstrap.sh` which ends by
/// forwarding through it)? Anchored the same way as the direct form in
/// [`command_invokes_hook`]: suffix match, non-empty prefix, so a bare
/// `hook.sh claude` or a `--flag`-suffixed command doesn't count. The names
/// come from the writer's consts, so writer and reader cannot drift.
///
/// Split out from [`command_invokes_hook`] because two callers need the
/// distinction, not just the union: `dira init` in merge mode treats a
/// portable entry as already wired (never duplicates it with an absolute
/// path), and the portable hook itself yields to user-scope wiring only when
/// that wiring is *not* another portable wrapper.
pub(crate) fn command_is_portable_wrapper(command: &str, harness: &str) -> bool {
    let command = command.trim();
    [
        crate::cloud_init::HOOK_SCRIPT,
        crate::cloud_init::BOOTSTRAP_SCRIPT,
    ]
    .iter()
    .any(|script| {
        let suffix = format!("{script} {harness}");
        command.ends_with(&suffix) && command.len() > suffix.len()
    })
}

/// Is `event` wired to a dira hook for `harness` in this settings tree?
///
/// Handles both shapes we write, because they cannot be confused with each
/// other: a nested group (Claude/Gemini/Grok) carries its commands one level
/// down under `hooks`, and a Cursor entry carries `command` directly. Accepting
/// either means the caller never has to know which shape it is looking at.
///
/// Deliberately tolerant: a missing `hooks` object or a non-array
/// `hooks.<Event>` reads as "not wired", never as an error. A diagnostic that
/// refuses to run on a hand-edited config is a diagnostic nobody can use.
///
/// Shared with the portable hook's yield check (`hook_yield`), which asks the
/// same question of the user-scope file before forwarding an event.
pub(crate) fn event_is_wired(settings: &Value, event: &str, harness: &str) -> bool {
    let invokes = |v: &Value| {
        v.get("command")
            .and_then(|c| c.as_str())
            .is_some_and(|c| command_invokes_hook(c, harness))
    };
    settings
        .get("hooks")
        .and_then(|h| h.get(event))
        .and_then(|a| a.as_array())
        .is_some_and(|entries| {
            entries.iter().any(|e| {
                invokes(e)
                    || e.get("hooks")
                        .and_then(|h| h.as_array())
                        .is_some_and(|inner| inner.iter().any(invokes))
            })
        })
}

/// Is `event` wired for `harness` in this settings tree specifically through
/// a repo-committed portable wrapper — [`command_is_portable_wrapper`], not
/// [`command_invokes_hook`]'s broader "some dira hook, direct or portable"
/// question [`event_is_wired`] answers?
///
/// Shared tree-walk with [`event_is_wired`], narrower predicate. This is the
/// other half of the portable hook's yield condition (DIRASH-0037): the
/// marker (`DIRA_HOOK_VIA=portable`) alone is not proof that a real portable
/// invocation is under way, so `hook_yield` also asks whether the
/// **project**-scope config for this harness genuinely wires this event
/// through the wrapper before it will let a live user-scope entry take over.
pub(crate) fn event_wired_by_portable_wrapper(
    settings: &Value,
    event: &str,
    harness: &str,
) -> bool {
    let wraps = |v: &Value| {
        v.get("command")
            .and_then(|c| c.as_str())
            .is_some_and(|c| command_is_portable_wrapper(c, harness))
    };
    settings
        .get("hooks")
        .and_then(|h| h.get(event))
        .and_then(|a| a.as_array())
        .is_some_and(|entries| {
            entries.iter().any(|e| {
                wraps(e)
                    || e.get("hooks")
                        .and_then(|h| h.as_array())
                        .is_some_and(|inner| inner.iter().any(wraps))
            })
        })
}

/// Which of `events` have no dira entry for `harness`. Empty ⇒ fully wired.
pub(crate) fn missing_hooks(settings: &Value, events: &[&str], harness: &str) -> Vec<String> {
    events
        .iter()
        .filter(|e| !event_is_wired(settings, e, harness))
        .map(|e| (*e).to_string())
        .collect()
}

/// Every dira-looking hook command string in a settings tree — including ones
/// pointing at a *different* binary, which is exactly what the "did you move or
/// reinstall dira" check needs and what a wired/not-wired predicate cannot see.
///
/// Walks both shapes: nested groups (`hooks.<Event>[].hooks[].command`) and
/// Cursor's flat entries (`hooks.<event>[].command`).
pub(crate) fn dira_hook_commands(settings: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(events) = settings.get("hooks").and_then(|h| h.as_object()) else {
        return out;
    };
    let mut push = |v: &Value| {
        if let Some(c) = v.get("command").and_then(|c| c.as_str()) {
            if c.contains(" hook ") && !out.iter().any(|s: &String| s == c) {
                out.push(c.to_string());
            }
        }
    };
    for entries in events.values().filter_map(|e| e.as_array()) {
        for entry in entries {
            // Cursor's flat form: the command sits on the entry itself.
            push(entry);
            // Nested form: one level deeper, under the group's `hooks`.
            for inner in entry
                .get("hooks")
                .and_then(|h| h.as_array())
                .into_iter()
                .flatten()
            {
                push(inner);
            }
        }
    }
    out
}

/// When a merge-mode write (`dira init`) added nothing because every event
/// was already carried by a `dira cloud init` portable wrapper, the note
/// `run`/`run_cursor` attach to the result explaining why — a bare "wired 0
/// events" reads as broken, not as "already covered by the committed
/// wrapper". `None` when nothing wired via the wrapper (the ordinary
/// already-wired-by-`dira init`-itself case, which needs no extra words).
pub(crate) fn portable_wrapper_note(settings: &Value, harness: &str) -> Option<String> {
    contains_portable_wrapper_command(settings, harness).then(|| {
        "note: hooks are already wired via the portable `dira cloud init` wrapper \
         (.dira/hook.sh / .dira/bootstrap.sh) — leaving it as-is."
            .to_string()
    })
}

/// Does `settings` carry any command, in either shape, that
/// [`command_is_portable_wrapper`] recognises for `harness`?
///
/// Deliberately NOT [`dira_hook_commands`]: that helper filters on the
/// literal substring `" hook "`, which the direct `dira hook <harness>` form
/// contains and the portable `sh …/.dira/hook.sh <harness>` form does not (no
/// space precedes `hook.sh`). Reusing it here would silently never match a
/// wrapper. Walks the same two shapes [`event_is_wired`] does.
fn contains_portable_wrapper_command(settings: &Value, harness: &str) -> bool {
    let Some(events) = settings.get("hooks").and_then(|h| h.as_object()) else {
        return false;
    };
    let matches = |v: &Value| {
        v.get("command")
            .and_then(|c| c.as_str())
            .is_some_and(|c| command_is_portable_wrapper(c, harness))
    };
    events.values().filter_map(|e| e.as_array()).any(|entries| {
        entries.iter().any(|entry| {
            matches(entry)
                || entry
                    .get("hooks")
                    .and_then(|h| h.as_array())
                    .is_some_and(|inner| inner.iter().any(matches))
        })
    })
}

/// Split the executable back out of a configured hook command string — the
/// inverse of [`quote_if_needed`].
///
/// Honours a leading double quote (a path with whitespace, the form `init`
/// writes today), otherwise splits on the first whitespace (the pre-upgrade
/// unquoted form). `None` for an empty or quote-only string.
pub(crate) fn hook_command_exe(command: &str) -> Option<String> {
    let command = command.trim();
    let exe = match command.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or_default(),
        None => command.split_whitespace().next().unwrap_or_default(),
    };
    (!exe.is_empty()).then(|| exe.to_string())
}

/// A harness config file `dira doctor` inspects, and the events it should carry.
pub(crate) struct HarnessConfig {
    pub harness: &'static str,
    pub scope: &'static str,
    pub path: PathBuf,
    /// Event names only. The writer additionally needs to know which take a
    /// matcher; a reader only has to know what should be present.
    pub events: Vec<&'static str>,
}

/// Every harness config `dira init` can write: `(harness, relative path, event
/// names, project-scoped)`.
///
/// Codex is absent: its config is TOML, not JSON, so the JSON wiring report
/// cannot read it. `dira init codex` merges it idempotently and reports what
/// it added.
/// Grok is user-level only, matching `run_grok`.
type HarnessRow = (&'static str, &'static str, fn() -> Vec<&'static str>, bool);
const HARNESS_CONFIGS: &[HarnessRow] = &[
    ("claude", ".claude/settings.json", claude_events, true),
    ("gemini", ".gemini/settings.json", gemini_events, true),
    ("cursor", ".cursor/hooks.json", cursor_events, true),
    ("grok", ".grok/hooks/dira.json", grok_events, false),
];

fn claude_events() -> Vec<&'static str> {
    CLAUDE_EVENTS.iter().map(|(e, _)| *e).collect()
}
fn gemini_events() -> Vec<&'static str> {
    GEMINI_EVENTS.iter().map(|(e, _)| *e).collect()
}
fn cursor_events() -> Vec<&'static str> {
    CURSOR_EVENTS.to_vec()
}
fn grok_events() -> Vec<&'static str> {
    GROK_EVENTS.iter().map(|(e, _)| *e).collect()
}

/// Every harness config to inspect, **project scope first** — that is Claude
/// Code's own precedence, so the first match for a harness is the entry that
/// would actually run.
pub(crate) fn harness_config_paths() -> Vec<HarnessConfig> {
    let home = dira_core::config::home_dir();
    let mut out = Vec::new();
    for (harness, rel, events, project_scoped) in HARNESS_CONFIGS {
        if *project_scoped {
            out.push(HarnessConfig {
                harness,
                scope: "project",
                path: PathBuf::from(rel),
                events: events(),
            });
        }
    }
    if let Ok(home) = &home {
        let claude_config_dir = dira_core::env::non_blank(ENV_CLAUDE_CONFIG_DIR);
        for (harness, rel, events, _) in HARNESS_CONFIGS {
            // Claude Code's user scope moves with CLAUDE_CONFIG_DIR; the
            // reader must look where Claude Code reads, or a relocated user
            // sees a stale `~/.claude/settings.json` reported as live wiring.
            let path = if *harness == "claude" {
                claude_user_settings_path_from(claude_config_dir.as_deref(), home)
            } else {
                home.join(rel)
            };
            out.push(HarnessConfig {
                harness,
                scope: "global",
                path,
                events: events(),
            });
        }
    }
    out
}

/// Env var Claude Code honours to relocate its user config directory
/// (`~/.claude` by default); the user-scope `settings.json` lives inside it.
pub(crate) const ENV_CLAUDE_CONFIG_DIR: &str = "CLAUDE_CONFIG_DIR";

/// The user-scope Claude Code settings file — the one `dira init --global`
/// writes and the portable hook's yield check reads. Honours
/// [`ENV_CLAUDE_CONFIG_DIR`] so writer and reader both follow Claude Code
/// when it has been relocated, and fall back to `~/.claude/settings.json`.
pub(crate) fn claude_user_settings_path() -> Result<PathBuf> {
    let config_dir = dira_core::env::non_blank(ENV_CLAUDE_CONFIG_DIR);
    // Looking the home directory up can fail, and a relocated config does not
    // depend on it.
    let home = match &config_dir {
        Some(_) => PathBuf::new(),
        None => dira_core::config::home_dir().context("resolve home directory")?,
    };
    Ok(claude_user_settings_path_from(config_dir.as_deref(), &home))
}

/// Pure core of [`claude_user_settings_path`], so the precedence is testable
/// without touching process-global env.
fn claude_user_settings_path_from(config_dir: Option<&str>, home: &Path) -> PathBuf {
    match config_dir {
        Some(dir) => PathBuf::from(dir).join("settings.json"),
        None => home.join(".claude/settings.json"),
    }
}

/// Load a JSON settings file (or start empty), let `inject` merge our hooks in,
/// then either print or write it back — preserving existing keys, their order
/// and the formatting of everything the merge left untouched (see
/// [`crate::json_splice`]); an unchanged file is not rewritten. Shared by the
/// harnesses whose config is JSON (Claude, Gemini, Cursor).
///
/// `inject` returns how many events it newly added, which is what lets a
/// caller distinguish "wired it" from "was already wired" without re-reading
/// the file.
pub(crate) fn apply_json_settings(
    path: PathBuf,
    print_only: bool,
    on_unparseable: OnUnparseable,
    label: &'static str,
    command: &str,
    inject: impl FnOnce(&mut Value) -> usize,
) -> Result<Wired> {
    // The original text and its parse, kept so an unchanged file is left
    // byte-identical and a changed one is spliced rather than re-serialised.
    let mut original: Option<(String, Value)> = None;
    let mut settings: Value = if path.exists() {
        let text = std::fs::read_to_string(&path)?;
        match serde_json::from_str::<Value>(&text) {
            Ok(v) => {
                original = Some((text, v.clone()));
                v
            }
            Err(e) => match on_unparseable {
                OnUnparseable::Overwrite => json!({}),
                OnUnparseable::Refuse => bail!(
                    "{} is not valid JSON ({e}) — refusing to overwrite it. \
                     Fix or move the file, then re-run.",
                    path.display()
                ),
            },
        }
    } else {
        json!({})
    };

    let events_added = inject(&mut settings);

    // `None` = nothing changed, so nothing is written.
    let rendered = match &original {
        Some((_, old)) if *old == settings => None,
        Some((text, old)) => Some(crate::json_splice::merge(text, old, &settings)),
        None => Some(serde_json::to_string_pretty(&settings)? + "\n"),
    };

    if print_only {
        let shown = rendered
            .as_deref()
            .or(original.as_ref().map(|(text, _)| text.as_str()))
            .unwrap_or_default();
        println!("{}", shown.trim_end());
        return Ok(Wired {
            label,
            kind: Kind::Hooks,
            path: None,
            command: command.to_string(),
            events_added,
            note: None,
        });
    }

    if let Some(rendered) = rendered {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, rendered)?;
    }
    Ok(Wired {
        label,
        kind: Kind::Hooks,
        path: Some(path),
        command: command.to_string(),
        events_added,
        note: None,
    })
}

/// Codex's hook events, and whether each takes a `matcher`. They mirror Claude
/// Code's; each runs the same forwarder.
const CODEX_EVENTS: &[(&str, bool)] = &[
    ("SessionStart", false),
    ("UserPromptSubmit", false),
    ("Stop", false),
    ("SubagentStop", false),
    ("PreToolUse", true),
    ("PostToolUse", true),
    ("PermissionRequest", false),
];

/// `~/.codex/config.toml`, honouring `CODEX_HOME`.
fn codex_config_path() -> Result<PathBuf> {
    if let Some(home) = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home).join("config.toml"));
    }
    Ok(dira_core::config::home_dir()
        .context("resolve home directory")?
        .join(".codex/config.toml"))
}

/// `dira init codex` — wire `dira hook codex` onto Codex's command hooks in
/// `~/.codex/config.toml`. The hook flows over the same stdin→socket shim as
/// Claude, so no HTTP bearer is needed.
///
/// Codex hooks use nested array-of-tables: `[[hooks.<Event>]]` (with an optional
/// regex `matcher`) then `[[hooks.<Event>.hooks]]` carrying `type`/`command`.
///
/// It used to only print the snippet for the user to paste, because merging
/// into arbitrary user TOML felt risky. That left Codex as the one harness
/// onboarding could not finish. `toml_edit` keeps every comment, key order and
/// formatting of the existing file, the merge only appends missing events, and
/// an unparseable file is refused rather than rewritten. `--print` still
/// prints the snippet and writes nothing.
pub fn run_codex(print_only: bool) -> Result<Wired> {
    let (command, _legacy_command) = hook_commands("codex");
    if print_only {
        print_codex_snippet(&command);
        return Ok(Wired {
            label: "Codex CLI",
            kind: Kind::Hooks,
            path: None,
            command,
            events_added: 0,
            note: None,
        });
    }
    let path = codex_config_path()?;
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let (merged, added) = merge_codex_hooks(&existing, &command).with_context(|| {
        format!(
            "{} is not valid TOML; fix it, or run `dira init codex --print` and paste the snippet",
            path.display()
        )
    })?;
    if added > 0 {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        std::fs::write(&path, merged).with_context(|| format!("write {}", path.display()))?;
    }
    Ok(Wired {
        label: "Codex CLI",
        kind: Kind::Hooks,
        path: Some(path),
        command,
        events_added: added,
        note: None,
    })
}

fn print_codex_snippet(command: &str) {
    // TOML basic strings use `"` as the delimiter, so a quoted exe path (see
    // `quote_if_needed`) needs its inner `"` escaped to stay valid TOML.
    let toml_command = command.replace('"', "\\\"");
    println!("# Add this to ~/.codex/config.toml to report Codex sessions to dira:");
    for (ev, needs_matcher) in CODEX_EVENTS {
        println!("[[hooks.{ev}]]");
        if *needs_matcher {
            println!("matcher = \".*\"");
        }
        println!("[[hooks.{ev}.hooks]]");
        println!("type = \"command\"");
        println!("command = \"{toml_command}\"");
        println!();
    }
}

/// Merge the dira hook for every [`CODEX_EVENTS`] event into a Codex
/// `config.toml`, returning the new text and how many events were added. An
/// event that already runs a `dira hook codex` command (any exe path) is left
/// alone, so a re-run is a no-op. Pure, so it is tested on strings.
fn merge_codex_hooks(existing: &str, command: &str) -> Result<(String, usize)> {
    use toml_edit::{value, ArrayOfTables, DocumentMut, Item, Table};
    let mut doc: DocumentMut = existing.parse()?;
    let hooks = doc
        .entry("hooks")
        .or_insert_with(|| {
            let mut t = Table::new();
            t.set_implicit(true);
            Item::Table(t)
        })
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("`hooks` is not a table"))?;

    fn runs_dira(entry: &Table) -> bool {
        let is_dira = |cmd: Option<&str>| cmd.is_some_and(|c| c.contains("hook codex"));
        match entry.get("hooks") {
            Some(Item::ArrayOfTables(aot)) => aot
                .iter()
                .any(|h| is_dira(h.get("command").and_then(|c| c.as_str()))),
            Some(Item::Value(v)) => v.as_array().is_some_and(|arr| {
                arr.iter().any(|h| {
                    is_dira(
                        h.as_inline_table()
                            .and_then(|t| t.get("command"))
                            .and_then(|c| c.as_str()),
                    )
                })
            }),
            _ => false,
        }
    }

    let mut added = 0;
    for (ev, needs_matcher) in CODEX_EVENTS {
        let item = hooks
            .entry(ev)
            .or_insert_with(|| Item::ArrayOfTables(ArrayOfTables::new()));
        let Some(aot) = item.as_array_of_tables_mut() else {
            // Some other shape we did not write; leave the user's config alone.
            continue;
        };
        if aot.iter().any(runs_dira) {
            continue;
        }
        let mut hook = Table::new();
        hook["type"] = value("command");
        hook["command"] = value(command);
        let mut inner = ArrayOfTables::new();
        inner.push(hook);
        let mut entry = Table::new();
        if *needs_matcher {
            entry["matcher"] = value(".*");
        }
        entry.insert("hooks", Item::ArrayOfTables(inner));
        aot.push(entry);
        added += 1;
    }
    Ok((doc.to_string(), added))
}

#[cfg(test)]
mod codex_tests {
    use super::*;

    #[test]
    fn merges_every_event_once_and_keeps_the_users_config() {
        let existing = "# my settings\nmodel = \"o4\"\n\n[profiles.fast]\nmodel = \"mini\"\n";
        let (out, added) = merge_codex_hooks(existing, "/bin/dira hook codex").unwrap();
        assert_eq!(added, CODEX_EVENTS.len());
        assert!(out.starts_with("# my settings\nmodel = \"o4\""));
        assert!(out.contains("[profiles.fast]"));
        let doc: toml_edit::DocumentMut = out.parse().unwrap();
        let pre = doc["hooks"]["PreToolUse"].as_array_of_tables().unwrap();
        assert_eq!(pre.len(), 1);
        let first = pre.get(0).unwrap();
        assert_eq!(first["matcher"].as_str(), Some(".*"));
        let inner = first["hooks"].as_array_of_tables().unwrap().get(0).unwrap();
        assert_eq!(inner["command"].as_str(), Some("/bin/dira hook codex"));
        assert_eq!(inner["type"].as_str(), Some("command"));

        let (again, added_again) = merge_codex_hooks(&out, "/other/dira hook codex").unwrap();
        assert_eq!(
            added_again, 0,
            "a re-run with another exe path adds nothing"
        );
        assert_eq!(again, out);
    }

    #[test]
    fn keeps_the_users_own_hooks_on_the_same_event() {
        let existing = "[[hooks.Stop]]\n[[hooks.Stop.hooks]]\ntype = \"command\"\ncommand = \"notify-send done\"\n";
        let (out, added) = merge_codex_hooks(existing, "dira hook codex").unwrap();
        assert_eq!(added, CODEX_EVENTS.len());
        let doc: toml_edit::DocumentMut = out.parse().unwrap();
        assert_eq!(doc["hooks"]["Stop"].as_array_of_tables().unwrap().len(), 2);
        assert!(out.contains("notify-send done"));
    }

    #[test]
    fn refuses_a_file_that_is_not_toml() {
        assert!(merge_codex_hooks("this is = = not toml", "dira hook codex").is_err());
    }
}

/// Whether `path` already holds exactly `content` — a missing or unreadable
/// file, or content that differs at all, is "not current" and must be
/// (re)written. Pulled out of [`run_opencode`] so the no-op decision is
/// testable against a real temp file without resolving `home_dir()` or a
/// daemon bearer token, neither of which this check needs. Also the no-op
/// check for `dira cloud init`'s committed scripts (`cloud_init::write_script`).
pub(crate) fn content_is_current(path: &std::path::Path, content: &str) -> bool {
    std::fs::read_to_string(path).is_ok_and(|existing| existing == content)
}

/// `dira init opencode` — write the forwarder plugin to
/// `~/.config/opencode/plugin/dira.js` (or print it with `--print`). The plugin
/// POSTs Dira-vocabulary JSON to the daemon's HTTP `/hooks/opencode` route, so it
/// needs the daemon's bearer token + port.
pub async fn run_opencode(config: &Config, print_only: bool) -> Result<Wired> {
    // The plugin holds the token. On a new machine the daemon never ran, so it
    // is made here, except by `--print`, which writes nothing.
    if !print_only {
        let store = Store::open(&config.db_path).await;
        store
            .with_context(|| format!("open store at {}", config.db_path.display()))?
            .bearer()
            .await?;
    }
    let bearer = resolve_bearer(config).await?;
    let url = format!("http://127.0.0.1:{}", config.http_port);
    let plugin = dira_sources::opencode::plugin_js(&url, &bearer);
    let command = format!("{url}/hooks/opencode");

    if print_only {
        println!("{plugin}");
        return Ok(Wired {
            label: "OpenCode",
            kind: Kind::Plugin,
            path: None,
            command,
            events_added: 0,
            note: None,
        });
    }

    let home = dira_core::config::home_dir().context("resolve home directory")?;
    // verify on native Windows — OpenCode's Windows plugin directory is unconfirmed.
    let dir = home.join(".config/opencode/plugin");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("dira.js");

    // OpenCode is a written *plugin*, not merged events, so there is no
    // per-event count to report — one file, wholesale. `already_wired()`
    // is `path.is_some() && events_added == 0`, so an unconditional `1`
    // here meant it could never be true for OpenCode: every re-run —
    // including onboarding's second, nothing-should-change pass — rewrote
    // the file and reported it as newly wired. Read the existing file
    // first; identical content is a real no-op.
    let events_added = if content_is_current(&path, &plugin) {
        0
    } else {
        std::fs::write(&path, &plugin)?;
        1
    };
    Ok(Wired {
        label: "OpenCode",
        kind: Kind::Plugin,
        path: Some(path),
        command,
        events_added,
        note: None,
    })
}

/// Resolve the daemon's HTTP bearer the same way `dirad` does: `DIRA_BEARER`
/// env, else the value stored in the daemon's `meta` table. Errors if neither is
/// available (the daemon hasn't been started yet to mint one).
pub(crate) async fn resolve_bearer(config: &Config) -> Result<String> {
    if let Ok(env) = std::env::var("DIRA_BEARER") {
        if !env.is_empty() {
            return Ok(env);
        }
    }
    let none_yet = "no bearer token yet — run `dira daemon start` once (it mints one), \
                    or set DIRA_BEARER, then run this again";
    // `open` would create the store, and a missing one holds no token.
    if !config.db_path.exists() {
        bail!(none_yet);
    }
    let store = Store::open(&config.db_path)
        .await
        .with_context(|| format!("open store at {}", config.db_path.display()))?;
    store
        .meta_get("bearer")
        .await
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())
        .context(none_yet)
}

/// The `timeout_for` field of [`HookWrite`], named so clippy's
/// `type_complexity` lint doesn't fire on it inline.
pub(crate) type TimeoutFor<'a> = dyn Fn(&str) -> Option<u64> + 'a;

/// How a hook writer decides what to inject and what already counts as its
/// own. One policy struct instead of parallel writer stacks: `dira init` and
/// `dira cloud init` differ only in these four choices, and a single writer
/// keeps them both in agreement with the one reader ([`command_invokes_hook`]).
pub(crate) struct HookWrite<'a> {
    /// The command to inject for a given event — constant for `dira init`,
    /// per-event for `dira cloud init` (whose SessionStart runs the bootstrap
    /// while every other event goes through the wrapper).
    pub command_for: &'a dyn Fn(&str) -> String,
    /// A second, legacy spelling that also counts as current — the
    /// pre-upgrade unquoted form `dira init` may have written (see
    /// [`hook_commands`]). Never re-added, never stripped.
    pub legacy_command: Option<&'a str>,
    /// When set, strip any OTHER dira-invoking entry for this harness before
    /// adding (the `cloud init` replace semantics: an absolute-path
    /// `dira init` leftover must not coexist with the portable form).
    /// `None` = merge-only, `dira init`'s posture.
    pub replace_dira: Option<&'a str>,
    /// The harness this write is for — needed only to check an existing
    /// command against [`command_is_portable_wrapper`] in [`is_current`].
    ///
    /// [`is_current`]: HookWrite::is_current
    pub harness: &'a str,
    /// Per-event `"timeout"` (seconds) to embed beside `"command"`, or `None`
    /// to omit the field entirely — every `dira init` caller passes `None`,
    /// so its entries stay byte-identical. `dira cloud init`'s SessionStart/
    /// sessionStart bootstrap entry is the only thing that sets this: the
    /// provisioning step (download + daemon start) needs headroom past a
    /// harness's default hook timeout.
    pub timeout_for: Option<&'a TimeoutFor<'a>>,
}

impl HookWrite<'_> {
    /// Is an existing command string the entry this writer would inject?
    ///
    /// In merge mode (`replace_dira: None`, `dira init`'s posture) a
    /// repo-committed portable wrapper for this harness also counts as
    /// current: `dira init` must not lay a machine-specific entry beside a
    /// `dira cloud init` wrapper that already delivers the same event. Replace
    /// mode (`cloud init`) does not take this shortcut — it keeps exact
    /// matching so a stale wrapper spelling (an old script name, say) is still
    /// recognised as stale and replaced rather than mistaken for current.
    fn is_current(&self, existing: &str, desired: &str) -> bool {
        existing == desired
            || self.legacy_command == Some(existing)
            || (self.replace_dira.is_none() && command_is_portable_wrapper(existing, self.harness))
    }

    /// Should an existing command be stripped before adding `desired`?
    fn is_stale(&self, existing: &str, desired: &str) -> bool {
        self.replace_dira.is_some_and(|harness| {
            command_invokes_hook(existing, harness) && !self.is_current(existing, desired)
        })
    }
}

/// Ensure each event has our command hook under a Claude/Gemini-shaped `hooks`
/// object, without clobbering non-dira hooks. `matcher` is the catch-all value
/// for tool events (`*` for Claude, `.*` for Gemini's regex matcher).
/// Returns how many events changed (an add or, in replace mode, a strip).
pub(crate) fn inject_nested_hooks(
    settings: &mut Value,
    events: &[(&str, bool)],
    matcher: &str,
    write: &HookWrite,
) -> usize {
    let hooks = settings
        .as_object_mut()
        .expect("settings is an object")
        .entry("hooks")
        .or_insert_with(|| json!({}));
    let hooks = hooks.as_object_mut().expect("hooks is an object");

    let mut changed = 0;
    for (event, needs_matcher) in events {
        let desired = (write.command_for)(event);
        let arr = hooks
            .entry((*event).to_string())
            .or_insert_with(|| json!([]));
        let arr = match arr.as_array_mut() {
            Some(a) => a,
            None => continue,
        };

        let mut event_changed = false;
        if write.replace_dira.is_some() {
            // Strip stale dira entries from each group, then drop groups that
            // end up empty — non-dira hooks are never touched.
            for group in arr.iter_mut() {
                if let Some(inner) = group.get_mut("hooks").and_then(|h| h.as_array_mut()) {
                    let before = inner.len();
                    inner.retain(|e| {
                        !e.get("command")
                            .and_then(|c| c.as_str())
                            .is_some_and(|c| write.is_stale(c, &desired))
                    });
                    event_changed |= inner.len() != before;
                }
            }
            let before = arr.len();
            arr.retain(|group| {
                group
                    .get("hooks")
                    .and_then(|h| h.as_array())
                    .is_none_or(|inner| !inner.is_empty())
            });
            event_changed |= arr.len() != before;
        }

        let already = arr
            .iter()
            .any(|group| group_has_matching(group, |c| write.is_current(c, &desired)));
        if !already {
            let mut hook_entry = json!({ "type": "command", "command": desired });
            if let Some(seconds) = write.timeout_for.and_then(|f| f(event)) {
                hook_entry["timeout"] = json!(seconds);
            }
            let mut group = json!({ "hooks": [ hook_entry ] });
            if *needs_matcher {
                group["matcher"] = json!(matcher);
            }
            arr.push(group);
            event_changed = true;
        }
        changed += usize::from(event_changed);
    }
    changed
}

/// Cursor's flat-shape twin of [`inject_nested_hooks`]: each event holds
/// `{ command }` entries directly under a `{ version, hooks }` object.
pub(crate) fn inject_flat_hooks(settings: &mut Value, events: &[&str], write: &HookWrite) -> usize {
    let obj = settings.as_object_mut().expect("settings is an object");
    obj.entry("version".to_string()).or_insert_with(|| json!(1));
    let hooks = obj.entry("hooks".to_string()).or_insert_with(|| json!({}));
    let hooks = hooks.as_object_mut().expect("hooks is an object");

    let mut changed = 0;
    for event in events {
        let desired = (write.command_for)(event);
        let arr = hooks
            .entry((*event).to_string())
            .or_insert_with(|| json!([]));
        let arr = match arr.as_array_mut() {
            Some(a) => a,
            None => continue,
        };

        let before = arr.len();
        arr.retain(|e| {
            !e.get("command")
                .and_then(|c| c.as_str())
                .is_some_and(|c| write.is_stale(c, &desired))
        });
        let mut event_changed = arr.len() != before;

        let already = arr.iter().any(|e| {
            matches!(
                e.get("command").and_then(|c| c.as_str()),
                Some(c) if write.is_current(c, &desired)
            )
        });
        if !already {
            let mut entry = json!({ "command": desired });
            if let Some(seconds) = write.timeout_for.and_then(|f| f(event)) {
                entry["timeout"] = json!(seconds);
            }
            arr.push(entry);
            event_changed = true;
        }
        changed += usize::from(event_changed);
    }
    changed
}

/// Test-only shims mirroring the constant-command [`HookWrite`] every
/// `dira init` caller builds, so the injection tests keep their one-line shape.
#[cfg(test)]
fn inject_constant_nested(
    settings: &mut Value,
    command: &str,
    legacy: &str,
    events: &[(&str, bool)],
    matcher: &str,
) -> usize {
    let command_for = |_: &str| command.to_string();
    inject_nested_hooks(
        settings,
        events,
        matcher,
        &HookWrite {
            command_for: &command_for,
            legacy_command: Some(legacy),
            replace_dira: None,
            // "claude" regardless of `events`' actual harness (gemini/grok
            // tables also go through this shim): `harness` only feeds the
            // portable-wrapper shortcut in `is_current`, and none of these
            // fixtures contain a `.dira/hook.sh`/`bootstrap.sh` command for
            // it to (mis)match — see `HookWrite::is_current`.
            harness: "claude",
            timeout_for: None,
        },
    )
}

#[cfg(test)]
fn inject_constant_flat(settings: &mut Value, command: &str, legacy: &str) -> usize {
    let command_for = |_: &str| command.to_string();
    inject_flat_hooks(
        settings,
        CURSOR_EVENTS,
        &HookWrite {
            command_for: &command_for,
            legacy_command: Some(legacy),
            replace_dira: None,
            harness: "cursor",
            timeout_for: None,
        },
    )
}

#[cfg(test)]
mod reader_tests {
    use super::*;

    const CMD: &str = "\"/Users/John Doe/.local/bin/dira\" hook claude";
    const LEGACY: &str = "/Users/John Doe/.local/bin/dira hook claude";

    /// The anti-drift test: whatever the writer injects, the reader must
    /// recognise. Without it the two halves are free to disagree and `doctor`
    /// reports a correctly-wired machine as broken.
    #[test]
    fn the_reader_recognises_everything_the_writer_injects() {
        let mut s = json!({});
        inject_constant_nested(&mut s, CMD, LEGACY, CLAUDE_EVENTS, "*");
        assert!(missing_hooks(&s, &claude_events(), "claude").is_empty());

        let cursor_cmd = "\"/Users/John Doe/.local/bin/dira\" hook cursor";
        let mut c = json!({});
        inject_constant_flat(&mut c, cursor_cmd, cursor_cmd);
        assert!(missing_hooks(&c, CURSOR_EVENTS, "cursor").is_empty());
    }

    /// The wiring question is "does a dira hook entry exist", NOT "does it
    /// name this exact binary". A correctly-wired machine reads as unwired
    /// otherwise, every time doctor runs from a different path than the config
    /// records — a dev build, a different install prefix, or a command with an
    /// unexpanded `$HOME` in it. Binary identity is `hooks.exe_path`'s job.
    #[test]
    fn wiring_is_recognised_whatever_binary_the_command_names() {
        for cmd in [
            "$HOME/.local/bin/dira hook claude",
            "/opt/homebrew/bin/dira hook claude",
            "~/bin/dira hook claude",
            "\"C:/Program Files/dira/dira.exe\" hook claude",
            "dira hook claude",
        ] {
            let mut s = json!({});
            inject_constant_nested(&mut s, cmd, cmd, CLAUDE_EVENTS, "*");
            assert!(
                missing_hooks(&s, &claude_events(), "claude").is_empty(),
                "{cmd} should read as wired"
            );
        }
    }

    /// ...and it must not confuse one harness's hooks for another's.
    #[test]
    fn a_hook_for_another_harness_is_not_this_harness_wiring() {
        let mut s = json!({});
        inject_constant_nested(&mut s, "/bin/dira hook gemini", "x", CLAUDE_EVENTS, "*");
        assert_eq!(
            missing_hooks(&s, &claude_events(), "claude").len(),
            CLAUDE_EVENTS.len()
        );
        assert!(command_invokes_hook("/bin/dira hook gemini", "gemini"));
        // A command that merely starts the same way is not a hook entry.
        assert!(!command_invokes_hook(
            "/bin/dira hook claude --dry-run",
            "claude"
        ));
        assert!(!command_invokes_hook("/bin/dira status", "claude"));
    }

    /// The repo-committed portable wrappers (`dira cloud init`) must read as
    /// wired too — and with the same anchoring: suffix only, non-empty
    /// prefix, right harness.
    #[test]
    fn portable_wrapper_commands_read_as_wired() {
        for cmd in [
            "sh \"$CLAUDE_PROJECT_DIR\"/.dira/hook.sh claude",
            "sh \"$CLAUDE_PROJECT_DIR\"/.dira/bootstrap.sh claude",
            "sh .dira/hook.sh claude",
        ] {
            assert!(command_invokes_hook(cmd, "claude"), "{cmd}");
        }
        assert!(command_invokes_hook("sh .dira/hook.sh cursor", "cursor"));
        // Wrong harness, bare invocation, or trailing flags stay unwired.
        assert!(!command_invokes_hook("sh .dira/hook.sh cursor", "claude"));
        assert!(!command_invokes_hook("hook.sh claude", "claude"));
        assert!(!command_invokes_hook(
            "sh .dira/hook.sh claude --x",
            "claude"
        ));
    }

    /// The wrapper predicate is the strict subset of "invokes dira": the
    /// direct `dira hook <harness>` form is wired but is not a wrapper, so a
    /// caller that needs the distinction (merge-mode `dira init`, the yield
    /// check) gets it.
    #[test]
    fn portable_wrapper_predicate_excludes_the_direct_form() {
        assert!(command_is_portable_wrapper(
            "sh \"${CLAUDE_PROJECT_DIR:-.}\"/.dira/hook.sh claude",
            "claude"
        ));
        assert!(command_is_portable_wrapper(
            "sh .dira/bootstrap.sh cursor",
            "cursor"
        ));
        assert!(!command_is_portable_wrapper(
            "/bin/dira hook claude",
            "claude"
        ));
        assert!(!command_is_portable_wrapper("dira hook claude", "claude"));
        assert!(!command_is_portable_wrapper("hook.sh claude", "claude"));
        assert!(!command_is_portable_wrapper(
            "sh .dira/hook.sh claude",
            "cursor"
        ));
    }

    /// `dira init` in merge mode over a `cloud init`'d project settings file
    /// must add nothing: every event already reads as current because it is
    /// carried by the portable wrapper, not because it matches the direct
    /// `dira hook claude` form.
    #[test]
    fn merge_mode_treats_a_portable_wrapper_as_already_wired() {
        let mut s = json!({});
        for (event, _) in CLAUDE_EVENTS {
            let script = if *event == "SessionStart" {
                "bootstrap.sh"
            } else {
                "hook.sh"
            };
            s["hooks"][event] = json!([
                { "hooks": [ { "type": "command",
                    "command": format!("sh \"${{CLAUDE_PROJECT_DIR:-.}}\"/.dira/{script} claude") } ] }
            ]);
        }
        let command = "/Users/me/.local/bin/dira hook claude".to_string();
        let write = HookWrite {
            command_for: &|_| command.clone(),
            legacy_command: None,
            replace_dira: None,
            harness: "claude",
            timeout_for: None,
        };
        let changed = inject_nested_hooks(&mut s, CLAUDE_EVENTS, "*", &write);
        assert_eq!(changed, 0, "a portable wrapper must count as already wired");
        assert!(
            portable_wrapper_note(&s, "claude").is_some(),
            "the caller needs to know it was the wrapper, not a direct match"
        );
    }

    /// Replace mode (`cloud init`'s posture) does NOT take the merge-mode
    /// shortcut: a stale wrapper spelling (an old script name) must still be
    /// recognised as stale and replaced, not mistaken for current.
    #[test]
    fn replace_mode_does_not_treat_an_arbitrary_wrapper_spelling_as_current() {
        let mut s = json!({
            "hooks": {
                "Stop": [
                    { "hooks": [ { "type": "command",
                        "command": "sh .dira/hook.sh claude" } ] }
                ]
            }
        });
        let desired = "sh \"${CLAUDE_PROJECT_DIR:-.}\"/.dira/hook.sh claude".to_string();
        let write = HookWrite {
            command_for: &|_| desired.clone(),
            legacy_command: None,
            replace_dira: Some("claude"),
            harness: "claude",
            timeout_for: None,
        };
        let changed = inject_nested_hooks(&mut s, CLAUDE_EVENTS, "*", &write);
        assert!(
            changed > 0,
            "the differing wrapper spelling must be replaced"
        );
        let stop = s["hooks"]["Stop"].as_array().unwrap();
        let commands: Vec<&str> = stop
            .iter()
            .flat_map(|g| g["hooks"].as_array().unwrap())
            .filter_map(|e| e["command"].as_str())
            .collect();
        assert_eq!(commands, vec![desired.as_str()]);
    }

    /// No portable wrapper anywhere in the settings ⇒ no note, even when
    /// nothing was added (the ordinary already-wired-by-`dira-init`-itself
    /// case, which needs no extra words).
    #[test]
    fn portable_wrapper_note_is_none_without_a_wrapper() {
        let s = json!({
            "hooks": { "Stop": [ { "hooks": [ { "type": "command", "command": "dira hook claude" } ] } ] }
        });
        assert!(portable_wrapper_note(&s, "claude").is_none());
    }

    /// `HookWrite::timeout_for` embeds a `"timeout"` field beside `"command"`
    /// only for the events it names — SessionStart/sessionStart, in
    /// `cloud init`'s real use — and never for ordinary `dira init` writes
    /// (`timeout_for: None`, pinned by every other test in this file).
    #[test]
    fn timeout_for_embeds_the_field_only_for_named_events() {
        let mut s = json!({});
        let write = HookWrite {
            command_for: &|_| "dira hook claude".to_string(),
            legacy_command: None,
            replace_dira: None,
            harness: "claude",
            timeout_for: Some(&|event: &str| (event == "SessionStart").then_some(300)),
        };
        inject_nested_hooks(&mut s, CLAUDE_EVENTS, "*", &write);
        assert_eq!(
            s["hooks"]["SessionStart"][0]["hooks"][0]["timeout"].as_u64(),
            Some(300)
        );
        assert!(s["hooks"]["Stop"][0]["hooks"][0].get("timeout").is_none());

        let mut c = json!({});
        let cursor_write = HookWrite {
            command_for: &|_| "dira hook cursor".to_string(),
            legacy_command: None,
            replace_dira: None,
            harness: "cursor",
            timeout_for: Some(&|event: &str| (event == "sessionStart").then_some(300)),
        };
        inject_flat_hooks(&mut c, CURSOR_EVENTS, &cursor_write);
        assert_eq!(c["hooks"]["sessionStart"][0]["timeout"].as_u64(), Some(300));
        assert!(c["hooks"]["stop"][0].get("timeout").is_none());
    }

    /// Writer and reader both follow Claude Code's relocated user config:
    /// `CLAUDE_CONFIG_DIR` wins, else `~/.claude/settings.json`.
    #[test]
    fn claude_user_settings_path_honours_config_dir() {
        let home = Path::new("/home/u");
        assert_eq!(
            claude_user_settings_path_from(None, home),
            PathBuf::from("/home/u/.claude/settings.json")
        );
        assert_eq!(
            claude_user_settings_path_from(Some("/opt/cc"), home),
            PathBuf::from("/opt/cc/settings.json")
        );
    }

    /// Project scope before global, per harness — Claude Code's own precedence,
    /// so the first match is the entry that would actually run. The capture
    /// probe drives that entry, so the ordering is load-bearing, not cosmetic.
    #[test]
    fn harness_config_paths_put_project_scope_first() {
        let paths = harness_config_paths();
        let claude: Vec<&str> = paths
            .iter()
            .filter(|h| h.harness == "claude")
            .map(|h| h.scope)
            .collect();
        assert_eq!(claude.first(), Some(&"project"));
        assert!(
            claude.contains(&"global"),
            "global scope must be inspected too"
        );
        // Grok has no trusted project scope (see `run_grok`), so it is global only.
        assert!(paths
            .iter()
            .filter(|h| h.harness == "grok")
            .all(|h| h.scope == "global"));
        // Every entry carries the events its harness should have wired.
        assert!(paths.iter().all(|h| !h.events.is_empty()));
    }

    /// A pre-upgrade `init` wrote the unquoted form; it is still wired.
    #[test]
    fn legacy_unquoted_entries_are_recognised() {
        let mut s = json!({});
        inject_constant_nested(&mut s, LEGACY, LEGACY, CLAUDE_EVENTS, "*");
        assert!(missing_hooks(&s, &claude_events(), "claude").is_empty());
    }

    #[test]
    fn a_partially_wired_config_names_only_the_missing_events() {
        let mut s = json!({});
        inject_constant_nested(&mut s, CMD, LEGACY, &CLAUDE_EVENTS[..2], "*");
        let missing = missing_hooks(&s, &claude_events(), "claude");
        assert_eq!(missing.len(), CLAUDE_EVENTS.len() - 2);
        assert!(!missing.contains(&"SessionStart".to_string()));
        assert!(missing.contains(&"PostToolUse".to_string()));
    }

    /// A hand-edited config must read as "not wired", never blow up.
    #[test]
    fn malformed_settings_read_as_not_wired() {
        for s in [
            json!({}),
            json!({ "hooks": "nonsense" }),
            json!({ "hooks": { "SessionStart": 7 } }),
            json!({ "hooks": { "SessionStart": [ { "matcher": "*" } ] } }),
        ] {
            let missing = missing_hooks(&s, &claude_events(), "claude");
            assert_eq!(missing.len(), CLAUDE_EVENTS.len());
            assert!(dira_hook_commands(&s).is_empty());
        }
    }

    /// `dira_hook_commands` must surface entries pointing at a *different*
    /// binary — that is the moved/reinstalled-dira case, which the wired
    /// predicate is blind to by construction.
    #[test]
    fn hook_commands_surface_a_stale_binary_and_both_config_shapes() {
        let mut nested = json!({});
        inject_constant_nested(
            &mut nested,
            "/old/path/dira hook claude",
            "x",
            CLAUDE_EVENTS,
            "*",
        );
        assert_eq!(
            dira_hook_commands(&nested),
            vec!["/old/path/dira hook claude"]
        );

        let cursor_cmd = "\"/Users/John Doe/.local/bin/dira\" hook cursor";
        let mut cursor = json!({});
        inject_constant_flat(&mut cursor, cursor_cmd, cursor_cmd);
        assert_eq!(dira_hook_commands(&cursor), vec![cursor_cmd]);

        // A non-dira hook someone else installed is not ours to report on.
        let foreign =
            json!({ "hooks": { "Stop": [ { "hooks": [ { "command": "make lint" } ] } ] } });
        assert!(dira_hook_commands(&foreign).is_empty());
    }

    /// Before 2.1.101 one unknown event name cost the user their whole settings
    /// file, so those versions must never be given the newer events.
    #[test]
    fn a_claude_code_not_known_to_be_new_enough_goes_without_the_newer_events() {
        for old in ["2.1.100 (Claude Code)", "2.0.43 (Claude Code)", "1.0.9"] {
            assert!(rejects_unknown_events(old), "{old}");
        }
        for fine in ["2.1.101 (Claude Code)", "2.1.357 (Claude Code)", "3.0.0"] {
            assert!(!rejects_unknown_events(fine), "{fine}");
        }
        for unknown in ["", "claude: command not found", "2.1"] {
            assert!(rejects_unknown_events(unknown), "{unknown:?}");
        }
        let kept = CLAUDE_BASE_EVENTS;
        assert_eq!(kept.last(), Some(&("PostToolUse", true)));
    }

    #[cfg(unix)]
    #[test]
    fn a_claude_that_hangs_is_given_up_on() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let good = script("good", "echo '2.1.90 (Claude Code)'");
        assert_eq!(
            version_line(&good).as_deref(),
            Some("2.1.90 (Claude Code)\n")
        );
        let started = std::time::Instant::now();
        // It answers and exits, but what it started keeps its stdout open.
        let leaves_one = script("wrapper", "sleep 30 &\necho 2.1.357");
        assert_eq!(version_line(&leaves_one).as_deref(), Some("2.1.357\n"));
        assert_eq!(version_line(&script("stuck", "exec sleep 30")), None);
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }

    /// Re-running `dira init` over an 0.15 wiring adds the newer events, names
    /// them as missing until then, and leaves the rest as it was.
    #[test]
    fn an_existing_wiring_gains_only_the_newer_events() {
        let kept = CLAUDE_BASE_EVENTS;
        let mut s = json!({ "permissions": { "allow": ["Bash(ls)"] } });
        inject_constant_nested(&mut s, CMD, LEGACY, kept, "*");
        let before = s.clone();
        assert_eq!(
            missing_hooks(&s, &claude_events(), "claude"),
            [
                "PostToolUseFailure",
                "StopFailure",
                "SubagentStart",
                "PostCompact"
            ]
        );
        let added = inject_constant_nested(&mut s, CMD, LEGACY, CLAUDE_EVENTS, "*");
        assert_eq!(added, CLAUDE_EVENTS.len() - kept.len());
        assert_eq!(s["permissions"], before["permissions"]);
        for (event, _) in kept {
            assert_eq!(s["hooks"][event], before["hooks"][event], "{event}");
        }
        assert_eq!(s["hooks"]["PostToolUseFailure"][0]["matcher"], "*");
    }

    #[test]
    fn hook_command_exe_inverts_quote_if_needed() {
        assert_eq!(
            hook_command_exe(CMD).as_deref(),
            Some("/Users/John Doe/.local/bin/dira")
        );
        assert_eq!(
            hook_command_exe("/usr/local/bin/dira hook claude").as_deref(),
            Some("/usr/local/bin/dira")
        );
        assert_eq!(
            hook_command_exe("dira hook claude").as_deref(),
            Some("dira")
        );
        // Windows: `init` writes forward slashes (see `normalize_exe_path`).
        assert_eq!(
            hook_command_exe("\"C:/Program Files/dira/dira.exe\" hook claude").as_deref(),
            Some("C:/Program Files/dira/dira.exe")
        );
        assert!(hook_command_exe("").is_none());
        assert!(hook_command_exe("\"").is_none());
    }

    /// Round-trip through the real quoting helper, so a change to
    /// `quote_if_needed` cannot silently break the reader.
    #[test]
    fn quote_then_split_round_trips_for_paths_with_spaces() {
        for path in [
            "/tmp/dira",
            "/Users/John Doe/bin/dira",
            "C:/Program Files/dira.exe",
        ] {
            let command = format!("{} hook claude", quote_if_needed(path));
            assert_eq!(hook_command_exe(&command).as_deref(), Some(path));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injects_into_empty_settings() {
        let mut s = json!({});
        inject_constant_nested(
            &mut s,
            "dira hook claude",
            "dira hook claude",
            CLAUDE_EVENTS,
            "*",
        );
        assert!(s["hooks"]["UserPromptSubmit"].is_array());
        assert_eq!(s["hooks"]["PreToolUse"][0]["matcher"].as_str(), Some("*"));
    }

    #[test]
    fn is_idempotent() {
        let mut s = json!({});
        inject_constant_nested(
            &mut s,
            "dira hook claude",
            "dira hook claude",
            CLAUDE_EVENTS,
            "*",
        );
        inject_constant_nested(
            &mut s,
            "dira hook claude",
            "dira hook claude",
            CLAUDE_EVENTS,
            "*",
        );
        assert_eq!(s["hooks"]["UserPromptSubmit"].as_array().unwrap().len(), 1);
    }

    /// A pre-existing entry in the *legacy* (always-unquoted) form — as an
    /// earlier `dira init` would have written before quoting was added —
    /// must also be recognized as "already installed", so upgrading and
    /// re-running `init` doesn't duplicate the hook entry.
    #[test]
    fn is_idempotent_against_a_legacy_unquoted_entry() {
        let mut s = json!({
            "hooks": {
                "UserPromptSubmit": [
                    { "hooks": [ { "type": "command", "command": "/Users/John Doe/bin/dira hook claude" } ] }
                ]
            }
        });
        // The new quoted form differs from what's on disk...
        inject_constant_nested(
            &mut s,
            "\"/Users/John Doe/bin/dira\" hook claude",
            "/Users/John Doe/bin/dira hook claude",
            CLAUDE_EVENTS,
            "*",
        );
        // ...but matching the legacy form must still suppress the duplicate.
        assert_eq!(s["hooks"]["UserPromptSubmit"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn preserves_existing_keys_and_hooks() {
        let mut s = json!({
            "model": "claude-opus-4-8",
            "hooks": { "UserPromptSubmit": [ { "hooks": [ { "type": "command", "command": "other" } ] } ] }
        });
        inject_constant_nested(
            &mut s,
            "dira hook claude",
            "dira hook claude",
            CLAUDE_EVENTS,
            "*",
        );
        assert_eq!(s["model"].as_str(), Some("claude-opus-4-8"));
        // both the pre-existing and our hook are present.
        assert_eq!(s["hooks"]["UserPromptSubmit"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn gemini_injects_lifecycle_and_regex_matcher() {
        let mut s = json!({});
        inject_constant_nested(
            &mut s,
            "dira hook gemini",
            "dira hook gemini",
            GEMINI_EVENTS,
            ".*",
        );
        assert!(s["hooks"]["BeforeAgent"].is_array());
        assert!(s["hooks"]["AfterAgent"].is_array());
        assert_eq!(s["hooks"]["BeforeTool"][0]["matcher"].as_str(), Some(".*"));
    }

    #[test]
    fn cursor_injects_flat_command_entries() {
        let mut s = json!({});
        inject_constant_flat(&mut s, "dira hook cursor", "dira hook cursor");
        assert_eq!(s["version"].as_i64(), Some(1));
        assert_eq!(
            s["hooks"]["beforeSubmitPrompt"][0]["command"].as_str(),
            Some("dira hook cursor")
        );
        assert!(s["hooks"]["stop"].is_array());
    }

    #[test]
    fn cursor_is_idempotent_and_preserves_keys() {
        let mut s = json!({ "version": 1, "hooks": { "stop": [ { "command": "other" } ] } });
        inject_constant_flat(&mut s, "dira hook cursor", "dira hook cursor");
        inject_constant_flat(&mut s, "dira hook cursor", "dira hook cursor");
        // pre-existing + ours, ours added once.
        assert_eq!(s["hooks"]["stop"].as_array().unwrap().len(), 2);
    }

    /// Cursor's flat entry form must also recognize a pre-existing legacy
    /// (unquoted) command string as already installed.
    #[test]
    fn cursor_is_idempotent_against_a_legacy_unquoted_entry() {
        let mut s = json!({
            "version": 1,
            "hooks": { "stop": [ { "command": "/Users/John Doe/bin/dira hook cursor" } ] }
        });
        inject_constant_flat(
            &mut s,
            "\"/Users/John Doe/bin/dira\" hook cursor",
            "/Users/John Doe/bin/dira hook cursor",
        );
        assert_eq!(s["hooks"]["stop"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn quote_if_needed_quotes_paths_with_whitespace() {
        assert_eq!(
            quote_if_needed("/Users/John Doe/.local/bin/dira"),
            "\"/Users/John Doe/.local/bin/dira\""
        );
        assert_eq!(
            quote_if_needed("/Users/jane/.local/bin/dira"),
            "/Users/jane/.local/bin/dira"
        );
    }

    #[test]
    fn grok_injects_events_without_matcher() {
        let mut s = json!({});
        inject_constant_nested(&mut s, "dira hook grok", "dira hook grok", GROK_EVENTS, "*");
        assert_eq!(s["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
        assert!(s["hooks"]["PreToolUse"][0].get("matcher").is_none());
    }

    #[test]
    fn grok_inject_is_idempotent() {
        let mut s = json!({});
        inject_constant_nested(&mut s, "dira hook grok", "dira hook grok", GROK_EVENTS, "*");
        inject_constant_nested(&mut s, "dira hook grok", "dira hook grok", GROK_EVENTS, "*");
        assert_eq!(s["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
        assert_eq!(s["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
    }
}

#[cfg(test)]
mod apply_tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dira-init-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("settings.json")
    }

    fn wire(path: PathBuf, on_unparseable: OnUnparseable) -> Result<Wired> {
        let (command, legacy) = ("dira hook claude", "dira hook claude");
        apply_json_settings(path, false, on_unparseable, "Claude Code", command, |s| {
            inject_constant_nested(s, command, legacy, CLAUDE_EVENTS, "*")
        })
    }

    /// The count is what lets a caller say "wired it" vs "already wired"
    /// without re-reading the file — so a fresh file reports every event, and
    /// an immediate re-run reports none.
    #[test]
    fn events_added_counts_the_first_run_and_zero_on_re_run() {
        let path = tmp("count");
        let first = wire(path.clone(), OnUnparseable::Overwrite).unwrap();
        assert_eq!(first.events_added, CLAUDE_EVENTS.len());
        assert!(!first.already_wired());

        let second = wire(path, OnUnparseable::Overwrite).unwrap();
        assert_eq!(second.events_added, 0);
        assert!(
            second.already_wired(),
            "a second run must be reportable as a no-op"
        );
    }

    /// `Refuse` exists because `dira onboard` writes files the user never
    /// named. It must leave the bytes untouched — an error that still
    /// clobbered the file would be worse than the fallback it replaces.
    #[test]
    fn refuse_leaves_an_unparseable_file_byte_identical() {
        let path = tmp("refuse");
        let original = "{ this is not json";
        std::fs::write(&path, original).unwrap();

        let err = wire(path.clone(), OnUnparseable::Refuse).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("not valid JSON"), "got: {msg}");
        assert!(
            msg.contains(&path.display().to_string()),
            "the error must name the file: {msg}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    /// The historical `dira init` behaviour, pinned deliberately rather than
    /// left implicit: parse failure falls back to `{}` and the previous
    /// contents are lost.
    #[test]
    fn overwrite_discards_an_unparseable_file() {
        let path = tmp("overwrite");
        std::fs::write(&path, "{ this is not json").unwrap();

        let wired = wire(path.clone(), OnUnparseable::Overwrite).unwrap();
        assert_eq!(wired.events_added, CLAUDE_EVENTS.len());
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(after["hooks"]["SessionStart"].is_array());
    }

    /// `Kind` is what the two report wordings are derived from, so a wrong
    /// variant silently changes `dira init opencode`'s output. Pins both
    /// forms — the refactor that removed the per-instance `written`/
    /// `command_label` strings had no other guard.
    #[test]
    fn the_report_wording_follows_the_kind() {
        let hooks = Wired {
            label: "Claude Code",
            kind: Kind::Hooks,
            path: Some(PathBuf::from("/tmp/settings.json")),
            command: "dira hook claude".into(),
            events_added: 8,
            note: None,
        };
        let plugin = Wired {
            label: "OpenCode",
            kind: Kind::Plugin,
            ..hooks.clone()
        };
        assert_eq!(
            hooks.headline(),
            ("wired Claude Code hooks".to_string(), "hook command")
        );
        assert_eq!(
            plugin.headline(),
            ("wrote OpenCode forwarder plugin".to_string(), "posts to")
        );
    }

    /// A *valid* config is never discarded by either policy — the fallback
    /// only ever applies to unparseable bytes.
    #[test]
    fn existing_keys_survive_both_policies() {
        for policy in [OnUnparseable::Overwrite, OnUnparseable::Refuse] {
            let path = tmp("preserve");
            std::fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
            wire(path.clone(), policy).unwrap();
            let after: Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(after["theme"], "dark");
            assert!(after["hooks"]["SessionStart"].is_array());
        }
    }

    /// A missing file is never "current" — the first run of `dira init
    /// opencode` must write, not silently no-op.
    #[test]
    fn content_is_current_is_false_for_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dira.js");
        assert!(!content_is_current(&path, "// plugin body"));
    }

    /// The re-run case this fix exists for: identical content on disk is a
    /// real no-op, so `run_opencode`'s `events_added` can be `0` and
    /// `already_wired()` can finally be true for OpenCode.
    #[test]
    fn content_is_current_matches_identical_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dira.js");
        std::fs::write(&path, "// plugin body").unwrap();
        assert!(content_is_current(&path, "// plugin body"));
    }

    /// Any drift at all — a bearer rotation, a port change, an upgrade that
    /// changes the generated plugin — must still trigger a real rewrite.
    #[test]
    fn content_is_current_is_false_when_content_differs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dira.js");
        std::fs::write(&path, "// old plugin body").unwrap();
        assert!(!content_is_current(&path, "// new plugin body"));
    }
}
