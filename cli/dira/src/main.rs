//! `dira` — the thin CLI client. Talks to the resident `dirad` daemon over a
//! Unix domain socket; holds no state of its own.

mod analytics;
mod autostart;
mod browser;
mod client;
mod cloud_init;
mod config_cmd;
mod daemon;
mod device;
mod doctor;
mod duration;
mod format;
mod headless;
mod hook_health;
mod hook_yield;
mod init;
mod json_splice;
mod login;
mod loop_cmd;
mod onboard;
mod otel_cmd;
mod render;
mod repo_cmd;
mod session_titles;
mod skill;
mod stdio;
#[cfg(test)]
mod test_support;
mod theme;
mod tui;
mod update;
mod which;
mod zavet_adapters;
mod zavet_install;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
use dira_contract::analytics::AnalyticsCommand;
use dira_core::protocol::{MeetingAction, ReportScope, Request, Response, StopSelector};
use dira_core::Config;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Help styling — ANSI-16 only, deliberately: clap renders help before we can
/// probe `COLORTERM`, and theme.rs's own ANSI fallback maps Engaged→cyan and
/// Agent/Accent→magenta, so cyan literals + magenta headers ARE the sanctioned
/// degraded palette. clap (via anstream) auto-disables styling for non-TTY
/// output and honors NO_COLOR, so piped `--help` stays plain.
const HELP_STYLES: clap::builder::Styles = clap::builder::Styles::styled()
    .header(
        clap::builder::styling::AnsiColor::Magenta
            .on_default()
            .bold(),
    )
    .usage(
        clap::builder::styling::AnsiColor::Magenta
            .on_default()
            .bold(),
    )
    .literal(clap::builder::styling::AnsiColor::Cyan.on_default())
    .placeholder(clap::builder::styling::AnsiColor::BrightBlack.on_default());

/// `--version` output including the wire-schema version, so a bug report shows
/// which contract this build speaks without a second command. Returns
/// `&'static str` because clap's `Str` only accepts owned strings behind its
/// `string` feature; a process-lifetime `OnceLock` is the cheaper contract.
fn long_version() -> &'static str {
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        format!(
            "{}\nwire schema: {}",
            env!("CARGO_PKG_VERSION"),
            dira_contract::SCHEMA_VERSION
        )
    })
}

#[derive(Parser)]
#[command(
    name = "dira",
    version,
    long_version = long_version(),
    about = "AI-first time tracker — if you can clone it, you can bill it.",
    styles = HELP_STYLES,
    after_help = "\
Getting started:
  dira onboard          set this machine up end to end — start here
  dira status           today's summary — engaged, agent, compute, unbilled

Or step by step, if you'd rather do it yourself:
  dira init             wire Claude Code hooks (also: codex, gemini, cursor, opencode, grok)
  dira daemon install   run the tracker daemon as a login service
  dira login            link this device to the cloud for sync + billables
  dira zavet install    add the knowledge layer
  dira doctor           check whether capture is actually working

Run `dira help <command>` for details and examples of each command."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Set this machine up end to end: agents, daemon, cloud link, this repo.
    #[command(
        long_about = "\
One command from a fresh install to actually capturing. It looks at the machine,
shows one plan, asks once and applies it:

  harness    wire every coding agent it finds
  skill      teach those agents to use dira
  daemon     run dirad as a login service, so it survives reboots
  login      link this device in your browser (local capture works without)
  zavet      install the knowledge plugin and scaffold this repo's .zavet/
  repo       let cloud agents capture this repo too, like `dira repo add`
  otel       receive Claude Code's telemetry here, only with --otel
  knowledge  change the knowledge sync tier, only with --knowledge

Running it again changes only what is not right yet. A step that fails does not
stop or undo the others, and the summary says how to go on.",
        after_help = "\
Examples:
  dira onboard                     show the plan, ask, apply
  dira onboard --print             show the plan, change nothing
  dira onboard --yes               apply it without asking
  dira onboard --yes --json        one JSON object: the plan and each step
  dira onboard --harness claude --harness codex
                                   wire exactly these, skipping detection
  dira onboard --ci                for a runner: hooks, a daemon for this job, and a
                                   link with DIRA_RUNNER_TOKEN when it is set

Exit codes: 0 every step is done, skipped or was right already (or only the plan
was shown), 1 a step failed, 2 a flag is wrong."
    )]
    Onboard {
        /// Apply the plan without asking.
        #[arg(long)]
        yes: bool,
        /// Show the plan and change nothing.
        #[arg(long, visible_alias = "plan")]
        print: bool,
        /// One JSON object on stdout. Never asks: add --yes to apply.
        #[arg(long)]
        json: bool,
        /// For a runner with nobody at it: no prompt, browser, keychain, login
        /// service or change to the repo. Implies --yes.
        #[arg(long)]
        ci: bool,
        /// Don't register the daemon with this machine's service manager.
        #[arg(long)]
        no_service: bool,
        /// Don't link this device.
        #[arg(long)]
        no_login: bool,
        /// Don't install the dira skill for the agents found.
        #[arg(long)]
        no_skill: bool,
        /// Don't install zavet or scaffold this repo's knowledge layer.
        #[arg(long)]
        no_zavet: bool,
        /// Don't commit cloud-agent capture wiring (.dira/, project hook configs) into this repo.
        #[arg(long)]
        no_cloud: bool,
        /// Receive Claude Code's telemetry on this machine (see `dira otel`).
        #[arg(long)]
        otel: bool,
        /// Wire exactly this harness, bypassing detection. Repeatable.
        #[arg(long, value_name = "HARNESS")]
        harness: Vec<String>,
        /// Knowledge sync tier: off, metadata, or full. Left as it is without this.
        #[arg(long, value_name = "TIER")]
        knowledge: Option<String>,
    },
    /// Link this device to the cloud by approving it in the browser.
    #[command(
        long_about = "\
Opens the cloud's approval page and waits until you approve this device there.
Without a browser it prints the page and a code, which you can use on any
machine. Until a device is linked, capture still runs locally; nothing syncs.

It opens only a page on the cloud dira is set to (`dira config get cloud_url`).
For a machine with nobody at it, use `dira device link --runner-token`.",
        after_help = "\
Examples:
  dira login                 open the browser and wait
  dira login --no-browser    print the page and the code
  dira login --json          one JSON object a line: `waiting`, then `linked`,
                             `already_linked` or `failed` with an `error`

Exit codes: 0 linked, 1 not linked, 130 cancelled."
    )]
    Login {
        /// Print the page instead of opening it.
        #[arg(long)]
        no_browser: bool,
        /// One JSON object a line on stdout.
        #[arg(long)]
        json: bool,
        /// A name for this device in the cloud UI (default: the hostname).
        #[arg(long)]
        label: Option<String>,
    },
    /// Set up a repo so that work in it is captured everywhere.
    #[command(
        long_about = "\
`dira repo add` does for one repo what `dira onboard` does for the machine: it
tells the daemon about the repo and writes the files that let cloud agents
(Claude Code on the web, Cursor) capture work in it. Commit those files.",
        after_help = "\
Examples:
  dira repo add              the repo you are in
  dira repo add ~/src/api
  dira repo add --print      what it would do"
    )]
    Repo {
        #[command(subcommand)]
        action: RepoAction,
    },
    /// The dira skill, which teaches your coding agents to use dira.
    #[command(after_help = "\
Examples:
  dira skill install         write or update it
  dira skill remove          remove it, unless you changed it")]
    Skill {
        #[command(subcommand)]
        action: SkillAction,
    },
    /// Today's summary: engaged / agent / compute + the unbilled value.
    #[command(
        long_about = "\
Today's summary, mirroring the cloud dashboard:

  ● engaged   de-duplicated human time — the billable base
  ◆ agent     agent wall-clock across sessions (evidence, never billed)
  ◇ compute   tokens through the pipe + a local ~$ cost estimate

