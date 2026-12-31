---
title: Diagnostics — dira doctor and the capture probe
version: 9
origin: session
verified: false
confidence: high
date: 2026-12-31
paths:
  - cli/dira/src/doctor/**
  - cli/dirad/src/probe.rs
  - cli/dira/src/hook_health.rs
  - cli/dira/src/init.rs
  - cli/ipc/src/elevation.rs
decisions: [D-0004, D-0006, D-0008, D-0009, D-0016, D-0018, D-0019, D-0020, D-0021, DIRASH-0022, DIRASH-0023, DIRASH-0029, DIRASH-0033, DIRASH-0039, DIRASH-0049, DIRASH-0080, DIRASH-0079, DIRASH-0086, DIRASH-0090]
checks:
  - a stale hook.sh warns and names dira onboard :: cargo test -p dira --bin dira -- doctor::checks::tests::a_stale_hook_sh_warns_with_onboard_as_the_remedy
  - a present but unwired harness config warns :: cargo test -p dira --bin dira -- doctor::checks::tests::a_present_but_unwired_harness_config_warns
  - an absent harness config is not a warning :: cargo test -p dira --bin dira -- doctor::checks::tests::an_absent_harness_config_is_not_a_warning
  - an older pin warns and names cloud refresh :: cargo test -p dira --bin dira -- doctor::checks::tests::an_older_pin_warns_and_names_cloud_refresh
  - no pin never reports a lag :: cargo test -p dira --bin dira -- doctor::checks::tests::no_pin_never_reports_a_lag
  - a pin matching this dira is ok :: cargo test -p dira --bin dira -- doctor::checks::tests::a_pin_matching_this_dira_is_ok
  - a newer pin is ok and says so :: cargo test -p dira --bin dira -- doctor::checks::tests::a_newer_pin_is_ok_and_says_so
  - bootstrap completeness and the pin are judged together :: cargo test -p dira --bin dira -- doctor::checks::tests::bootstrap_artifacts_judge_completeness_and_read_the_pin
  - the generated template's pin reads back through the shared reader :: cargo test -p dira --bin dira -- doctor::checks::tests::the_pin_parser_reads_the_generated_template
  - a plain machine still skips every cloud check :: cargo test -p dira --bin dira -- doctor::checks::tests::a_plain_machine_skips_every_cloud_check
  - denied never advises a bare daemon start, on either platform :: cargo test -p dira --bin dira -- doctor::checks::tests::denied_is_a_failure_and_never_advises_daemon_start
  - only a windows pipe gets the Administrator hint :: cargo test -p dira --bin dira -- client::tests::only_a_windows_pipe_gets_the_administrator_hint
  - the unix socket advice never mentions elevation :: cargo test -p dira-ipc -- elevation::tests::the_unix_socket_advice_never_mentions_elevation
  - device.link reports pending token rows :: cargo test -p dira --bin dira -- doctor::checks::tests::device_link_reports_pending_token_rows
  - a keychain wait and a silent sync are not healthy :: cargo test -p dira --bin dira -- doctor::checks::tests::a_wait_for_the_keychain_and_a_silent_sync_are_not_healthy
  - a home-relative hook binary counts once :: cargo test -p dira --bin dira -- doctor::checks::tests::exe_path_counts_a_home_relative_binary_once
---

## Overview

`dira doctor` answers one question the product previously could not answer at
all: **is capture actually working?**

Every signal it reports already existed somewhere. None of them composed, and
each printed from its own module and returned nothing. That is not a cosmetic
problem. A machine ran for days with a completely dead capture channel. It
logged 303 events, every one from a manual timer, and zero agent events,
while `dira daemon status` reported a healthy daemon, the loopback ingress
was listening, commit capture worked, and cloud sync was green. The one
broken link was the hook shim's connect to the control channel, and nothing
exercised it.

The command has two halves. Twenty-five **static checks** read the daemon, the
store, the harness configs, the cloud state and whether self-update is landing.
One opt-in **capture probe** (`--probe`) injects a synthetic hook through the
command string the harness config actually invokes and verifies a row lands.
It is the only check that would have caught the incident above.

Three of the static checks are `cloud.*`: whether this process is inside a
detected cloud runtime and has the env a capture-and-sync session needs
(`cloud.runtime`), whether the wire to the configured cloud actually works
(`cloud.reachability`), and whether this repo's whole cloud wiring — the
committed `.dira/` teleport artifacts, the version pin, and each requested
harness's project-scope portable hook entries — is complete and current
(`cloud.bootstrap`). `cloud.bootstrap` judges `cloud_init::status`'s own
read-only snapshot rather than re-deriving any of it, so it cannot disagree
with what `dira onboard` / `dira cloud init` consider done; every remedy it
prints names `dira onboard` (with `dira cloud init` as the narrower
alternative), and a version pin older than the installed `dira` is a `warn`
whose remedy is `dira cloud refresh`: every cloud VM keeps installing the
pinned version, and the post-update refresh (DIRASH-0038) only reaches the
repo the update ran in, so other repos drift with nothing reporting it. The
warning converges rather than ping-pongs between teammates on different
versions: a pin only ever moves forward, so only whoever runs the newest
`dira` sees it, and their refresh clears it for everyone. (Until version 6 of
this spec a lagging pin was only a note in the `ok` summary, to keep teammates
from warning at each other; that hid exactly the drift DIRASH-0038 exists
to end.) A fourth, `hooks.scope_overlap`,
judges the same harness-wiring facts `hooks.config`/`hooks.exe_path` read to
say whether a harness wired at both project and global scope double-delivers
or yields (see Behavior below).

## Behavior

- `capture.backlog` (DIRASH-0049) reports hooks waiting in the spool and sync
  chunks the cloud kept rejecting that the daemon stepped past
  (`sync_quarantine`).
  - Spooled hooks with no daemon running: fail, remedy `dira daemon start`.
  - Quarantined chunks: warn, remedy `dira device resync`.
  - Records the cloud could not store (`sync_gaps`, DIRASH-0079): the same.
  - Spooled hooks while the daemon replays them: warn.
  - `hook.breadcrumb` now says the failed hooks are kept in the spool, not lost.

- `daemon.device_key` warns while dirad waits for the OS keychain, since when and
  what to click (DIRASH-0086). It reads the daemon's own report and never asks the
  keychain. `sync.health` also warns when rows wait and the last sync attempt is
  15 minutes old, because a success recorded before dirad got stuck looks healthy.
- `sync.health` says in words why sync is paused: no 1.x cloud at the address,
  another cloud than the linked one, a revoked runner token, or no device key.
  Where only a new link helps, the remedy is `dira login`, as it is for
  `device.link` on a device that is not linked.

- Checks run in cause-first order: daemon reachability, then the daemon's own
  self-report, then the store, then hook wiring, then the cloud. A user reading
  top to bottom meets the root cause before its consequences.
- Facts are gathered once (one `DaemonInfo` round-trip, one supervision probe,
  one `Store::open`), then judged by pure `fn`s. The checks are not
  independent. Version skew needs the same round-trip reachability made. So a
  registry of independent async closures would force either N round-trips or
  shared mutable state.
- A check whose inputs could not be gathered reports `skip`, never `fail`. With
  the daemon down the report is one red line and four greyed-out skips, not five
  failures competing for attention.
- Exit codes: `0` all clear, `1` any warning, `2` any failure. `--check <id>`
  is validated against `CHECK_IDS` before any IO; an unknown id is a usage error
  (exit 2), not a diagnosis.
- `--json` emits exactly one object on stdout and nothing else. `hook_health`'s
  stderr warning and the update notice are both suppressed there.
- Human output uses four distinct glyphs (`●▲✕·`), not four colours, because
  `theme::stdout_color()` is false for pipes and a redirected report must stay
  readable. That is the form people paste into an issue.
- `daemon.reachable` distinguishes `Denied` from `Down`. A daemon that is
  running and refusing us must never be answered with a bare
  `dira daemon start`; the remedy is `elevation::EndpointAccess::denied_advice`,
  judged from a gathered `Facts::endpoint`. The elevation / Administrator
  advice is produced only for a windows pipe (D-0016). On unix a refused
  socket is an ownership or mode problem on a `0600` file (D-0008), so the
  remedy names the socket path, its owning uid against ours and its mode,
  says how to check (`ls -l <path>`), and warns against `sudo dira daemon
  start`. The `detail` keeps `client_elevated` on every platform (always
  `false` off windows) and adds `socket_owner_uid`, `current_uid` and
  `socket_mode` on unix — additive under DIRASH-0022's schema rule. The same
  selection drives `client::connect_message` and `daemon::start`'s refusal.
- `hooks.config` asks whether *a* dira hook entry exists, not whether it names
  *this* binary. It matches on the command's suffix, because the pre-upgrade
  unquoted form can contain spaces. Binary identity is `hooks.exe_path`'s
  question, and it expands `$HOME`/`${HOME}`/`~` before de-duplicating and
  before testing existence: one binary written two ways across configs is
  one executable, not two installs competing for the hooks. `detail.executables`
  lists the expanded paths. Anything it still cannot expand is reported as
  unverifiable rather than as a false alarm.
- `device.link` names the token-usage backlog alongside the event backlog.
  Token rows ride their own rowid cursor (D-0018), so compute rows can sit
  unsent behind a fully synced event stream; the summary then reads "linked,
  0 event(s) and N token row(s) awaiting sync" instead of "0 event(s)". The
  count is `Store::count_token_usage_after(META_TOKEN_CURSOR)`, the same read
  the daemon's `Status.tokens_pending` makes, gathered by `device::probe`;
  `detail` adds `pending_tokens` (the key `dira device status --json` uses
  for the same count) and `token_cursor`. A backlog is still `ok`,
  never a finding on its own.
- `hooks.scope_overlap` judges the same `Vec<HarnessWiring>` facts `hooks.config`/
  `hooks.exe_path` read. A scope counts as wired for a harness when that scope's
  file wires at least one of its events. When a harness is wired at both project
  and global scope, the project entry is either the repo-committed portable
  wrapper (`.dira/hook.sh`, which yields to matching user-scope wiring at
  runtime via its own `DIRA_HOOK_VIA=portable` marker) or a machine-specific
  path with no such yield check. The former is `ok` — the design working as
  intended, one delivery. The latter is `warn` — the event genuinely fires
  twice — never `fail`, because double delivery is not lost capture. A harness
  wired at only one scope has nothing to overlap: `skip`, not a fabricated
  `ok` about a comparison that never happened.
- **Probe policy: `cloud.reachability` never fires its network GET on a bare
  `dira doctor`.** This is an explicit, recorded exemption from D-0006's "no
  network I/O on a default path" for the one check that needs one. The GET
  runs only when `args.wants("cloud.reachability")` is ALSO true (i.e.
  `--check` is empty, or names `cloud.reachability`) AND either (a)
  `dira_core::runtime::detect()` finds a cloud runtime, or (b) the caller
  names `cloud.reachability` explicitly via `--check`. The `wants` gate is
  what keeps `--check <other-id>` from performing a GET even while running
  *inside* a detected cloud runtime — naming one specific check must not
  pull in the runtime-triggered default set. Otherwise the check is `skip`,
  with a summary naming the opt-in (`--check cloud.reachability`). When it
  does run: `connect_timeout(1500ms)`, request `timeout(2s)`, and the verdict
  is `ok` on any HTTP status (even a 404 proves the transport) or `warn` on a
  transport error — never `fail`; an unreachable cloud is not broken local
  capture, and a machine with no configured `cloud_url` at all skips for that
  reason instead.
- `cloud.runtime` is symmetric with `cloud.bootstrap`: on a plain, non-cloud
  machine it is `skip`, not `ok` — there is no cloud-runtime state to have
  evaluated. Its `DIRA_EXTRA_CA_CERTS`-readability arm runs *before* the
  runtime gate, so a bundle file that is missing or unreadable is reported on
  every machine, not only inside a detected runtime — the variable was set by
  something, and every device→cloud client silently drops an unreadable bundle
  (DIRASH-0033).
- `cloud.bootstrap` skips exactly when `.dira/` is absent (`gather` filters
  `cloud_init::status` on `dir_present`, keeping the existing skip wording).
  Otherwise it judges, in order, never past `warn`: missing `hook.sh` or
  `bootstrap.sh` warns ("missing generated scripts"); a hand-edited or
  template-drifted `hook.sh` warns separately ("differs from this dira's
  template"); an unparseable version pin warns; any requested harness whose
  config file is *present* but not fully wired (unparseable JSON, or missing
  portable hook entries) warns, naming the file and the event count — a
  harness with no config file at all is not a warning, because a repo may
  deliberately wire only one of `cloud_init::CLOUD_WIRABLE`. Every warning
  remedy names `dira onboard` first, `dira cloud init` as the narrower
  alternative. A parseable pin older than the running binary then warns
  (".dira/bootstrap.sh pins vX, behind this dira vY"), remedy
  `dira cloud refresh` (or `dira onboard`) — see Overview. With no pin there
  is no lag verdict: no `.dira/` skips, and a missing `bootstrap.sh` is the
  missing-scripts warning. Otherwise it is `ok`, naming the pinned version;
  when the pin is newer it says so too and stops there, since a pin only
  ever moves forward and an older `dira` has nothing to contribute. A `.gitattributes` that is missing or stale is also folded
  into the `ok` summary as a trailing note rather than a warning: it only
  affects Windows checkouts.
- Three `update.*` checks answer whether self-update is actually taking effect,
  which the passive notice cannot: that only escalates on failures the counter
  saw. `update.rollback` reports a leftover `.dira*.old.restore.<pid>` sidecar,
  written only by the rollback path, so its presence proves a swap completed and
  was undone. `update.shadowed` reports an install directory that is not where
  the running `dira` came from. An earlier `PATH` entry shadows the updated
  binary. `update.failures` reports the counter, at the passive notice's own
  threshold rather than a second copy of it. Together they are the manual
  diagnosis from the #113 report.
  Three ids rather than one because they can co-occur and a check reports a
  single level: bundled, a machine with both a rollback and a shadowing PATH
  entry would be told about the rollback, act on it, and only meet the shadowing
  on the next run. That is the two-round diagnosis they exist to end. Adding
  ids is free under the schema rule above; growing one id's meaning is not.
  None ever returns `fail`. They share one `UpdateFacts` gather, and reuse
  `update::replace`'s own PATH-entry probe and sidecar listing rather than
  re-deriving either, so they cannot disagree with what the updater does.
- `otel.receiver` reports whether harness telemetry arrives and whether each
  forward target takes it. Off is a skip, because off is the default. It never
  fails: capture does not depend on telemetry.
- `zavet.spec_sources` reports whether the repo's spec-driven frameworks are
  linked to zavet. It `skip`s outside a git repo and when the repo has no
  `.zavet/` (nothing to judge). It `warn`s when a framework is on disk (a `stat`
  probe) but no `spec-source:` line in `.zavet/config` declares it, with
  `dira onboard` (or `/zavet:spec-adopt` in Claude Code) as the remedy, and when
  dira's index holds units that came back `unresolved` from the plugin. Otherwise
  it is `ok`. Its gather is `stat`, one config read and one read of the local
  index: it never runs the plugin and never writes (DIRASH-0022), so
  "unresolved" is the daemon's last captured verdict, not a fresh resolve.
- `--probe` runs last and only on request. It spawns a child and writes+deletes
  a row, so keeping the default side-effect-free is what makes a bare
  `dira doctor` safe for `install.sh` and CI.
- The probe reports the furthest stage reached: spawn failed / child ran but
  could not deliver / delivered and acked but nothing landed. Those three have
  entirely different remedies.

## Interfaces & data

```rust
// cli/dira/src/doctor/mod.rs
pub(crate) enum Level { Ok, Skip, Warn, Fail }   // Ord: Skip < Warn, so a skip
                                                 // can never raise the exit code
pub(crate) struct Check { id, level, summary, remedy, detail }
pub(crate) const CHECK_IDS: &[&str];             // registry order + --check allow-list
pub(crate) async fn run(config: &Config, args: Args) -> i32;   // never Result
pub(crate) fn exit_code(checks: &[Check]) -> i32;

// cli/dira/src/doctor/capture.rs
pub(crate) enum Stage { NotConfigured, Unparseable, DaemonTooOld, ArmRefused,
                        SpawnFailed, ChildFailed, NoRowLanded, Landed }
pub(crate) fn to_check(stage: &Stage, ctx: &Ctx) -> Check;      // pure
pub(crate) fn split_command(cmd: &str) -> Option<Vec<String>>;  // never a shell

// cli/core/src/model.rs
pub const PROBE_SESSION_PREFIX: &str = "dira-probe-";
pub fn is_probe_session(session_id: &str) -> bool;
pub fn probe_hook_payload(session_id: &str, cwd: &str) -> serde_json::Value;

// cli/core/src/protocol.rs — local control protocol, NOT the /contract wire schema
Request::CaptureProbe { phase: ProbePhase }      // ProbePhase::{Arm, Verify}
Response::CaptureProbe(Box<CaptureProbeView>)

// cli/dirad/src/probe.rs
pub const ARM_TTL: Duration = Duration::from_secs(30);
pub async fn arm(state) -> Response;
pub async fn verify(state, session_id, wait_ms) -> Response;
pub fn admit(state, session_id) -> Result<(), String>;   // the ingress guard
pub fn note_landed(state, session_id);                   // called by the writer
```

`doctor::run` returns `i32`, never `Result`. An `Err` out of `main` exits 1,
which is doctor's "warnings" code, so a broken probe could otherwise
masquerade as a warning to an install script. The signature is what enforces it.

`--json` carries its own `schema` integer (currently `1`), deliberately not
`dira_contract::SCHEMA_VERSION`: doctor is a local CLI interface, not the
drift-gated attestation wire. Adding a check id, a `detail` key, or a top-level
field is additive and does not bump it; removing or renaming a field, or
changing what a level means for an existing id, does.

## Invariants

- **Absent evidence is `skip`, never `fail`.**
- **doctor reports, it never repairs.** There is no `--fix`.
- **`daemon.reachable`'s `Denied` arm never advises a bare `dira daemon start`.**
  Pinned by a unit test; unreachable from CI on every platform we build on.
- **The daemon mints the probe session id, never the CLI**, and admits it only
  while its own arm is live and unexpired.
- **The daemon never spawns the probe child.** It may be the elevated process,
  and a forked child would inherit that token. The probe would pass on
  exactly the machine the bug is on.
- **`verify` reaps unconditionally**, including on the failure path.
- **Every `Store` read filters the reserved prefix**, except `max_event_id`,
  which is only an upper bound and is documented as deliberately unfiltered.
- **`SessionRegistry::observe` refuses probe rows**, because `partial_rollups`
  ships from the live registry and no SQL filter reaches it.
- **`DIRA_HOOK_PROBE` never writes `hook_health`.** A diagnostic must not
  overwrite the evidence it exists to report on.
- **No `update.*` check ever returns `fail`.** A stale binary is not broken
  capture, and exit `2` is an installer-facing contract meaning it is.
- **`cloud.reachability` never performs its GET outside a detected cloud
  runtime or an explicit `--check cloud.reachability`, and never returns
  `fail`.** The D-0006 exemption is scoped to that one probe, not a general
  license for `dira doctor` to touch the network.
- **The elevation / Administrator advice is windows-only.** A unix
  permission-denied socket is diagnosed by owner and mode, never by elevation.
- **No `cloud.*` or `hooks.scope_overlap` check ever returns `fail`.** Missing
  cloud provisioning, an unreachable cloud, stale `.dira/` artifacts, and a
  double-firing hook are all real findings, but none of them is lost local
  capture — the one thing exit `2` is reserved for.
- **The harness hook contract is otherwise unchanged**: a hook still always
  exits 0 and never writes stdout. Probe mode is the sole exception, and only a
  process `dira doctor` spawned itself can be in it.

## Open Questions

- The `Reach::Denied` and elevated-daemon paths cannot be exercised by CI on any
  platform we build on. `elevation::is_elevated()` gives a runner exactly one
  token. Both are covered by pure judge tests only, following `elevation.rs`'s
  own testability rule, and neither has been verified on a real Windows host.
- Only Claude Code is probed. Gemini, Cursor and Grok are covered by
  `hooks.config`/`hooks.exe_path` but not end to end. Codex and OpenCode are
  absent, although `dira init` wires both: the wiring report reads JSON hook
  files, and theirs are a TOML config and a plugin.
- `install.sh` does not yet key off the 0/1/2 exit codes. Once it does, the
  scheme becomes an external contract and changing a check's level becomes a
  breaking change.
- `daemon.supervision` reports the launchd/systemd agent even when the probed
  socket is a different (e.g. test-isolated) one. Harmless in practice, but the
  two facts are gathered independently and could disagree.
