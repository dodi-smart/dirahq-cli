---
title: Daemon startup and ingress lifecycle
version: 11
origin: session
verified: false
confidence: high
date: 2026-12-31
paths:
  - cli/dirad/src/lib.rs
  - cli/dirad/src/control.rs
  - cli/dirad/src/refused.rs
  - cli/core/src/store/compat.rs
  - cli/dira/src/daemon.rs
  - cli/core/src/config.rs
  - cli/core/src/instance.rs
  - cli/core/src/process.rs
  - cli/ipc/**
decisions: [D-0008, D-0009, D-0014, D-0016, D-0019, DIRASH-0048, DIRASH-0072, DIRASH-0080, DIRASH-0086, DIRASH-0105]
---

## Overview

How `dirad` comes up: which entry points it binds, in what order, what
happens when one of them cannot bind, and how it refuses to run twice. The
ordering is not incidental. It decides whether a failing daemon can still be
diagnosed.

The control channel is platform-split behind `dira-ipc`: a Unix domain socket
on unix, a named pipe on windows (D-0014). Everything below about socket
files, `flock`, and stale-path reclaim is the unix arm; on windows the pipe's
`first_pipe_instance` bind is atomically the single-instance guard, and no
filesystem state exists to go stale.

Both arms are **explicitly** permission-gated, and the gate is never inherited:
unix chmods the socket to `0600`, windows creates every pipe instance with a
user-only DACL plus a medium integrity label (D-0016). The channel carries
`Nuke`/`Shutdown`/`IngestHook` with no auth of its own, so that gate is the
whole of its access control. Windows previously passed a NULL descriptor and
inherited the creating token's default, which for an elevated daemon excluded
the interactive user entirely. That was a silent, total capture outage.

## Behavior

- Startup reports the store it opened. `DaemonInfo` carries `db_path` plus a
  `storage_warning` when `project_dirs()` did not resolve and the store fell
  through to `$TMPDIR`. That is a whole capture history somewhere the OS may
  clear on reboot. `dira` compares the reported path against its OWN
  resolution (`store_divergence_line`) because the elevated / service-account
  case is invisible to either process alone: `project_dirs()` succeeds on
  both sides and simply lands in two profiles. Neither condition is fatal.
  The log sink resolves through the same `project_dirs()` and windows nulls
  stdio, so a bail is invisible exactly where it would fire, and an exiting
  daemon respawn-loops (D-0009). Both fields are `#[serde(default)]` for skew.
- `run()` loads config, installs the signal handlers, then binds the control
  channel **before opening the store**. Then it opens the store, builds state,
  answers on the control channel, and binds the loopback HTTP hook ingress.
  Both binds precede hydration, so `Ping`/`Status` answer immediately
  and a status during warm-up reports `hydrating: true`.
- A dira 0.x store is refused before SQLite opens it, and never changed
  (DIRASH-0080). `dirad` then keeps the control channel but serves no store:
  `Ping` and `DaemonInfo` answer, with the reason as `storage_warning`; hooks go
  to the spool; everything else gets the reason as an error. It looks again
  every 5 s and carries on with startup once the file has been moved. `dira`
  makes the same check on its own, so it reports this with no daemon running.
- Control-channel-before-store is load-bearing (D-0019). `Store::open` runs
  `sqlx::migrate!` and can both fail and block, and it used to run *before*
  the single-instance guard. So a duplicate daemon opened and migrated the
  database, and contended for it, before the guard could refuse. That is the
  window in which two processes genuinely hold one database. Binding first
  makes the refusal the earliest, cheapest and only side-effect-free thing a
  duplicate hits, and satisfies D-0009's directive that any startup step
  that can fail must bind after the control socket.
- Nothing accepts on the listener until `serve_control`, which runs right after
  the store is open and before the HTTP bind and the other setup. Hooks that
  arrive during that setup are therefore answered instead of timing out.
- `bind_control_socket` creates the parent directory, takes an exclusive
  non-blocking `flock(2)` on `<sock>.lock` (held for the daemon's lifetime via
  `SocketLock`), then probes an existing socket file by `connect`. A held lock
  or a live listener means another daemon owns it: the start is refused and
  the file is left alone. `ECONNREFUSED` means the file is a leftover from a
  dead daemon and is reclaimed. The flock is what makes the reclaim race-free:
  without it, two daemons racing onto a stale file could both pass the probe
  and the loser's unlink would orphan the winner's fresh listener.
- An ingress port that cannot be bound is **not** fatal. The reason is recorded
  in `AppState::http_ingress_error`, logged at ERROR, and retried in the
  background with exponential backoff (`HTTP_RETRY_BASE` → `HTTP_RETRY_MAX`)
  until the port frees, at which point the ingress starts and the field clears.
- While degraded the daemon answers every control request but captures nothing
  over HTTP hooks. `dira daemon status` renders `up, DEGRADED` plus the reason;
  `dira version` prints a warning line.
- 1.x never looks for, stops or replaces a 0.x daemon: it uses none of its paths,
  and the legacy `$TMPDIR` probe is gone (DIRASH-0072).
- `dirad` writes its own pidfile (`Config::pidfile_path`) right after binding
  the control channel, and removes it on exit only if it still names this
  process. A supervised daemon therefore has one too. `dira daemon stop` stops
  each kind the way it expects: `launchctl unload` for launchd, `systemctl
  --user stop` for systemd, and confirmed-exit `Shutdown`/`taskkill` for the
  windows task and Run key (DIRASH-0048).
- Long-lived children (`dirad` from `daemon start`, the hook shim's autostart,
  the background updater, the update-check refresh) go through
  `dira_core::process::spawn_background`: stdin null, output to a log or null,
  windowless, in their own process group. Both `main`s first call
  `disinherit_std_handles`, which clears the inherit flag on the process's own
  std handles once. Before this, `install.ps1 | Out-Null` and a harness reading
  a hook's stdout hung for as long as the daemon lived (reproduced in the VM
  run, 2026-11-10). `Stdio::inherit()` children are unaffected: Rust hands them
  a fresh inheritable duplicate.
- Every instance (`DIRA_INSTANCE`, or `dirad --instance <name>`) has its own
  socket directory, pidfile, port and service (DIRASH-0072). A registered
  service supervises only its own instance. A daemon
  on its own endpoint (`DIRA_SOCKET_PATH`) is never labelled as service-run,
  and on windows its pidfile sits beside its own `DIRA_DB_PATH`.
- `dira daemon install` refuses on Linux when no systemd user session answers (a
  container, some SSH logins). It asks before it stops or writes anything, and
  names `dira daemon start` instead.
- `dira daemon install` waits up to 10 s for the daemon to answer and says
  so; a slow start is reported, never an error.
- On windows `dirad` is a windows-subsystem binary: it never gets a console
  window, and it attaches the parent's console only for `--version`. Every
  child it spawns is created with `CREATE_NO_WINDOW`
  (`dira_core::process`).
- **No replacement daemon is started until the previous PROCESS is confirmed
  exited** (D-0019), on every windows restart path, bare and scheduled-task
  alike. The sequence is `Shutdown` → wait for process exit → `taskkill /F` →
  wait again → only then start. Failure to confirm exit is a hard error naming
  the surviving pid and the manual command, never a silent extra daemon.
- Exit is decided by the process probe (`tasklist`), never by whether the
  control channel answers. `serve_control` is a detached accept loop nothing
  cancels and the shutdown notify fires only after the response is written, so
  the pipe answers `Ping` for the whole of teardown. "Stopped answering" and
  "exited" are different questions, and the grace budget (15 s) must exceed the
  worst-case teardown (3 s offline beat + 5 s WAL checkpoint) or an orderly
  shutdown gets force-killed mid-checkpoint.
- Teardown logs a final `stopped` line with its total, offline-beat and
  WAL-checkpoint durations. Its absence in a log is itself the signal: the
  daemon was killed before finishing, or is still going.
- `dira daemon status` exits 0 when a daemon is running (healthy or degraded) and
  1 when none is; install.sh keys its restart-after-upgrade decision off this.
  It takes `--json` (one object on stdout: `state` is up, unexpected, denied,
  busy or down) with the same exit code as the text form. `dira version --json`
  reports the same words as `daemon_state`.
- While dirad waits for the OS keychain, `dira daemon status` says since when and
  what to click (DIRASH-0086).
- A socket that refuses the client gets platform-true advice. Only a Windows
  pipe talks about elevation and Administrator terminals (D-0016); a Unix
  socket names its path, owner uid against the caller's, and its mode.

## Interfaces & data

- `bind_control_socket(&Path) -> Result<(dira_ipc::Listener, SocketLock)>` and
  `serve_http_ingress(AppState, String, Duration)` are both public so the
  integration tests in `cli/dirad/tests/startup_binding.rs` drive the real
  code paths rather than a copy. Callers hold the `SocketLock` as long as the
  listener serves; `run()` keeps it as a local until shutdown.
- `Listener::security_degradation() -> Option<String>` reports which level of
  the descriptor fallback the windows bind landed on (labeled → DACL-only →
  default); always `None` on unix. `run()` combines it with the
  elevation advisory into
  `Response::DaemonInfo.control_channel_warning: Option<String>`. `DEGRADED`
  stays reserved for "captures nothing". An elevated but reachable daemon is
  an advisory `note:`, not a degradation.
- `Response::DaemonInfo.http_ingress_error: Option<String>` carries the
  degradation to clients. It is `#[serde(default)]`, so a newer `dira` reading
  an older daemon's reply during a partial update sees `None` instead of a
  parse error. This is local IPC (`cli/core/src/protocol.rs`), not the cloud
  contract. It needs no schema regeneration.

## Invariants

- A full `resync` forgets every acknowledgement: events, artifacts, tokens,
  meetings, knowledge, noted gaps (DIRASH-0079) and quarantined chunks
  (DIRASH-0104). `nuke` forgets the same, from the same list.
- `resync` and `nuke` hold in the middle of a flush too. The answer to a request
  that was on its way does not bring the old cursors back (DIRASH-0105).
- `resync --from <id>` rewinds ONLY the event cursor; the artifact and token
  rowid cursors deliberately stay put (D-0018/D-0020), and the response says so.
  A rewind that under-reports what it moved is the same class of defect as one
  that moves the wrong thing.
- `ResyncQueued` reports the event backlog and the token backlog as separate
  numbers. They are never combined into one counter. A single counter
  spanning two streams is worse than the under-count it would replace.
- A failed backlog count is logged, never collapsed to a bare `0`: silently
  reporting "nothing pending" right after a user asked for a rewind is
  indistinguishable from success.
- The control socket binds first and an ingress failure never costs it
  (D-0009). Every client and supervision probe depends on it.
- The control socket path is never unlinked without first proving nothing
  answers on it, and never outside the `<sock>.lock` flock (D-0009). The
  probe detects a live daemon, the lock serializes the reclaim, and unlinking
  a live path orphans the owner silently.
- The socket path itself is a fixed per-user location, never `$TMPDIR`
  (D-0008), so client and daemon agree without coordination.
- A daemon that cannot do its job never reports as plainly healthy.
- The control channel is permission-gated on every platform, and the gate is
  explicit, never inherited from a process token (D-0016).
- A descriptor failure degrades and is reported; it never fails the bind, and
  it is never silent.

## Open Questions

- The launchd plist still sets `KeepAlive: true`, so a daemon stopped
  deliberately via `dira daemon stop` is respawned. `SuccessfulExit: false`
  would respect an orderly shutdown, but changes restart semantics for every
  other exit path and was left alone here.
- The ingress retry runs forever. A daemon whose configured port is
  permanently owned by something else stays degraded indefinitely, visible
  only via `dira daemon status`. There is no escalation beyond the log line.