The footer (`10.4h billable → €1,064 unbilled, this week`) is priced by the
cloud's billing policy and appears once this device is linked (`dira device
link`) and the daemon has fetched it; the compute estimate is always local.
Piped output is plain (no color) and 80-column stable.",
        after_help = "\
Examples:
  dira status               the summary block
  dira status --detailed    + parallel lanes, active sessions, today's rollup
  dira status --json        the whole view as one JSON object, for scripts
  dira status | cat         plain, parseable output for scripts"
    )]
    Status {
        /// Also show the PARALLEL lanes, ACTIVE SESSIONS table, TODAY report,
        /// and the count of token turns captured outside a repo.
        #[arg(long, alias = "full")]
        detailed: bool,
        /// Emit the whole status view as JSON instead of the summary block —
        /// today's rollup included, so it still reports sessions that have
        /// already ended. This is the scriptable "what did dira capture"
        /// surface, and what the cloud-capture smoke test asserts on.
        #[arg(long)]
        json: bool,
    },
    /// Live auto-refreshing dashboard of the "Right Now" view (q/Esc to quit).
    #[command(
        alias = "top",
        long_about = "\
A full-screen live dashboard of the \"Right Now\" view: active sessions,
parallel lanes, today's rollup, compute, and the unbilled value. Timers
interpolate client-side between daemon polls, so seconds tick smoothly.
Quit with q, Esc, or Ctrl-C.",
        after_help = "\
Examples:
  dira watch                 refresh once a second
  dira watch --interval 250  smoother, chattier polling
  dira top                   same command, shorter to type"
    )]
    Watch {
        /// Refresh interval in milliseconds.
        #[arg(long, value_name = "MS", default_value_t = 1000)]
        interval: u64,
    },
    /// Open a manual session (meeting, manual testing, …). Several may run at once.
    #[command(
        long_about = "\
Open a manual session for work no agent harness observes — meetings, manual
testing, pairing, review calls. The session accrues engaged time until you
`dira stop` it. Several manual sessions may run at once; the accounting
de-duplicates overlapping human time, so parallel sessions never double-bill.
When --project is omitted, the project resolves from the current directory's
git repo.",
        after_help = "\
Examples:
  dira start --activity meeting --note \"sprint planning\"
  dira start --project github.com/acme/api --label deploy
  dira start --spec openspec:add-csv-import   attribute the time to a spec
  dira stop                  close it when you're done"
    )]
    Start {
        /// Repo/project to attribute the time to (default: resolved from cwd).
        #[arg(long, value_name = "REPO")]
        project: Option<String>,
        /// Operational tag, for selecting the session later (`dira stop --label`).
        #[arg(long, value_name = "TAG")]
        label: Option<String>,
        /// Activity classification, e.g. "meeting", "manual testing".
        #[arg(long, value_name = "KIND")]
        activity: Option<String>,
        /// Free-text description for the session.
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
        /// Spec the session works under, by slug (`openspec:add-csv-import`,
        /// `capture-pipeline`). Shown per spec in the cloud; the slug is all
        /// that is recorded.
        #[arg(long, value_name = "SLUG")]
        spec: Option<String>,
    },
    /// Stop a manual session: by handle, by --label, or --all. Bare = the only one open.
    #[command(
        long_about = "\
Stop one or more manual sessions. Selector precedence:

  1. a handle argument       stop that session (`dira stop k3v9`)
  2. --label <TAG>           stop every session carrying the label
  3. --all                   stop every open manual session
  4. bare `dira stop`        the single open session; errors if several are open",
        after_help = "\
Examples:
  dira stop                  the only open manual session
  dira stop k3v9             by handle (shown by `dira start` / `dira sessions`)
  dira stop --label deploy   everything tagged #deploy
  dira stop --all            close every open manual session"
    )]
    Stop {
        /// Session handle from `start` (e.g. `k3v9`).
        #[arg(value_name = "HANDLE")]
        handle: Option<String>,
        /// Stop every manual session carrying this label.
        #[arg(long, value_name = "TAG", conflicts_with = "handle")]
        label: Option<String>,
        /// Stop every open manual session.
        #[arg(long, conflicts_with_all = ["handle", "label"])]
        all: bool,
    },
    /// List active + recent sessions.
    #[command(after_help = "\
Examples:
  dira sessions              handles, projects, human/agent time, state
  dira sessions --json       the same rows as one JSON object, for scripts
  dira sessions --flat       one row per session, without grouping orchestration runs
  dira sessions --limit 10   only the 10 newest (a run counts as one)")]
    Sessions {
        /// Emit the session list as JSON instead of a table. Scriptable proof
        /// of what was captured (`jq '.sessions | length'`), and what CI
        /// asserts on.
        #[arg(long)]
        json: bool,
        /// List every session on its own row instead of grouping an
        /// orchestrator with the sessions it spawned.
        #[arg(long)]
        flat: bool,
        /// Show at most N sessions, newest first; a run counts as one, in the
        /// table and with `--json` alike.
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
    },
    /// Retroactive manual entry, e.g. `dira invoice 1h Meeting with Fol` (bare = minutes).
    #[command(
        alias = "invoice",
        long_about = "\
Record work after the fact — the invoice line you forgot to track live. The
duration comes first; any trailing words become the note (`--note` wins when
both are given).

Duration grammar: a bare integer is MINUTES (`dira log 45`); otherwise combine
h/m/s units — `1h30m`, `90m`, `2h`, `45s`.",
        after_help = "\
Examples:
  dira invoice 1h Meeting with Fol
  dira log 90 --project github.com/acme/api --activity \"code review\"
  dira log 2h30m --label onsite --note \"customer workshop\""
    )]
    Log {
        /// How long, e.g. `45` (minutes), `1h30m`, `90m`, `2h`.
        #[arg(value_name = "DURATION")]
        duration: String,
        /// Free-text comment — the trailing words after the duration.
        #[arg(value_name = "COMMENT")]
        comment: Vec<String>,
        /// Repo/project to attribute the time to (default: resolved from cwd).
        #[arg(long, value_name = "REPO")]
        project: Option<String>,
        /// Free-text description; overrides the trailing comment words.
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
        /// Activity classification, e.g. "meeting", "code review".
        #[arg(long, value_name = "KIND")]
        activity: Option<String>,
        /// Operational tag for the entry.
        #[arg(long, value_name = "TAG")]
        label: Option<String>,
    },
    /// Local report straight from the on-device store.
    #[command(
        long_about = "\
A per-project report computed from the on-device event log — no cloud, no
network. Scopes are mutually exclusive; the default is --today. History past
the raw-event retention window survives as daily rollups, so --all stays
accurate after compaction.",
        after_help = "\
Examples:
  dira report                today (default)
  dira report --week         the last 7 days
  dira report --all          everything on this device
  dira report --project github.com/acme/api
  dira report --week --json  the same report as one JSON object, for scripts"
    )]
    Report {
        /// Today only (the default).
        #[arg(long, group = "scope")]
        today: bool,
        /// The last 7 days.
        #[arg(long, group = "scope")]
        week: bool,
        /// Everything on this device.
        #[arg(long, group = "scope")]
        all: bool,
        /// Only this repo/project (any scope).
        #[arg(long, value_name = "REPO")]
        project: Option<String>,
        /// Emit the report as JSON instead of a table: full repo names, every
        /// line, for scripts.
        #[arg(long)]
        json: bool,
    },
    /// Wire a harness's hooks to report to the daemon (default: claude).
    #[command(
        long_about = "\
Wire an AI coding harness so its lifecycle hooks report to the daemon. Writes
the harness's settings file (or prints the snippet with --print). Run it once
per harness you use; `dira hook <harness>` is what the written hooks invoke.",
        after_help = "\
Examples:
  dira init                  Claude Code, current project
  dira init --global         Claude Code, all projects
  dira init codex --print    show what would be written, write nothing
  dira init opencode         also: gemini, cursor, grok"
    )]
    Init {
        /// Harness to wire: `claude` (default), `codex`, `gemini`, `cursor`, `opencode`, or `grok`.
        #[arg(value_name = "HARNESS")]
        harness: Option<String>,
        /// Write to the user-level settings instead of the project's.
        #[arg(long)]
        global: bool,
        /// Print the resulting settings/snippet without writing.
        #[arg(long)]
        print: bool,
    },
    /// Cloud agent runtimes: generate repo-committed capture wiring.
    #[command(
        long_about = "\
Tooling for cloud agent runtimes (Claude Code on the web, Cursor cloud
agents), where sessions run in ephemeral VMs and the repository is the only
delivery channel. `cloud init` writes portable, committable artifacts —
`.dira/hook.sh`, `.dira/bootstrap.sh`, and project hook configs invoking
them — so agent activity in those VMs is captured and attested like local
work. See docs/cloud-runtimes.md.",
        after_help = "\
Examples:
  dira cloud init                    wire claude + cursor for cloud runtimes
  dira cloud init --harness claude   just Claude Code
  dira cloud init --print            show everything, write nothing"
    )]
    Cloud {
        #[command(subcommand)]
        action: CloudAction,
    },
    /// Manage the resident daemon.
    #[command(
        long_about = "\
Control the resident `dirad` daemon — the single process that ingests hook
events, keeps the live registry, and syncs to the cloud. `install` registers
an OS service (launchd on macOS, systemd --user on Linux) so it survives
reboots; `start` is the ad-hoc alternative, tracked by a pidfile.",
        after_help = "\
Examples:
  dira daemon start          run it now
  dira daemon status         is it up?
  dira daemon install        start on login, restart on crash"
    )]
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Inspect the effective config or persist overrides to the XDG config.toml.
    #[command(
        long_about = "\
Inspect the effective configuration (defaults → config.toml → DIRA_* env) or
persist an override. Only user-tunable knobs are settable — transport and
identity values (socket path, db path, http port) are derived and read-only.",
        after_help = config_cmd::knobs_after_help()
    )]
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Link this device to the cloud, or show its link status.
    #[command(
        long_about = "\
Manage this device's cloud link. Linking claims a one-time code from the cloud
Connections page and binds this device's Ed25519 signing key to your account;
from then on the daemon signs and ships attestations, presence, and fetches
the billable summary `dira status` shows.",
        after_help = "\
Examples:
  dira device link --code ABCD-1234
  dira device status         linked? cloud URL? sync backlog?
  dira device rotate-key     new keypair, signed over by the old one
  dira device resync         re-send everything; dedup-safe on the cloud"
    )]
    Device {
        #[command(subcommand)]
        action: DeviceAction,
    },
    /// Hook shim: read a harness hook on stdin and forward it to the daemon.
    #[command(long_about = "\
The shim `dira init` wires into each harness: it reads one hook payload from
stdin, forwards it to the daemon, and always exits 0 — a tracker must never
break an agent loop, so failures (daemon down, bad JSON) are silently dropped.
Not intended for interactive use.")]
    Hook {
        /// Harness name, e.g. `claude`.
        #[arg(value_name = "HARNESS")]
        harness: String,
    },
    /// Wipe ALL local events + token usage for a fresh start (keeps the device link).
    #[command(
        long_about = "\
Delete every locally-stored event and token row — the full statistics history
on this device. The device identity, signing key, cloud link, and config are
kept. Asks for confirmation unless --yes. Does NOT touch anything already
synced to the cloud.",
        after_help = "\
Examples:
  dira nuke                  asks before deleting
  dira nuke --yes            no prompt (scripts)"
    )]
    Nuke {
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Print shell completions for the given shell.
    #[command(
        long_about = "\
Generate a completion script for your shell. Completions are derived from the
CLI definition itself, so they're always in sync with this binary — re-run
after upgrading dira to pick up new commands and flags.",
        after_help = "\
Install:
  bash        dira completions bash > ~/.local/share/bash-completion/completions/dira
  zsh         dira completions zsh > \"${fpath[1]}/_dira\"   # then restart or compinit
  fish        dira completions fish > ~/.config/fish/completions/dira.fish
  powershell  dira completions powershell | Out-String | Invoke-Expression
              # persist: add that line to $PROFILE
  elvish      dira completions elvish > ~/.config/elvish/lib/dira.elv
              # then `use dira` in rc.elv"
    )]
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Show the CLI and running-daemon versions (and flag any skew).
    #[command(after_help = "\
Examples:
  dira version               CLI + daemon build, wire schema, uptime — and a
                             warning when the CLI and daemon builds differ
  dira version --json        the same as one JSON object, for scripts")]
    Version {
        /// Emit one JSON object on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Diagnose whether capture is actually working.
    #[command(
        long_about = "\
Run every diagnostic dira has and say, in one place, whether agent activity is
actually being captured: daemon reachability (including a daemon that is
running and refusing you), hook wiring, the local store, and cloud sync.

Exit codes are a contract — 0 all clear, 1 at least one warning, 2 at least
one failure — so an install script can tell \"works, could be better\" from
\"capture is broken\".

Checks whose inputs can't be gathered report `skipped`, never a failure: one
dead daemon should produce one red line, not five.

doctor reports; it never repairs. Every remedy is a command you should run
knowingly.",
        after_help = "\
Examples:
  dira doctor                           the full report
  dira doctor --json                    one JSON object — for scripts and bug reports
  dira doctor --check daemon.reachable  just that check (repeatable)
  dira doctor --verbose                 also show skipped checks and their detail"
    )]
    Doctor {
        /// Machine-readable output: one JSON object on stdout, nothing else.
        #[arg(long)]
        json: bool,
        /// Run only these checks (repeatable).
        #[arg(long = "check", value_name = "ID")]
        checks: Vec<String>,
        /// Also show skipped checks and each check's structured detail.
        #[arg(long, short)]
        verbose: bool,
        /// Run the end-to-end capture probe: inject a synthetic hook through the
        /// command your harness config actually invokes, and verify a row lands.
        #[arg(long)]
        probe: bool,
    },
    /// Check a delivery-loop recipe (`.dira/loop.yml`).
    #[command(
        long_about = "\
A loop recipe writes your delivery loop down as data: its stages, the agent
lanes and model families that hold them, the gates before a stage or a merge,
the merge tiers, holdouts, round caps and kill switches.

`dira loop lint` parses the recipe, checks its references, and runs the loop
review checks (L1 to L15) that the recipe alone can decide. A check whose
inputs are not in the recipe is skipped, never failed. It reads; it never
edits. Exit codes match `dira doctor`: 0 all clear, 1 any warning, 2 any
failure.",
        after_help = "\
Examples:
  dira loop lint                        lint .dira/loop.yml in this directory
  dira loop lint examples/loops/dodi-factory.yml
  dira loop lint --json                 one JSON object, the doctor report shape
  dira loop lint --verbose              also show skipped checks and detail"
    )]
    Loop {
        #[command(subcommand)]
        action: LoopAction,
    },
    /// Update dira to the latest release (resolve, verify, atomic swap, restart).
    #[command(
        long_about = "\
Resolve the current (or a chosen) release, download the platform artifact,
verify its sha256 against the published checksum, and atomically swap both
`dira` and `dirad` in place. Restarts the daemon afterward unless
--no-restart is given or the daemon wasn't running to begin with.

`--check` only resolves — it never downloads and never touches a binary —
and exits 0 in every non-error case, including offline, so it's safe to run
speculatively (it also refreshes the cache behind the passive update
notice). `--version` allows downgrading to any published release, not only
upgrading to a newer one.

After a successful swap-and-restart, an already-installed zavet Claude Code
plugin is also refreshed (marketplace + plugin update, machine scope only —
never writes to a repo). Pass --no-zavet to skip that. This repo's committed
cloud wiring (.dira/), if it already exists, is also refreshed to the new
version through the freshly installed binary — pass --no-cloud to skip
that. Neither step ever creates artifacts a repo didn't already opt into.",
        after_help = "\
Examples:
  dira update --check               is a newer release available?
  dira update --check --json        the same as one JSON object, for scripts
  dira update                       update to the latest release, restart the daemon
  dira update --channel prerelease  opt into a prerelease build
  dira update --version 0.2.0       pin to (or downgrade to) an exact version
  dira update --no-restart          swap the binaries, leave the running daemon alone
  dira update --no-zavet            skip the post-update zavet plugin refresh
  dira update --no-cloud            skip the post-update cloud wiring refresh
  dira update --rollback            go back to the version the last update replaced

Updates also apply in the background: dirad checks every few hours and installs
a newer release on your channel. Turn that off with `dira config set update.auto
off` (or DIRA_DISABLE_AUTOUPDATE=1)."
    )]
    Update {
        /// Resolve only — report what's available, change nothing.
        #[arg(long)]
        check: bool,
        /// Update (or downgrade) to this exact version instead of the latest.
        #[arg(long, value_name = "VERSION")]
        version: Option<String>,
        /// Release channel to resolve against: stable (default) or prerelease.
        #[arg(long, value_name = "CHANNEL")]
        channel: Option<String>,
        /// Skip the dev-install guard (never bypasses signature or sha256 checks).
        #[arg(long)]
        force: bool,
        /// Swap the binaries but leave a running daemon on the old version.
        #[arg(long)]
        no_restart: bool,
        /// Install directory for the new binaries (default: alongside the running `dira`).
        #[arg(long, value_name = "DIR", env = "DIRA_BIN_DIR")]
        bin_dir: Option<PathBuf>,
        /// Do not refresh the zavet Claude Code plugin after updating dira.
        #[arg(long)]
        no_zavet: bool,
        /// Don't refresh this repo's committed cloud wiring after the update.
        #[arg(long)]
        no_cloud: bool,
        /// With --check: emit one JSON object on stdout instead of text.
        #[arg(long, requires = "check")]
        json: bool,
        /// Go back to the version the last update replaced, and skip the
        /// version you are leaving in background updates.
        #[arg(long, conflicts_with_all = ["check", "version", "channel"])]
        rollback: bool,
        /// Install a different major version without asking.
        #[arg(long)]
        allow_major: bool,
        /// Background mode, run by dirad: only acts on a newer release when
        /// auto-update is on.
        #[arg(long, hide = true)]
        auto: bool,
    },
    /// Zavet knowledge module: what the tracked time produced, and why.
    #[command(
        long_about = "\
Zavet is dira's knowledge sibling: repos that carry a .zavet/ directory (see
the zavet plugin, github.com/dodi-smart/dirahq-zavet) record decisions as
append-only markdown with guard globs, and commits carry Why:/Refs: trailers.
The daemon captures those alongside its ordinary git polling and correlates
them with sessions, so every decision has both recall and a time cost.
Activation: modules.zavet knob (auto = repos with .zavet/), overridable per
repo with enable/disable.

Recall reads the local index, not the files on disk, and ordinary capture only
sweeps recent commits the first time it sees a repo — so a fresh clone needs
one `dira zavet reindex` to pull in the history that predates it. `status`
reports when that gap exists.",
        after_help = "\
Examples:
  dira zavet status          is zavet active here? capture health
  dira zavet why D-0042      the decision — and what it cost
  dira zavet wiki            decisions + living specs, staleness badges
  dira zavet decisions       every captured decision in this repo
  dira zavet sync            capture committed records now, don't wait
  dira zavet reindex         index history older than the first sweep (per clone)
  dira zavet enable          force-on for this repo (beats the global knob)"
    )]
    Zavet {
        #[command(subcommand)]
        action: ZavetAction,
    },
    /// Claude Code's telemetry: receive it, compare it, forward it.
    #[command(
        long_about = "\
Claude Code can report every model request it makes, with real token counts and
cost. `dira otel on` sends that to the dira daemon on this machine. dira keeps
numbers, model and tool names and ids, and drops everything else before it is
stored: prompts, code, tool input, email and account ids.

It stays on this machine. The dira cloud never gets it. If you run your own
collector, dira can forward to it.",
        after_help = "\
Examples:
  dira otel on                  start; keeps an endpoint you already use
  dira otel status              is it arriving?
  dira otel compare             tokens and cost against the transcripts
  dira otel target add local --endpoint http://localhost:4318
  dira otel off                 stop, and restore your settings"
    )]
    Otel {
        #[command(subcommand)]
        action: otel_cmd::OtelCmd,
    },
    /// Bot-less meeting detection: what it sees, and suggestions to review.
    #[command(after_help = "\
dira reads which app holds your microphone, camera or speakers, never audio,
video, screen content, window titles or calendar entries. Turn it on with
`dira config set modules.meetings suggest` (confirm each) or `auto` (record
sure ones), then `dira daemon stop && dira daemon start`.

Examples:
  dira meetings                          live state, suggestions, last 7 days
  dira meetings confirm 01J...           count a suggestion as meeting time
  dira meetings dismiss 01J...           drop a suggestion
  dira meetings retract 01J...           withdraw a recorded meeting
  dira meetings assign 01J... github.com/acme/api")]
    Meetings {
        #[command(subcommand)]
        action: Option<MeetingsCmd>,
    },
}

#[derive(Subcommand)]
enum RepoAction {
    /// Register a repo and write its cloud agent wiring.
    Add {
        /// A directory in the repo (default: the current one).
        path: Option<PathBuf>,
        /// Show what would change, and change nothing.
        #[arg(long)]
        print: bool,
    },
}

#[derive(Subcommand)]
enum SkillAction {
    /// Write the skill, or update it to this version of dira.
    Install,
    /// Remove it. A copy you changed is kept.
    Remove,
}

#[derive(Subcommand)]
enum LoopAction {
    /// Parse, validate and review a loop recipe.
    Lint {
        /// The recipe file, or a directory holding `.dira/loop.yml`.
        /// Default: `.dira/loop.yml` in the working directory.
        path: Option<PathBuf>,
        /// Machine-readable output: one JSON object on stdout, nothing else.
        #[arg(long)]
        json: bool,
        /// Also show skipped checks and each finding's detail.
        #[arg(long, short)]
        verbose: bool,
    },
}

#[derive(Subcommand)]
enum MeetingsCmd {
    /// Count a suggestion (or keep a recorded meeting) as meeting time.
    Confirm { id: String },
    /// Drop a suggestion; it never counts.
    Dismiss { id: String },
    /// Withdraw a recorded meeting; it stops counting.
    Retract { id: String },
    /// File a meeting under a project (omit the project to clear it).
    Assign { id: String, project: Option<String> },
}

#[derive(Subcommand)]
enum ZavetAction {
    /// Activation + capture health for this repo.
    #[command(after_help = "\
Reports whether zavet is active and why, and how much has been captured.
Reports only; never writes. For which specific records are missing, and what
to run about each, see `dira zavet decisions`.

Examples:
  dira zavet status          this repo, resolved from cwd
  dira zavet status --project github.com/org/repo")]
    Status {
        /// Canonical repo (e.g. github.com/org/repo); default: resolve from cwd.
        #[arg(long)]
        project: Option<String>,
    },
    /// Answer "why?" — by decision id or plain question — with what it cost.
    #[command(after_help = "\
Examples:
  dira zavet why D-0042      one decision: record, guards, commits, time cost
  dira zavet why capture-pipeline
                             a living spec by slug: document, staleness, cost
  dira zavet why polling instead of a filesystem watcher
                             free text — searches decisions AND specs;
                             a confident match answers, several list matches
  dira zavet why D-0042 --project github.com/org/repo")]
    Why {
        /// A decision id (D-0042), a spec slug, or a plain-language question.
        #[arg(value_name = "QUESTION", required = true, num_args = 1..)]
        query: Vec<String>,
        #[arg(long)]
        project: Option<String>,
    },
    /// Browse the knowledge base: overview, or search a topic.
    #[command(after_help = "\
Examples:
  dira zavet wiki            decisions, living specs (staleness + confidence),
                             recent knowledge
  dira zavet wiki polling    ranked matches with excerpts")]
    Wiki {
        /// Optional topic to search for.
        #[arg(value_name = "TOPIC", num_args = 0..)]
        topic: Vec<String>,
        #[arg(long)]
        project: Option<String>,
        /// One JSON object instead of the rendered view.
        #[arg(long)]
        json: bool,
    },
    /// List the spec-framework units captured as living specs.
    #[command(after_help = "\
OpenSpec, Spec Kit, BMAD and superpowers units appear here as `<kind>:<id>`,
with the framework's own lifecycle state, task progress, and the paths that
`Spec:` trailers have tied to them (\"none yet\" until a commit cites one).
Reads dira's index; nothing is run in your repo. Declare a framework with
`dira onboard`, or `/zavet:spec-adopt` in Claude Code.

Examples:
  dira zavet specs           this repo, resolved from cwd
  dira zavet specs --json    the same, machine-readable
  dira zavet why openspec:add-csv-import
                             one unit: record, commits, time cost")]
    Specs {
        /// Canonical repo (e.g. github.com/org/repo); default: resolve from cwd.
        #[arg(long)]
        project: Option<String>,
        /// One JSON object instead of the rendered table.
        #[arg(long)]
        json: bool,
    },
    /// Capture this repo's knowledge now, without waiting for the daemon.
    #[command(after_help = "\
Captures COMMITTED records only — the sweep reads git objects, not your working
tree. A record written but not committed is reported, never captured.

Use it when you just committed a decision and do not want to wait for the
daemon's next sweep (30s, or ~5min while idle), or when a repo has never been
swept at all — the daemon only visits repos it has seen a session in, and that
set is empty after a restart. Running this once registers the repo.")]
    Sync {
        #[arg(long)]
        project: Option<String>,
    },
    /// List the captured decisions for this repo.
    #[command(after_help = "\
Records are grouped by what the working tree says about them:

  ACTIVE / SUPERSEDED  the record's file is on the checked-out branch
  OFF BRANCH           captured, but its file is not in this tree — it was
                       recorded on another branch. Never deleted: decision ids
                       are minted repo-wide, so the row has to stay.
  UNCAPTURED           the file is on disk but dira has not captured it. Capture
                       reads git, not the working tree, so an uncommitted record
                       is invisible until it is committed.

Presence needs a working directory to resolve; with --project from elsewhere the
groups collapse to a single list rather than guessing.")]
    Decisions {
        /// Canonical repo (e.g. github.com/org/repo); default: resolve from cwd.
        #[arg(long)]
        project: Option<String>,
        /// Spell out every guard glob under its decision.
        #[arg(long)]
        guards: bool,
        /// Only records whose file is on the checked-out branch.
        #[arg(long)]
        branch: bool,
        /// One JSON object instead of the rendered view.
        #[arg(long)]
        json: bool,
    },
    /// Force zavet ON for this repo (overrides the global modules.zavet knob).
    #[command(after_help = "\
Sets a per-repo override that beats the global `modules.zavet` knob, so a repo
with no .zavet/ directory still captures trailers. Persisted by the daemon,
not written into the repo. `reset` clears it.

Examples:
  dira zavet enable
  dira zavet enable --project github.com/org/repo")]
    Enable {
        /// Canonical repo (e.g. github.com/org/repo); default: resolve from cwd.
        #[arg(long)]
        project: Option<String>,
    },
    /// Force zavet OFF for this repo.
    #[command(after_help = "\
Sets a per-repo override that beats the global knob, so a repo carrying
.zavet/ is left alone. Existing captured knowledge is kept, not deleted —
`reset` restores the knob's own verdict.

Examples:
  dira zavet disable
  dira zavet disable --project github.com/org/repo")]
    Disable {
        /// Canonical repo (e.g. github.com/org/repo); default: resolve from cwd.
        #[arg(long)]
        project: Option<String>,
    },
    /// Clear the per-repo override (fall back to the global knob).
    #[command(after_help = "\
Removes whatever `enable`/`disable` set, returning this repo to the global
`modules.zavet` knob — which in `auto` means active iff the repo carries a
.zavet/ directory. Clears the override only; captured knowledge is untouched.

Examples:
  dira zavet reset
  dira zavet reset --project github.com/org/repo")]
    Reset {
        /// Canonical repo (e.g. github.com/org/repo); default: resolve from cwd.
        #[arg(long)]
        project: Option<String>,
    },
    /// Rebuild this repo's knowledge index from git history.
    #[command(after_help = "\
Normal capture only sweeps the most recent commits the first time it sees a
repo, so a fresh clone can hold every decision on disk and almost none in the
index — which is what `why`, `wiki` and `decisions` read. Run this once after
cloning a repo that already carries a `.zavet/` history.

Safe to repeat: records whose content is unchanged are skipped, so a second
run writes nothing.

Examples:
  dira zavet reindex         full .zavet/ history; recent commit trailers")]
    Reindex {
        /// Scan commit trailers across all history instead of the recent
        /// window. Slower: unlike decisions and specs, trailers are not
        /// confined to `.zavet/`, so this walks every commit.
        #[arg(long)]
        all_trailers: bool,
    },
    /// Emit shim: read one guard-event JSON on stdin and forward it to the
    /// daemon (fire-and-forget; always exits 0). Wired by the zavet plugin.
    Emit,
    /// Install (or update) the zavet Claude Code plugin.
    #[command(
        long_about = "\
Installs the zavet Claude Code plugin by shelling out to the `claude` CLI —
never by hand-editing its config: `claude plugin marketplace add
dodi-smart/dirahq-zavet`, then `claude plugin install zavet@dirahq --scope
<scope>`. Detects the current state first (`claude plugin list --json`,
falling back to Claude Code's own installed_plugins.json) so a repeat run
is a clean no-op instead of a duplicate install. Reports the installed
version, scope, install path, and an advisory skew line comparing this dira
build against the plugin's declared minimum — advisory only, never a hard
error, since each product works fully without the other.

Also refreshes this repo's cross-harness adapters (AGENTS.md, .grok/, the
vendored .zavet/bin/zavet copy, git hooks scaffolding) as a best-effort
tail step — but ONLY when cwd resolves to a git toplevel carrying `.zavet/`
AND the installed zavet reports `adapters --check` as stale AND that zavet
is 1.3.0 or newer (older builds have no `adapters` subcommand at all).
`--no-adapters` skips this even when it would otherwise apply. Git hooks are
never installed by dira — `core.hooksPath` is reported, not touched.",
        after_help = "\
Examples:
  dira zavet install                 install at user scope (the default)
  dira zavet install --scope project
  dira zavet install --update        already installed: refresh it
  dira zavet install --dry-run       print the exact `claude` invocations only
  dira zavet install --update --no-adapters
                                      refresh the plugin but skip this repo's adapters"
    )]
    Install {
        /// Installation scope passed to `claude plugin install` (default: user).
        #[arg(long, default_value = "user", value_name = "SCOPE")]
        scope: String,
        /// Already installed: refresh the marketplace + plugin instead of a no-op.
        #[arg(long)]
        update: bool,
        /// Print the exact `claude` invocations without running them.
        #[arg(long)]
        dry_run: bool,
        /// Do not refresh this repo's zavet adapters, even when they are stale.
        #[arg(long)]
        no_adapters: bool,
    },
}

#[derive(Subcommand)]
enum CloudAction {
    /// Generate portable, repo-committed hook wiring + bootstrap scripts.
    #[command(after_help = "\
Writes .dira/hook.sh (portable forwarder), .dira/bootstrap.sh (installs the
pinned dira release in a cloud VM, starts the daemon, claims a runner-token
device, forwards the SessionStart event), and merges portable commands into
the project's .claude/settings.json / .cursor/hooks.json — replacing any
machine-specific entries `dira init` left there. Commit the result.

Idempotent: re-running only rewrites what drifted.")]
    Init {
        /// Cloud harnesses to wire (default: all). Repeatable or
        /// comma-separated: claude, cursor.
        #[arg(long, value_name = "HARNESS", value_delimiter = ',')]
        harness: Vec<String>,
        /// Print everything without writing any file.
        #[arg(long)]
        print: bool,
        /// Skip fetching release digests; bootstrap.sh verifies against the
        /// release's own .sha256 asset at install time instead.
        #[arg(long)]
        no_pin: bool,
    },
    /// Refresh this repo's committed cloud wiring (.dira/ pin + hook.sh) to this dira's version.
    #[command(after_help = "\
Refresh this repo's committed cloud wiring (.dira/ pin + hook.sh) to this
dira's version. Never creates it — run `dira cloud init`/`dira onboard` for
that — and never lowers a newer pin.

Run automatically after a successful `dira update` (DIRASH-0038); run it by
hand any time to catch a repo up without waiting for the next update.")]
    Refresh {
        /// Internal: set by `dira update`'s post-swap step. Quieter on the
        /// already-current / never-wired paths, and lists other repos this
        /// machine has seen that still pin an older dira.
        #[arg(long)]
        after_update: bool,
    },
}

#[derive(Subcommand)]
enum DeviceAction {
    /// Claim a link code and bind this device to the cloud.
    #[command(
        long_about = "\
Claim a one-time link code from the cloud's Connections page and bind this
device to your workspace. The cloud assigns the device identity — it is never
chosen here — and this device's Ed25519 public key is registered with it, so
every later batch is signed and attributable. Until a device is linked,
capture still runs locally; nothing syncs.",
        after_help = "\
Examples:
  dira device link           prompts for the code
  dira device link --code ABC123 --label \"work laptop\"
  dira device link --runner-token TOKEN
                             non-interactive claim for headless runtimes
                             (also read from DIRA_RUNNER_TOKEN)"
    )]
    Link {
        /// The one-time code from the cloud Connections page (prompted if omitted).
        #[arg(long)]
        code: Option<String>,
        /// A name for this device in the cloud UI (defaults to the hostname;
        /// runner claims default to cloud:<runtime>:<session>).
        #[arg(long)]
        label: Option<String>,
        /// Claim non-interactively with a revocable runner token minted on the
        /// cloud Connections page — for headless runtimes (cloud agent VMs,
        /// CI). Never prompts.
        #[arg(long, env = crate::device::ENV_RUNNER_TOKEN, hide_env_values = true)]
        runner_token: Option<String>,
    },
    /// Show whether this device is linked, the cloud URL, and the sync backlog.
    #[command(after_help = "\
Reports the link state, the cloud this device talks to, and how many captured
events (and token-usage rows) are still waiting to be sent. A growing backlog
with a linked device usually means the daemon can't reach the cloud —
`dira doctor` diagnoses it.

Examples:
  dira device status         linked? cloud URL? sync backlog?
  dira device status --json  the same as one JSON object, for scripts")]
    Status {
        /// Emit one JSON object on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Rotate this device's signing key (new keypair, signed by the old key).
    #[command(long_about = "\
Generate a new signing keypair and register it with the cloud, authenticated
by the key it replaces. Crash-safe and resumable: the new key is persisted as
pending before any network call, and the swap itself is a single atomic
compare-and-set cloud-side, so at every instant exactly one of the two keys is
live. Interrupting this is safe — re-run it and it resumes rather than
generating a second key.

Rotation does not change the device identity, and it never invalidates work
already synced.")]
    RotateKey,
    /// Locally unlink this device (clears the device id; keeps the signing key).
    #[command(after_help = "\
Clears the cloud device id locally so nothing syncs. Local capture continues
and the signing key is kept, so re-linking later reuses the same key. Warns
and asks first when events are still awaiting sync — those will not be sent.

This is a LOCAL action: it does not revoke the device cloud-side.

Examples:
  dira device unlink
  dira device unlink --yes   no prompt, even with an unsynced backlog")]
    Unlink {
        /// Skip the confirmation prompt even when events are unsynced.
        #[arg(long)]
        yes: bool,
    },
    /// Rewind the sync cursor and re-send events to the cloud (manual recovery).
    /// Safe — the cloud dedups, so a re-send never double-counts.
    #[command(after_help = "\
Manual recovery for a cloud that is missing work this device already sent.
Rewinding re-sends; it never double-counts, because the cloud dedups on event
id. Rewinding to the beginning can mean a long drain, which the daemon paces.

Examples:
  dira device resync         re-send everything from the beginning
  dira device resync --from 01J8XK…
                             re-send only from that event id onward")]
    Resync {
        /// Rewind to this event id instead of the beginning (full re-send default).
        #[arg(long)]
        from: Option<String>,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print the effective resolved config, or just one key.
    #[command(after_help = "\
Examples:
  dira config get            every resolved key (defaults + file + env)
  dira config get idle_seconds")]
    Get {
        /// A single config key (e.g. `idle_seconds`); omit to print all.
        #[arg(value_name = "KEY")]
        key: Option<String>,
    },
    /// Persist a key to the XDG config.toml (created if absent; comments kept).
    #[command(after_help = config_cmd::knobs_after_help())]
    Set {
        /// The config key, e.g. `cloud_url` or `idle_seconds`.
        #[arg(value_name = "KEY")]
        key: String,
        /// The new value.
        #[arg(value_name = "VALUE")]
        value: String,
    },
    /// Print the path of the config.toml `set` writes to.
    #[command(after_help = "\
Prints the one file `dira config set` writes. It is the file's path, not the
effective configuration — env vars and defaults also feed `get`, and the file
need not exist yet.")]
    Path,
}

#[derive(Subcommand)]
enum DaemonAction {
    /// Start the daemon (spawns dirad, tracked by a pidfile).
    #[command(after_help = "\
The ad-hoc alternative to `install`: runs until stopped or the machine
reboots. Starting a second daemon is refused — the control socket is the
single-instance guard.")]
    Start,
    /// Stop the daemon.
    #[command(after_help = "\
Stops the daemon this machine's pidfile points at — i.e. one started by
`dira daemon start`. With no pidfile it says so and does nothing, which is the
case for a service-managed daemon: stop that with `uninstall`, or through
launchd/systemd directly.")]
    Stop,
    /// Show whether the daemon is up (exit 0 if any daemon is running — even
    /// a pre-upgrade one; 1 if none).
    #[command(after_help = "\
Exit 0 if any daemon answers, 1 if none does — in both modes. A daemon
running under a different user or an elevated token can refuse this
connection and still be reported as down — `dira doctor` is what
distinguishes those (`--json` reports it as \"state\": \"denied\").

Examples:
  dira daemon status         up? which socket? who supervises it?
  dira daemon status --json  the same as one JSON object, for scripts")]
    Status {
        /// Emit one JSON object on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Install an OS service (launchd/systemd-user/scheduled task) so it survives reboots.
    #[command(long_about = "\
Register the daemon with this machine's own service manager — launchd on
macOS, systemd --user on Linux, a scheduled task on Windows — so it starts on
login and restarts if it crashes. This is the recommended way to run dirad;
`start` is the ad-hoc alternative that dies with the session.

Stop a bare `start`ed daemon (`dira daemon stop`) before installing: the
control socket is a single-instance guard, so the service copy cannot bind
while it holds the socket.")]
    Install,
    /// Remove the OS service `install` set up (binaries and data are untouched).
    #[command(after_help = "\
Deregisters the service so the daemon no longer starts on login. It does not
stop a bare `start`ed daemon — that is `stop`'s job. Nothing is deleted: the
dira binaries, the config, and every captured event stay exactly where they
are (`dira nuke` is what clears data).")]
    Uninstall,
    /// Restart the daemon, however it's currently supervised.
    #[command(
        long_about = "\
Restart the daemon, working out how it's currently supervised (launchd,
systemd --user, or a bare pidfile-tracked process) and restarting it the
way that supervisor expects, then waiting for it to answer again and
reporting the version that comes back up. A daemon that wasn't running is
a no-op, not an error; a service-managed restart that fails prints the
exact manual command to run instead of pretending it succeeded.",
        after_help = "\
Examples:
  dira daemon restart        works for launchd, systemd --user, or a bare process"
    )]
    Restart,
}

/// Name the real cause when the resident daemon predates this `dira`, or
/// `None` for an ordinary error.
///
/// Both binaries ship from one workspace, so the fix is always the same —
/// restart the daemon. The predicate lives in `client` because
/// `dira doctor --probe` answers the same question about `CaptureProbe`, and
/// two copies of it had already drifted on what counts as skew.
fn daemon_skew_hint(message: &str) -> Option<String> {
    client::is_daemon_too_old(message).then(|| {
        format!(
            "this dira is newer than the running daemon, which does not know this command yet\n  \
             restart it with `dira daemon restart` (or `dira update`) so both sides speak the same protocol\n  \
             daemon said: {message}"
        )
    })
}

/// Whether a `dira zavet status` invocation is about the directory the process
/// is standing in, and so may carry the repo-scoped adapter/githook lines.
///
/// `--project <name>` names a REMOTE project with no relationship to cwd, so
/// reporting this checkout's adapter staleness under it would be a plain lie.
/// Pure, so the suppression rule is pinned by a test rather than by reading the
/// dispatch site.
fn meeting_action(id: String, action: MeetingAction, project: Option<String>) -> Request {
    Request::MeetingAction {
        id,
        action,
        project,
    }
}

fn zavet_status_is_cwd_scoped(command: &Command) -> bool {
    matches!(
        command,
        Command::Zavet {
            action: ZavetAction::Status { project: None }
        }
    )
}

/// A command that has said what it had to say and wants this exit code.
#[derive(Debug)]
pub(crate) struct Exit {
    code: i32,
    /// It did its job; the code is the answer (`dira doctor` found something).
    worked: bool,
}

impl Exit {
    pub(crate) fn answer(code: i32) -> Result<()> {
        match code {
            0 => Ok(()),
            code => Err(Self { code, worked: true }.into()),
        }
    }

    pub(crate) fn failed(code: i32) -> Self {
        Self {
            code,
            worked: false,
        }
    }
}

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exit code {}", self.code)
    }
}

impl std::error::Error for Exit {}

/// What the anonymous analytics call this command, or `None` when it is never
/// counted: a program runs it, or it changes nothing and only prints a plan.
fn counted(command: &Command) -> Option<AnalyticsCommand> {
    use AnalyticsCommand as A;
    Some(match command {
        Command::Hook { .. } | Command::Completions { .. } => return None,
        // `--print` leaves the machine as it was, and a runner is not a person.
        Command::Onboard { print: true, .. } | Command::Onboard { ci: true, .. } => return None,
        Command::Zavet {
            action: ZavetAction::Emit,
        } => return None,
        Command::Otel {
            action: otel_cmd::OtelCmd::Headers,
        } => return None,
        Command::Update { auto: true, .. } => return None,
        Command::Onboard { .. } => A::Onboard,
        Command::Login { .. } => A::Login,
        Command::Repo {
            action: RepoAction::Add { .. },
        } => A::RepoAdd,
        Command::Skill { .. } => A::Skill,
        Command::Status { .. } => A::Status,
        Command::Watch { .. } => A::Watch,
        Command::Start { .. } => A::Start,
        Command::Stop { .. } => A::Stop,
        Command::Sessions { .. } => A::Sessions,
        Command::Log { .. } => A::Log,
        Command::Report { .. } => A::Report,
        Command::Init { .. } => A::Init,
        Command::Cloud {
            action: CloudAction::Init { .. },
        } => A::CloudInit,
        Command::Cloud {
            action: CloudAction::Refresh { .. },
        } => A::CloudRefresh,
        Command::Daemon { .. } => A::Daemon,
        Command::Config { .. } => A::Config,
        Command::Device { action } => match action {
            DeviceAction::Link { .. } => A::DeviceLink,
            DeviceAction::Status { .. } => A::DeviceStatus,
            DeviceAction::RotateKey => A::DeviceRotateKey,
            DeviceAction::Unlink { .. } => A::DeviceUnlink,
            DeviceAction::Resync { .. } => A::DeviceResync,
        },
        Command::Nuke { .. } => A::Nuke,
        Command::Version { .. } => A::Version,
        Command::Doctor { .. } => A::Doctor,
        Command::Loop { .. } => A::LoopLint,
        Command::Update { .. } => A::Update,
        Command::Zavet { .. } => A::Zavet,
        Command::Otel { .. } => A::Otel,
        Command::Meetings { .. } => A::Meetings,
    })
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let started = std::time::Instant::now();
    // Before anything can spawn: no child may inherit our own stdout pipe
    // (see `dira_core::process::disinherit_std_handles`).
    dira_core::process::disinherit_std_handles();
    // Before anything prints: legacy Windows consoles need to be told to
    // interpret ANSI escapes, or every painted line leaks its SGR bytes.
    theme::enable_ansi();
    let cli = Cli::parse();
    let command = counted(&cli.command);
    let (code, worked) = match run(cli).await {
        Ok(()) => (0, true),
        Err(e) => match e.downcast_ref::<Exit>() {
            Some(exit) => (exit.code, exit.worked),
            None => {
                eprintln!("Error: {e:?}");
                (1, false)
            }
        },
    };
    analytics::finish(command, started, worked).await;
    std::process::ExitCode::from(code as u8)
}

async fn run(cli: Cli) -> Result<()> {
    // A recipe lint reads one file. It needs no config, daemon or store, so a
    // broken config.toml must not stop it.
    if let Command::Loop {
        action:
            LoopAction::Lint {
                path,
                json,
                verbose,
            },
    } = &cli.command
    {
        return Exit::answer(loop_cmd::run(path.as_deref(), *json, *verbose));
    }
    let config = Config::load().map_err(|e| anyhow::anyhow!("config: {e}"))?;
    let cwd = std::env::current_dir()
        .ok()
        .map(|p| p.display().to_string());

    // Commands handled entirely client-side.
    match &cli.command {
        Command::Onboard {
            yes,
            print,
            json,
            ci,
            no_service,
            no_login,
            no_skill,
            no_zavet,
            no_cloud,
            otel,
            harness,
            knowledge,
        } => {
            // Resolve harness aliases up front so a typo fails before any
            // step runs, rather than five steps in.
            let mut ids = Vec::new();
            for h in harness {
                // Validated against what `init::wire` can actually wire, not
                // against the alias table — the latter also resolves
                // `generic`, which has no config to write, so accepting it
                // here would defer the failure to step 2 of a run that has
                // already changed the machine.
                match dira_sources::canonical_harness_id(h).filter(|id| init::is_wirable(id)) {
                    Some(id) => ids.push(id.to_string()),
                    None => anyhow::bail!(
                        "unknown harness '{h}' (expected: {})",
                        init::WIRABLE.join(", ")
                    ),
                }
            }
            let knowledge = knowledge
                .as_deref()
                .map(onboard::parse_knowledge)
                .transpose()?;
            return onboard::run(
                &config,
                onboard::Options {
                    yes: *yes,
                    print: *print,
                    json: *json,
                    ci: *ci,
                    no_service: *no_service,
                    no_login: *no_login,
                    no_skill: *no_skill,
                    no_zavet: *no_zavet,
                    no_cloud: *no_cloud,
                    otel: *otel,
                    harness: ids,
                    knowledge,
                    runner_token: dira_core::env::non_blank(device::ENV_RUNNER_TOKEN),
                    person: false,
                },
            )
            .await;
        }
        Command::Login {
            no_browser,
            json,
            label,
        } => {
            let opts = login::Options {
                label: label.clone(),
                ..Default::default()
            };
            return login::run(&config, *json, *no_browser, opts).await;
        }
        Command::Repo {
            action: RepoAction::Add { path, print },
        } => return repo_cmd::add(&config, path.as_deref(), *print).await,
        Command::Skill { action } => {
            return match action {
                SkillAction::Install => skill::install_cmd(),
                SkillAction::Remove => skill::remove_cmd(),
            };
        }
        Command::Init {
            harness,
            global,
            print,
        } => {
            let id = harness.as_deref().unwrap_or("claude");
            // Alias spelling lives in the sources crate so it can't drift from
            // what the hook dispatch accepts.
            //
            // `Overwrite` preserves this command's long-standing behaviour on
            // an unparseable config: the user named this exact file, so
            // starting from `{}` is a defensible (if blunt) answer. `dira
            // onboard` passes `Refuse` instead — it touches files nobody
            // named.
            let canonical = dira_sources::canonical_harness_id(id).unwrap_or(id);
            let wired = init::wire(
                canonical,
                &config,
                *global,
                *print,
                init::OnUnparseable::Overwrite,
            )
            .await;
            // Printing moved out of `init` so `dira onboard` can wire several
            // harnesses and report once; `dira init`'s own output is unchanged.
            return wired.map(|w| w.print());
        }
        Command::Cloud { action } => {
            return match action {
                CloudAction::Init {
                    harness,
                    print,
                    no_pin,
                } => cloud_init::run(harness, *print, *no_pin).await,
                CloudAction::Refresh { after_update } => {
                    cloud_init::run_refresh(&config, *after_update).await
                }
            };
        }
        Command::Watch { interval } => {
            dira_core::Store::check_compatible(&config.db_path)?;
            return tui::run(&config, std::time::Duration::from_millis(*interval)).await;
        }
        // Dispatched before `Config::load` above.
        Command::Loop { .. } => unreachable!(),
        Command::Completions { shell } => {
            let mut cmd = Cli::command();
            clap_complete::generate(*shell, &mut cmd, "dira", &mut std::io::stdout());
            return Ok(());
        }
        Command::Daemon { action } => {
            return match action {
                DaemonAction::Start => {
                    // Here and not in `daemon::start`: a restart that puts an
                    // older dira back must be able to start its daemon.
                    dira_core::Store::check_compatible(&config.db_path)?;
                    daemon::start(&config).await
                }
                DaemonAction::Stop => daemon::stop(&config).await,
                DaemonAction::Status { json } => {
                    // `--json`: stdout carries exactly one object. The
                    // breadcrumb is stderr (as with `dira status --json`); the
                    // update notice is skipped to keep that explicit.
                    let running = if *json {
                        daemon::status_json_print(&config).await?
                    } else {
                        let running = daemon::status(&config).await?;
                        print_supervision(&config).await;
                        running
                    };
                    daemon::warn_refused_store(&config);
                    hook_health::maybe_warn();
                    if !*json {
                        update::notice::maybe_print(&config);
                    }
                    Exit::answer(i32::from(!running))
                }
                DaemonAction::Install => {
                    daemon::install(&config).await?;
                    daemon::warn_refused_store(&config);
                    Ok(())
                }
                DaemonAction::Uninstall => daemon::uninstall(&config).await,
                DaemonAction::Restart => {
                    daemon::restart(&config).await?;
                    daemon::warn_refused_store(&config);
                    Ok(())
                }
            };
        }
        Command::Config { action } => {
            return match action {
                ConfigAction::Get { key } => config_cmd::get(&config, key.as_deref()),
                ConfigAction::Set { key, value } => config_cmd::set(&config, key, value),
                ConfigAction::Path => config_cmd::path(),
            };
        }
        Command::Hook { harness } => {
            let probe = hook_probe_mode();
            let outcome = forward_hook(&config, harness, probe).await;
            // The harness contract is unchanged: a hook always exits 0 and
            // never writes stdout. Probe mode is the one exception, and only a
            // process `dira doctor` spawned itself can be in it.
            if probe && outcome == HookOutcome::Failed {
                return Err(Exit::failed(HOOK_PROBE_FAILURE_EXIT).into());
            }
            return Ok(());
        }
        Command::Zavet {
            action: ZavetAction::Emit,
        } => return forward_zavet_event(&config).await,
        Command::Zavet {
            action:
                ZavetAction::Install {
                    scope,
                    update,
                    dry_run,
                    no_adapters,
                },
        } => {
            return zavet_install::install(zavet_install::InstallArgs {
                scope: scope.clone(),
                update: *update,
                dry_run: *dry_run,
                no_adapters: *no_adapters,
            });
        }
        Command::Nuke { yes } => return nuke(&config, *yes).await,
        Command::Otel { action } => return otel_cmd::run(&config, action).await,
        Command::Version { json } => {
            // `--json`: one object on stdout. The breadcrumb goes to stderr;
            // the update notice is skipped, as `dira doctor --json` does.
            if *json {
                daemon::version_json_print(&config).await?;
                hook_health::maybe_warn();
                return Ok(());
            }
            print_version(&config).await?;
            hook_health::maybe_warn();
            update::notice::maybe_print(&config);
            return Ok(());
        }
        Command::Doctor {
            json,
            checks,
            verbose,
            probe,
        } => {
            let code = doctor::run(
                &config,
                doctor::Args {
                    json: *json,
                    verbose: *verbose,
                    probe: *probe,
                    only: checks.clone(),
                },
            )
            .await;
            // Neither of the usual trailers runs here: `hook.breadcrumb` is
            // already a check, and in --json mode stdout must carry exactly one
            // object. The update notice is stderr-and-TTY-gated anyway, but
            // skipping it keeps the contract explicit.
            if !*json {
                update::notice::maybe_print(&config);
            }
            return Exit::answer(code);
        }
        Command::Update {
            check,
            version,
            channel,
            force,
            no_restart,
            bin_dir,
            no_zavet,
            no_cloud,
            json,
            rollback,
            allow_major,
            auto,
        } => {
            return update::run(
                &config,
                update::UpdateArgs {
                    check: *check,
                    version: version.clone(),
                    channel: channel.clone(),
                    force: *force,
                    no_restart: *no_restart,
                    bin_dir: bin_dir.clone(),
                    no_zavet: *no_zavet,
                    no_cloud: *no_cloud,
                    json: *json,
                    rollback: *rollback,
                    allow_major: *allow_major,
                    auto: *auto,
                },
            )
            .await;
        }
        Command::Device { action } => {
            return match action {
                DeviceAction::Link {
                    code,
                    label,
                    runner_token,
                } => device::link(&config, code.clone(), label.clone(), runner_token.clone()).await,
                DeviceAction::Status { json } => device::status(&config, *json).await,
                DeviceAction::RotateKey => device::rotate_key(&config).await,
                DeviceAction::Unlink { yes } => device::unlink(&config, *yes).await,
                DeviceAction::Resync { from } => device::resync(&config, from.clone()).await,
            };
        }
        _ => {}
    }

    // Everything below asks the daemon. Say what is wrong with the store even
    // when there is no daemon to ask (DIRASH-0080).
    dira_core::Store::check_compatible(&config.db_path)?;

    // `status` renders with a client-side flag (summary vs detailed), so it
    // sends + renders here instead of the generic print path below.
    if let Command::Status { detailed, json } = &cli.command {
        // BEFORE the send, deliberately. The case this breadcrumb exists for is a
        // daemon that is running but refusing hooks — where `status` itself fails
        // with the same access-denied error, so anything printed after the send
        // never runs. Warning first means the one command a confused user reaches
        // for always says why capture is dead.
        //
        // The breadcrumb goes to stderr, so it does not disturb `--json`'s
        // one-object-on-stdout contract (the same split `doctor --json` keeps).
        hook_health::maybe_warn();
        let resp = client::send(&config.socket_path, &Request::Status).await?;
        if *json {
            // stdout carries exactly one JSON object: no update notice, no
            // render fallbacks. A consumer parses stdout unconditionally.
            if !render::print_json(&resp) {
                return Err(Exit::failed(1).into());
            }
            return Ok(());
        }
        match resp {
            Response::Status(s) => render::print_status(&s, *detailed),
            other => {
                if !render::print(&other) {
                    return Err(Exit::failed(1).into());
                }
            }
        }
        update::notice::maybe_print(&config);
        return Ok(());
    }

    // `dira zavet status` gets an extra client-side plugin summary line
    // after the daemon's own capture-health response — same detection path
    // as `dira zavet install`, read-only. Captured by reference before the
    // by-value match below moves `cli.command`.
    let is_zavet_status = matches!(
        &cli.command,
        Command::Zavet {
            action: ZavetAction::Status { .. }
        }
    );
    // `--project` names a REMOTE project with no necessary relationship to
    // `cwd` — reporting this cwd's adapter staleness against it would be a
    // lie, so the adapter lines are cwd-scoped and print only when the
    // status is genuinely about the directory the process is standing in.
    // Cloned (not moved) here because `cwd` itself is consumed piecemeal by
    // the `req` match below.
    let zavet_status_cwd_scoped = zavet_status_is_cwd_scoped(&cli.command);
    let cwd_for_adapter_status = cwd.clone();
    // Which commands want their daemon response rendered as JSON rather than
    // as a table. Read by reference for the same reason as above: the `req`
    // match below consumes `cli.command`. Kept independent of `row_opts` —
    // layout and output format are unrelated, and pairing them means a
    // subcommand wanting `--json` has to edit a match that also carries row
    // widths.
    let json_output = matches!(
        &cli.command,
        Command::Zavet {
            action: ZavetAction::Decisions { json: true, .. }
                | ZavetAction::Wiki { json: true, .. }
                | ZavetAction::Specs { json: true, .. }
        } | Command::Sessions { json: true, .. }
            | Command::Report { json: true, .. }
    );
    let row_opts = match &cli.command {
        Command::Zavet {
            action: ZavetAction::Decisions { guards, branch, .. },
        } => render::RowOpts {
            guards: *guards,
            branch_only: *branch,
            ..Default::default()
        },
        Command::Sessions { flat, limit, .. } => render::RowOpts {
            flat: *flat,
            limit: *limit,
            ..Default::default()
        },
        _ => render::RowOpts::default(),
    };

    // Commands that talk to the daemon.
    let req = match cli.command {
        // Returned above, in the client-side block.
        Command::Onboard { .. } => unreachable!("onboard is handled client-side"),
        Command::Sessions { .. } => Request::Sessions,
        Command::Start {
            project,
            label,
            activity,
            note,
            spec,
        } => Request::Start {
            project,
            label,
            activity,
            note,
            cwd,
            spec,
        },
        Command::Stop { handle, label, all } => Request::Stop {
            selector: if all {
                StopSelector::All
            } else if let Some(label) = label {
                StopSelector::Label { label }
            } else if let Some(handle) = handle {
                StopSelector::Handle { handle }
            } else {
                StopSelector::Auto
            },
        },
        Command::Log {
            duration,
            comment,
            project,
            note,
            activity,
            label,
        } => {
            let secs = duration::parse(&duration).map_err(|e| anyhow::anyhow!(e))?;
            // `--note` wins; otherwise the trailing positional words form the note.
            let note = note.or_else(|| {
                let joined = comment.join(" ");
                (!joined.trim().is_empty()).then_some(joined)
            });
            Request::Log {
                duration_secs: secs,
                project,
                note,
                activity,
                label,
                cwd,
            }
        }
        Command::Report {
            today,
            week,
            all,
            project,
            ..
        } => {
            let scope = if let Some(p) = project {
                ReportScope::Project { project: p }
            } else if week {
                ReportScope::Week
            } else if all {
                ReportScope::All
            } else {
                let _ = today;
                ReportScope::Today
            };
            Request::Report { scope }
        }
        Command::Zavet { action } => match action {
            ZavetAction::Status { project } => Request::ZavetStatus { cwd, repo: project },
            ZavetAction::Why { query, project } => Request::ZavetWhy {
                query: query.join(" "),
                cwd,
                repo: project,
            },
            ZavetAction::Wiki { topic, project, .. } => Request::ZavetWiki {
                topic: Some(topic.join(" ")).filter(|t| !t.trim().is_empty()),
                cwd,
                repo: project,
            },
            ZavetAction::Sync { project } => Request::ZavetSync { cwd, repo: project },
            ZavetAction::Decisions { project, .. } => {
                Request::ZavetDecisions { cwd, repo: project }
            }
            ZavetAction::Specs { project, .. } => Request::ZavetSpecs { cwd, repo: project },
            ZavetAction::Enable { project } => Request::ZavetSetMode {
                cwd,
                repo: project,
                mode: "on".into(),
            },
            ZavetAction::Disable { project } => Request::ZavetSetMode {
                cwd,
                repo: project,
                mode: "off".into(),
            },
            ZavetAction::Reset { project } => Request::ZavetSetMode {
                cwd,
                repo: project,
                mode: "clear".into(),
            },
            // No `--project`: the walk reads git history off a working tree.
            ZavetAction::Reindex { all_trailers } => Request::ZavetReindex { cwd, all_trailers },
            // handled client-side above
            ZavetAction::Emit => unreachable!(),
            ZavetAction::Install { .. } => unreachable!(),
        },
        Command::Meetings { action } => match action {
            None => Request::Meetings,
            Some(MeetingsCmd::Confirm { id }) => meeting_action(id, MeetingAction::Confirm, None),
            Some(MeetingsCmd::Dismiss { id }) => meeting_action(id, MeetingAction::Dismiss, None),
            Some(MeetingsCmd::Retract { id }) => meeting_action(id, MeetingAction::Retract, None),
            Some(MeetingsCmd::Assign { id, project }) => {
                meeting_action(id, MeetingAction::Assign, project)
            }
        },
        // already handled above
        Command::Status { .. }
        | Command::Login { .. }
        | Command::Repo { .. }
        | Command::Skill { .. }
        | Command::Init { .. }
        | Command::Cloud { .. }
        | Command::Watch { .. }
        | Command::Daemon { .. }
        | Command::Device { .. }
        | Command::Config { .. }
        | Command::Hook { .. }
        | Command::Nuke { .. }
        | Command::Otel { .. }
        | Command::Completions { .. }
        | Command::Loop { .. }
        | Command::Version { .. }
        | Command::Doctor { .. }
        | Command::Update { .. } => unreachable!(),
    };

    let mut resp = client::send(&config.socket_path, &req).await?;
    // `sessions --json --limit N`: the same rule as the table (a run counts
    // as one), over the daemon's newest-started-first list.
    if let (true, Some(n), Response::Sessions { sessions }) =
        (json_output, row_opts.limit, &mut resp)
    {
        *sessions = format::limit_entries(sessions, n).0;
    }
    if let Response::Error { message } = &resp {
        if let Some(hint) = daemon_skew_hint(message) {
            eprintln!("{hint}");
            return Err(Exit::failed(1).into());
        }
    }
    let ok = if json_output {
        render::print_json(&resp)
    } else {
        render::print_with(&resp, row_opts)
    };
    if is_zavet_status {
        if let Some(line) = zavet_install::status_line() {
            println!("{line}");
        }
        // Only for `dira zavet status` with no `--project` — see
        // `zavet_status_cwd_scoped`'s doc comment above.
        if zavet_status_cwd_scoped {
            if let Some(cwd) = cwd_for_adapter_status {
                for line in zavet_install::adapter_status_lines(Path::new(&cwd)) {
                    println!("{line}");
                }
            }
        }
    }
    if !ok {
        return Err(Exit::failed(1).into());
    }
    Ok(())
}

