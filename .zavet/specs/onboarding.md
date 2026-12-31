---
title: Onboarding — dira onboard and the installer handoff
version: 6
origin: session
verified: false
confidence: high
date: 2026-12-31
paths:
  - cli/dira/src/onboard/**
  - cli/dira/src/which.rs
  - cli/dira/src/cloud_init.rs
  - cli/dira/src/login.rs
  - cli/dira/src/browser.rs
  - cli/dira/src/skill.rs
  - cli/dira/src/repo_cmd.rs
  - cli/dira/src/stdio.rs
  - scripts/switch-to-v1.sh
  - install.sh
  - install.ps1
  - docs/getting-started.md
decisions: [D-0001, D-0004, D-0007, D-0009, D-0021, DIRASH-0022, DIRASH-0024, DIRASH-0029, DIRASH-0030, DIRASH-0038, DIRASH-0039, DIRASH-0040, DIRASH-0051, DIRASH-0078, DIRASH-0098, DIRASH-0099, DIRASH-0100, DIRASH-0101]
checks:
  - cloud:repo step decision logic :: cargo test -p dira --bin dira -- onboard::steps::tests::cloud_repo
  - end-to-end: wires the repo and a second run is a no-op :: cargo test -p dira --test onboard_e2e yes_wires_the_repo_for_cloud_agents_and_a_second_run_is_a_noop
  - end-to-end: an older pin is refreshed without touching current files :: cargo test -p dira --test onboard_e2e an_older_pin_is_refreshed_without_touching_current_files
  - end-to-end: a newer pin is left alone :: cargo test -p dira --test onboard_e2e a_newer_pin_is_left_alone
  - end-to-end: --no-cloud skips the repo wiring :: cargo test -p dira --test onboard_e2e no_cloud_skips_the_repo_wiring
---

## Overview

`dira onboard` takes a machine from "the binaries are on PATH" to "capture is
running, supervised, and reporting". It exists because the product had no
single entry point and four disagreeing descriptions of the path. The two
descriptions most users met, the installers' Next-steps, omitted `dira init`
and so produced a daemon that captured nothing.

The command is a guided pass over commands that all still exist independently.
`dira init`, `dira skill install`, `dira daemon install`, `dira login`,
`dira zavet install`, `dira repo add` and `dira otel on` do the same work;
onboarding calls them in the one order that works and reports what happened.

## Behavior

- **Installer handoff (DIRASH-0051).**
  - `install.sh`/`install.ps1` register the per-user service by default,
    terminal or not. They skip it for `--no-service`, `--no-daemon`,
    `--no-interactive`, `CI=true`, or an elevated PowerShell.
  - They record `update.channel` only when a channel was chosen.
  - With a terminal the installer runs `dira onboard` itself. Without one it
    prints the command.
- **Coming from 0.15 (DIRASH-0101).** `scripts/switch-to-v1.sh` runs before 1.0
  is installed. It shows what it would do, and with `--apply` backs up the 0.15
  data and removes the hooks, service and keychain entries of 0.x. It stops at
  the first check that fails, for example a hook that `dira init` did not write.
- **Codex** is wired like the other harnesses: `dira init codex` merges its
  `[[hooks.<Event>]]` tables into `~/.codex/config.toml` (or
  `$CODEX_HOME/config.toml`) with `toml_edit`, idempotently, keeping the
  user's own content and refusing an unparseable file. It is no longer an
  open item to paste by hand.

`mod::run` detects (`detect::run`), builds the plan (`mod::plan`), prints it, asks
once, and calls the steps in `mod::apply`. Each returns a `StepOutcome`: `Done`,
`AlreadyDone`, `Skipped(reason)` or `Failed(err)`. None of them ends the run:

| Step | Does | Skips when |
|---|---|---|
| harness:`id` | Wires every present harness at **global** scope | none detected, or all wired |
| skill | Writes or updates `SKILL.md` for the present harnesses | `--no-skill`, `--ci`, no harness; a changed copy is left alone |
| daemon | `daemon install` (stops a bare one first); with `--ci`, starts one | `--no-service`, already supervised |
| login | Browser login; with `--ci`, claims with `DIRA_RUNNER_TOKEN`. A link updates `State` in place, so later steps see it | already linked and not refused by the cloud, `--no-login`, nobody at a terminal, no token |
| zavet | Installs the zavet Claude Code plugin | `--no-zavet`, `claude` not on `PATH`, already installed |
| zavet:repo | Scaffolds `.zavet/` in the current repo via the plugin's own `bin/zavet` | `--no-zavet`, not a git repo, `.zavet/` already present, Windows |
| zavet:specs | Links detected spec frameworks | `--no-zavet`, none, already linked |
| repo | Same as `dira repo add`: the cloud wiring of `dira cloud init`, then tells the daemon about the repo | `--no-cloud`, not a git repo, `--harness` names no cloud-capable harness |
| otel | `otel_cmd::turn_on`, reduced and still forwarding to a collector in use | without `--otel`, already on |
| knowledge | Sets the tier; last, so the value is on disk before the daemon's next start | without `--knowledge`, tier already matches |

After them `run` prints a summary and what is still open, with the command that goes
on after each failed step. Neither is a step. A failed step makes the exit code 1.

### Detection

Two independent signals per harness: the CLI on `PATH` (`which::on_path`) and
the config directory under `$HOME`. **Either is sufficient.** A harness can be
installed but never run, or run from a GUI installer that ships no CLI.
Cursor is the case that motivated it, since the app writes `~/.cursor` and
ships no `cursor-agent` by default. Requiring both would silently skip real
installs; requiring either costs a deselect.

"Already wired" is read from `doctor::checks::read_harness_wiring`, **filtered
to global scope** (`detect::globally_wired`), so it means what `dira doctor`
means by it minus project-scope entries. A bare `dira init` run inside one
repo must not read as "this harness is done" for a command that wires the
whole machine (DIRASH-0029's "why user scope"). A partially wired harness (new
events added by an upgrade) still counts as wirable, since re-running `init`
is what closes that gap.

When `$HOME` cannot be resolved, detection reports zero harnesses rather than
falling back to probing the current directory. A repo whose own tree happens
to carry a `.claude/` would otherwise read as "Claude Code detected".

**Detection performs no writes**, including against a database that already
exists. `device_linked` short-circuits on the file's absence. For a present
file, it opens it with `Store::open_readonly` (`read_only(true)` +
`immutable(true)` when no WAL is in use; a bare `read_only(true)` alone creates
`-wal`/`-shm` sidecars on a WAL-mode database), never `Store::open`, which would migrate and
write. Plugin presence uses `zavet_install::plugin_root_offline()`, which
reads `installed_plugins.json` rather than spawning `claude` (which
bootstraps `~/.claude.json`). See DIRASH-0029.

`repo`'s detection is `cloud_init::status`, and it holds to the same
rule by construction rather than by a second, hand-maintained probe: it
compares each generated artifact against the running binary's own template,
reads the bootstrap's embedded pin as a semver relation against the running
version, and runs the writer's own hook-injection logic against a **scratch
copy** of each project config file to count what it would change, never the
real file. Nothing here fetches digests (that only happens in `apply`) or
touches the filesystem outside the scratch copy, so the read is both
write-free and network-free, and the reader cannot silently drift from what
the writer would actually do.

### Modes

- A terminal on both stdin and stdout: the plan, one question, then `Approved`
  answers every step's own question with its default.
- `--yes`: the same without the question.
- `--print`: the plan only. Side-effect free.
- `--json`: one object on stdout, `{applied, ok, plan, steps}`. Never asks. What the
  steps and their children print goes to stderr (`stdio::StdoutToStderr`).
- `--ci`: implies `--yes`, and folds into the other options in `Options::resolve`.
  Sets `secrets_in_store`, so the keychain is never asked.
- Neither a terminal nor `--yes`: the plan, and exit 0. Never hangs, never acts.

### The daemon ordering

`dira daemon install` cannot bind the control socket while a bare-started
daemon holds it. D-0009 makes that socket the single-instance guard.
`daemon::install` therefore stops a running unsupervised daemon first. This is not a
convenience: the previously documented path (`daemon start`, then `daemon
install`) fails at exactly this point.

If the service manager refuses, the step falls back to a plain start and says
the daemon will not survive a reboot, rather than reporting success. On Linux
`daemon::install` asks for the systemd user session first: without one
`systemctl --user enable` links the unit, exits 0 and starts nothing.

### Login

`login::login` is the browser login of the contract (`contract/src/device.rs`): start,
show, poll, finish, bind. `dira login` and the step differ only in how they show it.
The approval page must share the cloud's origin. The link is read again before a key
is replaced and before the result is stored, so two logins at once leave one link.

### zavet

Scaffolding shells out to the plugin's own `bin/zavet` (`init`, then
`adapters`), resolved from the plugin root. Never from a repo's vendored
`.zavet/bin/zavet`, which is the artifact being regenerated. `zavet hooks
install` is never run and `core.hooksPath` is never written (DIRASH-0024); the
hook files are written and the user is told the one command that activates
them.

The scaffold is structurally complete and semantically empty:
`RULES.md` carries a placeholder. The summary says so, pointing at
`/zavet:init`.

### Knowledge consent

Changed only by `--knowledge <tier>`, with `--yes` too. The plan then shows
`KNOWLEDGE_DISCLOSURE`, which names the content `full` sends. Never bundled into
linking or billing consent. Reported as pending when the device is unlinked, since
the daemon's flush is gated on the link. See DIRASH-0099 and
DIRASH-0030.

### Spec-framework linking (`zavet:specs`)

Detection learns which spec-driven frameworks the repo carries with `stat`
calls only (`openspec/`, `.specify/` together with `specs/`, `_bmad/`,
`docs/superpowers/`) plus one read of `.zavet/config` for the kinds already
declared. It spawns nothing and writes nothing, so `--print` still leaves the
filesystem byte-identical, and the plan prints "link OpenSpec, Spec Kit to
zavet spec sources" for the undeclared ones, followed by the rule files that
come with the link ("brings the Spec Kit constitution into agent context"), a
pure lookup by kind.

The step runs right after `zavet:repo`, re-stats `.zavet/` (the scaffold may
have just created it), and, when the plugin is installed and frameworks are
missing from the config, runs the *plugin's*
`<plugin_root>/bin/zavet spec-sources --detect --write` pinned to the repo
toplevel (never the repo's vendored copy, DIRASH-0024/0039). It writes
spec-source lines, and the frameworks' rule files (the Spec Kit constitution,
OpenSpec's `config.yaml` context and rules, the BMAD project context) then show
in agent context, read-only. Rule sources follow the declarations, so the command and its
arguments are unchanged. It reports from the config afterwards ("Linked
OpenSpec, Spec Kit → zavet spec sources"), so an old plugin that exits 0
without writing is a failure, not a false success. When the plugin advertises
`spec_sources_json`, the report also lists the rule files now in context, read
from `zavet spec-sources --json` (DIRASH-0040); an older plugin is never asked
and the report just omits them. It
is a `StepOutcome`: a missing plugin is a skip that names `/zavet:spec-adopt`,
a failing plugin is `Failed`, and neither aborts the run.

## Interfaces & data

- `onboard::Options`: the parsed invocation, independent of clap.
- `onboard::StepOutcome`: the four outcomes, rendered with `doctor`'s
  four-shape marker convention so piped output stays distinguishable.
- `onboard::prompt::Ui`: `confirm` / `say`. Three impls: `Interactive`,
  `Approved` (after the one question), `ScriptedUi` (tests, records what was asked).
- `onboard::detect::State`: everything step 1 learned; steps never re-probe.
- `init::wire`: the single per-harness dispatch, shared with `dira init`;
  `init::WIRABLE`/`is_wirable`: what it accepts (deliberately narrower than
  `canonical_harness_id`, which also resolves `generic`).
- `init::Wired`: what one harness's wiring did, with `Kind` deciding the
  report wording; `init::OnUnparseable`: the corrupt-config policy
  (`Overwrite` for `dira init`, `Refuse` for onboard).
- `which::on_path`: shared with `zavet_install`'s `claude` probe.
- `config_cmd::set_quiet` / `set_quiet_at`: `set` without the report, same
  validation; `set_quiet` resolves the real XDG path and delegates to
  `set_quiet_at`, which holds the whole write body. `steps::knowledge` takes
  the write as an injected `&dyn Fn(&str) -> Result<PathBuf>` rather than
  calling `set_quiet` directly, so an in-process test can substitute a
  recording stub instead of touching the developer's real `config.toml`.
- `Store::open_readonly`: read-only, never migrates. Immutable, except beside a
  WAL in use, whose rows it would miss; what
  detection's device-link probe opens an existing db with.
- `cloud_init::status` / `cloud_init::apply`: the read/write pair behind
  `repo` and `dira cloud refresh` alike. `status` is the write- and
  network-free detector described above; `apply` is the one function that
  actually fetches digests and writes the artifacts, called from `repo`,
  `dira cloud init` and `dira cloud refresh` — never from detection.
- `onboard::steps::CloudApplier`: the seam `repo` calls `cloud_init`
  through, so the step's decision logic (what to run, what to tell the user)
  can be unit-tested against a fake without touching the filesystem.
  `SystemApplier` is the real implementation, wired in production.

## Invariants

- No step aborts the run; `Failed` is recorded, never propagated.
- Detection never writes and never spawns a process that writes.
- Re-running yields `AlreadyDone` for finished steps and changes nothing.
- `--print` leaves the filesystem byte-identical.
- Without a terminal and without `--yes`, nothing is changed.
- Onboarding never sets `core.hooksPath`.
- A harness accepted by `--harness` is one `init::wire` can actually wire, so
  a bad id fails before any step runs rather than mid-run.
- "Already wired" is judged at global scope only; a project-scope wiring never
  counts as done for onboarding.
- Without `--knowledge` the tier does not change, and without `--otel` neither does
  Claude Code's telemetry.
- The plan and the step decide from one function, so they cannot disagree.
- A skill file a person changed is never replaced or removed.
- A device linked earlier in a run is treated as linked by every step that
  runs later in that same run.
- Detection reads the repo's cloud status without network or writes.
- Spec-framework detection is `stat`-only; linking runs the installed plugin's
  `spec-sources --detect --write`, never the repo's vendored zavet.
- The bootstrap pin only moves forward.
- A re-run writes only the delta and says what it was.

## Open Questions

- The `install.ps1` prompt is unverified on Windows PowerShell 5.1; pwsh 7
  cannot reproduce its console behaviour.
- Nothing shows the knowledge tier in `dira status` or `dira doctor`, so a
  user who changes it later has no ambient reminder of what it is.
- Harness detection has no signal for non-standard config directories.