/// Total wall-clock a hook shim may spend talking to the daemon.
///
/// Must stay strictly greater than [`HOOK_CONNECT_BUDGET`], or the transport's
/// busy-retry loop is unreachable. It previously was: a 500 ms outer timeout
/// against a 2 s retry budget meant every `ERROR_PIPE_BUSY` on windows was
/// dropped rather than retried, and each of Claude Code's eight event types
/// spawns a fresh `dira.exe` contending for one pending pipe instance.
const HOOK_TOTAL_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);
/// How long the connect itself may retry a busy endpoint — strictly inside
/// [`HOOK_TOTAL_BUDGET`]. Only the *busy* case waits: a daemon that is simply not
/// running answers `NotFound` immediately, so the "no daemon" path stays as fast
/// as it ever was.
const HOOK_CONNECT_BUDGET: std::time::Duration = std::time::Duration::from_secs(1);

/// Read stdin and parse it as the hook payload — the part of
/// [`forward_stdin`] that has to run *before* the portable-hook yield check,
/// which needs to peek `hook_event_name` out of the payload before deciding
/// whether to forward it at all.
///
/// `Err` already carries the fully-formed [`HookOutcome`] (breadcrumb and
/// debug line applied via [`note_hook_failure`]), so a caller on the failure
/// path never has to re-derive it.
fn read_hook_payload(label: &str, probe: bool) -> Result<serde_json::Value, HookOutcome> {
    let mut buf = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
        return Err(note_hook_failure(
            label,
            probe,
            &format!("could not read the hook payload: {e}"),
        ));
    }
    serde_json::from_str(&buf)
        .map_err(|e| note_hook_failure(label, probe, &format!("hook payload was not JSON: {e}")))
}

/// Wrap an already-parsed payload into a request and send it to the daemon —
/// the part of [`forward_stdin`] shared with the portable-hook yield check,
/// which reads and inspects the payload itself before deciding whether this
/// half runs at all.
///
/// Hook shims are fire-and-forget and must never break the agent loop: this still
/// exits 0 on every path and writes nothing to stdout. What changed is that a
/// *transport* failure is no longer invisible — it leaves a breadcrumb
/// (`hook_health`) that `dira status` surfaces, because "never tell the harness"
/// had been implemented as "never tell anyone", and a dead capture channel was
/// indistinguishable from a healthy one for days.
///
/// `DIRA_HOOK_DEBUG=1` additionally prints the failure to stderr, which harnesses
/// capture into their own logs — the switch that turns a support conversation
/// into one line.
async fn deliver_hook_payload(
    config: &Config,
    label: &str,
    probe: bool,
    payload: serde_json::Value,
    wrap: impl FnOnce(serde_json::Value) -> Request,
) -> HookOutcome {
    let req = wrap(payload);
    match tokio::time::timeout(
        HOOK_TOTAL_BUDGET,
        client::send_with_budget(&config.socket_path, &req, HOOK_CONNECT_BUDGET),
    )
    .await
    {
        // A `Response::Error` is the daemon answering — an unknown harness or an
        // unaccounted event kind is a *semantic* non-result, not a transport
        // failure, and stays silent by design.
        Ok(Ok(_)) => {
            if !probe {
                hook_health::record_success();
            }
            HookOutcome::Delivered
        }
        Ok(Err(e)) => note_hook_failure(label, probe, &e.to_string()),
        Err(_) => note_hook_failure(label, probe, "timed out reaching dirad"),
    }
}

/// Forward a JSON payload from stdin to the daemon, wrapped into a request by
/// `wrap`. `dira zavet emit` (the only other caller) has no yield check, so it
/// still goes straight through both halves.
async fn forward_stdin(
    config: &Config,
    label: &str,
    probe: bool,
    wrap: impl FnOnce(serde_json::Value) -> Request,
) -> HookOutcome {
    let payload = match read_hook_payload(label, probe) {
        Ok(p) => p,
        Err(outcome) => return outcome,
    };
    deliver_hook_payload(config, label, probe, payload, wrap).await
}

/// Whether this hook shim was spawned by `dira doctor --probe`.
///
/// Flips exactly two things, and nothing else about the harness contract:
///
/// 1. A **transport** failure exits non-zero instead of 0, so the probe can
///    distinguish "the hook never reached the daemon" (the elevated-channel
///    bug) from "the daemon acked it and dropped it" (a saturated queue).
///    Those have completely different remedies and the row-landed signal alone
///    cannot tell them apart.
/// 2. `hook_health` is not touched at all. This is not cosmetic: without it a
///    probe failure would write the probe's own error into the breadcrumb
///    `dira status` reads, and — worse — a probe SUCCESS would call
///    `record_success()` and clear a genuine failure counter the user still
///    needs to see. A diagnostic must never overwrite the evidence.
///
/// Read ONCE, at the `dira hook` call site, and passed down explicitly — never
/// consulted from inside the shared stdin plumbing. `dira zavet emit` goes
/// through the same helper, and an ambient `DIRA_HOOK_PROBE` must not silently
/// suppress its bookkeeping too.
///
/// No harness sets this; the only process that does is one `dira doctor`
/// spawned itself with a pipe on its stdin.
fn hook_probe_mode() -> bool {
    std::env::var("DIRA_HOOK_PROBE").is_ok_and(|v| !v.is_empty() && v != "0")
}

/// Whether a hook payload reached the daemon.
#[derive(Debug, PartialEq, Eq)]
enum HookOutcome {
    Delivered,
    /// A transport failure — the daemon was never reached.
    Failed,
    /// Never forwarded: this was a portable-wrapper invocation and the same
    /// event for the same harness is already live at user scope. Not a
    /// failure — deliberately excluded from `hook_health`, which exists to
    /// surface a *broken* delivery channel, and this one is working exactly
    /// as designed. Unlike `hook_health`, `DIRA_HOOK_DEBUG` DOES print a line
    /// for this outcome — a yield is silent by design, and the debug switch
    /// is how someone confirms it actually happened rather than the event
    /// having simply gone missing. See `hook_yield`.
    Yielded,
    /// Never forwarded: a human signal from a headless run, where nobody is
    /// present to have sent it. Silent and excluded from `hook_health` for
    /// the same reason as [`Self::Yielded`]; `DIRA_HOOK_DEBUG` prints a line.
    /// See `headless`.
    Withheld,
}

/// Exit code a probe-mode hook uses to report a transport failure.
///
/// Distinct from 1 (a generic error) and 2 (clap usage) so the probe can tell
/// its own signal from an unrelated failure.
const HOOK_PROBE_FAILURE_EXIT: i32 = 3;

fn note_hook_failure(label: &str, probe: bool, reason: &str) -> HookOutcome {
    if !probe {
        hook_health::record_failure(label, reason);
    }
    hook_debug(format_args!("dira hook {label}: {reason}"));
    HookOutcome::Failed
}

/// Print `msg` to stderr when `DIRA_HOOK_DEBUG` is set (and not `0`). The
/// only channel a silent hook outcome has, since a hook never writes stdout.
fn hook_debug(msg: std::fmt::Arguments<'_>) {
    if std::env::var("DIRA_HOOK_DEBUG").is_ok_and(|v| !v.is_empty() && v != "0") {
        eprintln!("{msg}");
    }
}

/// Forward a harness hook payload from stdin to the daemon — unless this is a
/// portable-wrapper invocation (`DIRA_HOOK_VIA=portable`) AND the same event
/// for the same harness is both wired live at user scope AND wired, at
/// project scope, through the portable wrapper itself. The marker alone is
/// never enough: a stray `DIRA_HOOK_VIA=portable` inherited from a shell
/// profile must not make a direct invocation yield just because a live
/// user-scope entry happens to exist. When both hold, the user-scope wiring
/// will deliver the event on its own and forwarding again would double-count
/// it. See `hook_yield`.
///
/// The payload is read and parsed once, here, specifically so the event name
/// can be peeked *before* deciding whether to forward at all — probe mode
/// (`dira doctor --probe`) always drives the direct, non-portable form, so it
/// never takes this branch and always sees a real forward.
async fn forward_hook(config: &Config, harness: &str, probe: bool) -> HookOutcome {
    let payload = match read_hook_payload(harness, probe) {
        Ok(p) => p,
        Err(outcome) => return outcome,
    };
    if hook_yield::via_portable() && !probe {
        let event = payload.get("hook_event_name").and_then(|v| v.as_str());
        if let Some(event) = event {
            let user_scope_live = hook_yield::user_scope_wires(harness, event);
            let project_wraps_portable = hook_yield::project_scope_wires_portable(harness, event);
            if hook_yield::should_yield(user_scope_live, project_wraps_portable) {
                hook_debug(format_args!(
                    "dira hook {harness}: yielded to user-scope wiring for {event}"
                ));
                return HookOutcome::Yielded;
            }
        }
    }
    let mut payload = payload;
    // Claude Desktop names each session's host id only in the environment of
    // its process tree, which only this shim can see — forward it so the
    // daemon can link an orchestrator to the sessions it spawned.
    if dira_sources::canonical_harness_id(harness) == Some("claude") {
        dira_core::orchestration::inject_env_hints(&mut payload, dira_core::env::non_blank);
    }
    // Normalize once, here (DIRASH-0049). Only the normalized record goes to
    // the daemon or the spool; the raw payload (prompt text, tool input) never
    // crosses the pipe or touches disk.
    let Some((event, _)) = dira_sources::normalize_for(harness, payload) else {
        // An unknown harness or a hook nothing accounts for: the daemon would
        // have acknowledged it silently, so there is nothing to deliver.
        hook_debug(format_args!(
            "dira hook {harness}: not a hook dira accounts for; ignored"
        ));
        return HookOutcome::Delivered;
    };
    // Probe mode always forwards: its synthetic `UserPromptSubmit` must land
    // even when `dira doctor` runs inside a CI job (DIRASH-0023).
    if !probe && headless::is_headless() && event.kind.is_human_signal() {
        hook_debug(format_args!(
            "dira hook {harness}: withheld a human signal from a headless run"
        ));
        return HookOutcome::Withheld;
    }
    // When the hook fired, so a late delivery (through the spool) keeps its
    // real time.
    let observed_at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let record = dira_sources::spool::Record::new(harness, observed_at, event);
    deliver_record(config, harness, probe, record).await
}

/// Does this answer mean the daemon did not take a hook the next one could?
/// It is older than the request, older than the record (it knows no such event),
/// or on its way out.
fn not_taken(message: &str) -> bool {
    client::is_daemon_too_old(message)
        || message.starts_with("bad hook record")
        || message.starts_with("unknown hook record version")
        || message.contains("shutting down")
}

/// Send one normalized hook record to the daemon (`Request::IngestRecord`).
/// It is kept in the spool when the daemon cannot take it: unreachable, busy,
/// timed out, or too old to know the request (the swap-before-restart moment of
/// an update).
async fn deliver_record(
    config: &Config,
    harness: &str,
    probe: bool,
    record: dira_sources::spool::Record,
) -> HookOutcome {
    let req = match serde_json::to_value(&record) {
        Ok(record) => Request::IngestRecord { record },
        Err(e) => return note_hook_failure(harness, probe, &format!("encode hook: {e}")),
    };
    let sent = tokio::time::timeout(
        HOOK_TOTAL_BUDGET,
        client::send_with_budget(&config.socket_path, &req, HOOK_CONNECT_BUDGET),
    )
    .await;
    match sent {
        // An older daemon that does not know the request, or one shutting down
        // (a restart): it did not take the hook, so keep it for the next one.
        Ok(Ok(dira_core::protocol::Response::Error { message })) if not_taken(&message) => {
            if probe {
                return note_hook_failure(harness, probe, &message);
            }
            spool_undelivered(config, harness, record, false).await;
            HookOutcome::Delivered
        }
        // Any other answer is the daemon's: an `Error` there is a semantic
        // non-result (an unadmitted probe id, say), not a transport failure.
        Ok(Ok(_)) => {
            if !probe {
                hook_health::record_success();
            }
            HookOutcome::Delivered
        }
        Ok(Err(e)) => {
            let outcome = note_hook_failure(harness, probe, &e.to_string());
            if !probe {
                spool_undelivered(config, harness, record, true).await;
            }
            outcome
        }
        Err(_) => {
            let outcome = note_hook_failure(harness, probe, "timed out reaching dirad");
            if !probe {
                spool_undelivered(config, harness, record, true).await;
            }
            outcome
        }
    }
}

/// Keep a hook the daemon could not take (DIRASH-0049): write it to the spool,
/// which the daemon drains when it is back, and, if `kick` and nothing is
/// listening, ask for the daemon to be started.
async fn spool_undelivered(
    config: &Config,
    harness: &str,
    record: dira_sources::spool::Record,
    kick: bool,
) {
    let dir = dira_sources::spool::dir_for(&config.db_path);
    match dira_sources::spool::write(&dir, &record) {
        Ok(_) => hook_debug(format_args!(
            "dira hook {harness}: spooled for later delivery"
        )),
        Err(e) => hook_debug(format_args!("dira hook {harness}: could not spool ({e})")),
    }
    if kick && autostart::allowed() && autostart::is_down(config).await {
        autostart::kick(config);
    }
}

/// Forward a zavet guard event from stdin to the daemon.
async fn forward_zavet_event(config: &Config) -> Result<()> {
    // Never probe mode: this shim is not the one `dira doctor` drives.
    forward_stdin(config, "zavet", false, |payload| Request::IngestZavet {
        payload,
    })
    .await;
    Ok(())
}

/// Print the CLI version (and wire schema), then best-effort query the running
/// daemon for its own version. Flags a CLI/daemon skew — common after upgrading
/// the binaries without restarting a long-lived daemon.
async fn print_version(config: &Config) -> Result<()> {
    let cli = env!("CARGO_PKG_VERSION");
    println!("dira    {cli}  (schema {})", dira_contract::SCHEMA_VERSION);

    let probe = daemon::probe(config).await;
    match &probe.info {
        Some(info) => {
            println!(
                "dirad   {}  (schema {}, pid {}, up {})",
                info.version,
                info.schema_version,
                info.pid,
                format::hms(info.uptime_seconds as i64)
            );
            if let Some(reason) = &info.http_ingress_error {
                println!("warning: daemon is DEGRADED — {reason}");
            }
            // Distinct from DEGRADED on purpose: an elevated-but-reachable daemon
            // captures fine, so it gets an advisory rather than the word reserved
            // for "captures nothing".
            if let Some(reason) = &info.control_channel_warning {
                println!("note: {reason}");
            }
            if let Some(reason) = &info.storage_warning {
                println!("warning: {reason}");
            }
            if let Some(since) = &info.device_key_waiting_since {
                println!("note: {}", render::waiting_for_key(Some(since)));
            }
            // Only the comparison can see this — see `store_divergence_line`.
            if let Some(line) =
                daemon::store_divergence_line(&config.db_path, info.db_path.as_deref())
            {
                println!("{line}");
            }
            if let Some(line) = daemon::version_skew_line(cli, &info.version) {
                println!("{line}");
            }
        }
        _ if probe.unexpected => println!("dirad   (unexpected daemon response)"),
        _ => println!("dirad   not running"),
    }
    Ok(())
}

/// Extra line for `dira daemon status`: which supervisor (if any) is keeping
/// the daemon alive — the same probe `dira daemon restart` uses internally to
/// pick a restart strategy, surfaced here so a user can tell why a bare `kill`
/// isn't enough before reaching for `restart`.
async fn print_supervision(config: &Config) {
    let supervision = daemon::detect_supervision(config).await;
    if let Some(label) = daemon::supervision_label(&supervision) {
        println!("supervised by: {label}");
    }
}

/// Wipe all local statistics via the daemon (so its live-session registry is
/// cleared too). Confirms first unless `--yes`. Routing through the daemon — not
/// deleting the db file directly — is deliberate: an emptied db with a running
/// daemon would still show stale "active" sessions from in-memory state.
async fn nuke(config: &Config, yes: bool) -> Result<()> {
    dira_core::Store::check_compatible(&config.db_path)?;
    let db = config.db_path.display();
    if !yes {
        println!("This permanently deletes ALL local events and token usage from {db}.");
        println!("Your device link is kept.");
        print!("Continue? [y/N] ");
        std::io::Write::flush(&mut std::io::stdout()).ok();
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer).ok();
        let answer = answer.trim().to_ascii_lowercase();
        if answer != "y" && answer != "yes" {
            println!("aborted; nothing was deleted");
            return Ok(());
        }
    }

    match client::send(&config.socket_path, &Request::Nuke).await {
        Ok(resp) => {
            if !render::print(&resp) {
                return Err(Exit::failed(1).into());
            }
            Ok(())
        }
        Err(_) => {
            // The daemon isn't reachable. Don't touch the db ourselves — point the
            // user at the two ways forward.
            eprintln!(
                "daemon not running — start it with `dira daemon start`, \
                 or delete the db file at {db}"
            );
            Err(Exit::failed(1).into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Around an update the shim and the daemon can be different versions. What
    /// a 0.15 daemon says to a record it cannot read must keep the hook.
    #[test]
    fn a_daemon_that_cannot_read_a_hook_has_not_taken_it() {
        for kept in [
            "bad hook record: unknown variant `subagent_start`, expected one of `session_start`",
            "bad hook record: invalid type: string \"none\", expected a boolean",
            "unknown hook record version 2",
            "bad request: unknown variant `IngestRecord`",
            "daemon shutting down",
        ] {
            assert!(not_taken(kept), "{kept}");
        }
        assert!(!not_taken("unknown harness: nope"));
    }

    /// clap's built-in consistency audit: conflicting args, duplicate names,
    /// broken groups — anything that would panic at runtime panics here instead.
    #[test]
    fn clap_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    /// Issue #98: the repo-scoped adapter lines may only ride a status that is
    /// genuinely about cwd. `--project` names a remote project, so claiming
    /// THIS checkout's adapter staleness under it would be a lie.
    #[test]
    fn adapter_status_lines_are_suppressed_under_an_explicit_project() {
        let bare = Cli::parse_from(["dira", "zavet", "status"]);
        assert!(
            zavet_status_is_cwd_scoped(&bare.command),
            "a bare `dira zavet status` is about the cwd"
        );

        let named = Cli::parse_from(["dira", "zavet", "status", "--project", "acme/api"]);
        assert!(
            !zavet_status_is_cwd_scoped(&named.command),
            "--project names a remote project with no relationship to cwd"
        );

        // Any other command never carries them either.
        let other = Cli::parse_from(["dira", "status"]);
        assert!(!zavet_status_is_cwd_scoped(&other.command));
    }

    /// Every subcommand ships a long help; the flagship ones ship examples.
    /// Rendering the help exercises the runtime-built attributes
    /// (`knobs_after_help`, `long_version`) so a drift panics a test, not a user.
    #[test]
    fn help_carries_examples_for_flagship_commands() {
        let mut cmd = Cli::command();
        for name in [
            "status",
            "log",
            "completions",
            "stop",
            "init",
            "device",
            "zavet",
            "update",
        ] {
            let sub = cmd
                .find_subcommand_mut(name)
                .unwrap_or_else(|| panic!("subcommand {name} exists"))
                .clone();
            let help = sub.clone().render_long_help().to_string();
            assert!(
                help.contains("Examples:") || help.contains("Install:"),
                "{name} --help must carry an Examples/Install block:\n{help}"
            );
        }
    }

    /// `dira config set --help` lists every settable knob — generated from the
    /// same KNOBS table `set()` validates against, so they cannot drift.
    #[test]
    fn config_set_help_lists_every_knob() {
        let mut cmd = Cli::command();
        let config = cmd
            .find_subcommand_mut("config")
            .expect("config subcommand")
            .clone();
        let mut set = config
            .find_subcommand("set")
            .expect("config set subcommand")
            .clone();
        let help = set.render_long_help().to_string();
        for key in [
            "cloud_url",
            "idle_seconds",
            "heartbeat_active_secs",
            "heartbeat_idle_secs",
            "coalesce_seconds",
            "retention_days",
            "partial_rollup_after_secs",
            "report_local_day",
            "update.check",
        ] {
            assert!(help.contains(key), "config set --help must list `{key}`");
        }
    }

    /// The long version mentions the wire schema, so `dira --version` identifies
    /// the contract a build speaks.
    #[test]
    fn long_version_carries_the_wire_schema() {
        assert!(long_version().contains(dira_contract::SCHEMA_VERSION));
    }
}
