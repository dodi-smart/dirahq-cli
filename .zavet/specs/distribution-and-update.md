---
title: Distribution and self-update
version: 12
origin: session
verified: false
confidence: high
date: 2026-12-25
paths:
  - install.sh
  - install.ps1
  - cli/dira/src/update/**
  - cli/dira/src/cloud_init.rs
  - cli/dira/src/daemon.rs
  - cli/dirad/src/autoupdate.rs
  - cli/release/**
  - cli/ipc/**
  - .github/workflows/build-release.yml
decisions: [D-0003, D-0004, D-0006, D-0007, D-0008, D-0009, D-0011, D-0013, D-0014, D-0019, D-0021, DIRASH-0022, DIRASH-0024, DIRASH-0029, DIRASH-0031, DIRASH-0038, DIRASH-0048, DIRASH-0050, DIRASH-0072, DIRASH-0073, DIRASH-0074, DIRASH-0075]
checks:
  - tampered, unsigned, replayed and half-uploaded releases are refused :: cargo test -p dira-release
  - the post-update steps honour --no-zavet and --no-cloud :: cargo test -p dira --bin dira -- update::tests::post_update_steps_honour_no_zavet_and_no_cloud
  - refresh never creates artifacts and never lowers a pin :: cargo test -p dira --bin dira -- cloud_init::tests::refresh_never_creates_artifacts_and_never_downgrades
  - distinct_event_cwds is most-recent-first and capped :: cargo test -p dira-core --lib -- store::tests::distinct_event_cwds_is_most_recent_first_and_capped
  - cloud refresh bumps an older pin and lists other stale repos :: cargo test -p dira --test cloud_init_e2e cloud_refresh_bumps_an_older_pin_and_lists_other_stale_repos
  - a repo without .dira/ is a silent no-op :: cargo test -p dira --test cloud_init_e2e cloud_refresh_outside_a_wired_repo_is_a_silent_noop
  - a newer pin is left alone :: cargo test -p dira --test cloud_init_e2e cloud_refresh_never_lowers_a_newer_pin
  - update --check --json agrees with the text verdict and always parses :: cargo test -p dira --bin dira -- update::tests::check_json_has_the_documented_shape
  - version --json names both builds and both comparisons :: cargo test -p dira --bin dira -- daemon::probe_tests::version_json_has_the_documented_shape
  - uninstalling or replacing a second copy leaves the main install's service and daemon alone :: cargo test -p dira --test install_sh_e2e
  - every release job works on the commit that was checked :: cargo test -p dira-release --test release_workflow
  - daemon status --json keeps the install.sh running contract :: cargo test -p dira --bin dira -- daemon::probe_tests::status_json_has_the_documented_shape
---

## Overview

How a stranger gets `dira` onto a machine and how it keeps itself current:
a `curl | sh` installer (macOS/Linux/WSL) and an `irm | iex` PowerShell
installer (native Windows), both served from the landing site, GitHub
Releases as the only artifact source, and an in-binary updater that swaps
both executables and restarts whatever is supervising the daemon.

## Behavior

- **What counts as a release (DIRASH-0073).** `build-release.yml` uploads
  `release-manifest.sig`, then `release-manifest.json`, after everything else.
  `resolve` ignores a release without them. `dira_release::verify` then needs
  an Ed25519 and an SLH-DSA signature from one pinned key, and a manifest for
  the version asked for. `--check` goes through the same path, so it never
  announces something the update would refuse. With no pinned key (the state
  until the owner adds one) every release is refused.
- **Major versions.** `--auto` resolves inside the installed major and never
  leaves it. A hand-run update asks, refuses without a terminal, and takes
  `--allow-major` as a yes. The installers refuse to replace another major's
  binaries without `--allow-major`/`-AllowMajor`. With it, they stop the old
  daemon and remove its service through the old binary, and start a daemon of
  the new version if one was running, whatever the service flags say.
- **A service belongs to the install it starts.** dira stops and removes a
  service by name, so a second copy would take the main install's. Both
  installers therefore read the service first, in `--uninstall` and in
  `--allow-major`, and leave one alone that starts a `dirad` in another
  directory. The settings folder that `dira config path` prints gives the
  service's name; the version number does not, because a prerelease of 1.x can
  still be numbered 0.x. They ask without `DIRA_CONFIG_DIR`, which moves the
  settings and not the service. "Another directory" means another place on disk,
  not another spelling of the same one: a relative path, a symlink, a junction or
  a different letter case is still the same install.
- **A daemon belongs to the directory it runs from.** `dira daemon start` runs the
  `dirad` beside it whatever service is registered, and `dira daemon stop` stops
  whichever one runs. So both installers look at the file of the running daemon
  first, and stop it only if that is in the directory being removed or replaced,
  no matter who has the service. On Windows a busy or elevated daemon does not show
  its file; there it counts as this directory's if the `dirad.exe` in it is in use.
  A dira before 0.12 cannot say which daemon runs.
  It still gets a plain `daemon stop`, except beside another copy's service: there
  its own daemon is left running.
- **Installing a copy gives it the service.** That is the default of DIRASH-0051,
  also for a second copy. `--no-service` leaves the service where it is.
- **One commit per release.** `resolve` refuses a tag on a commit that was never
  merged. Every later job checks out the commit it looked at, not the tag, which
  can be moved while the workflow runs.
- **What gets signed.** The `sign` job signs the archives that the build jobs
  of the same run hand to it, never the release's copies, which anyone who can
  write to the release could replace. It then downloads those copies and
  publishes the manifest only if they match it.
- **Taking a release off offer fails loudly.** A rebuild first deletes the
  manifest, and a GitHub call that fails there fails the job, so no archive is
  replaced under a manifest that is still on offer.
- **Only release builds update (DIRASH-0074).** `dira_core::RELEASE_BUILD` is
  set by the release workflow alone. `--auto` also does nothing in a named
  instance (DIRASH-0072), whose binaries belong to the default one.

- **Background auto-update (DIRASH-0050).**
  - **Schedule.** `dirad` spawns a detached, windowless `dira update --auto`
    10 min after start, then every 6 h ± 30 min. Output goes to
    `logs/update.log`, capped at 1 MiB.
  - **Work.** The CLI does all of it through the ordinary update path. It acts
    only on a strictly newer release that is not in `update.skip_version`,
    under an `update.lock`, and is a no-op when `update.auto = false`,
    `DIRA_DISABLE_AUTOUPDATE` or `CI` is set, in debug builds, and on dev
    installs.
  - **Surviving the restart.** The updater outlives the daemon it restarts:
    its own process group on unix, `KillMode=process` in the systemd unit,
    and `CREATE_BREAKAWAY_FROM_JOB` (with fallback) on windows.
- **Channel.** `--channel`, else `update.channel`, else stable. In background
  mode only, an unset knob falls back to the installed version's channel, so a
  prerelease install keeps following prereleases. An explicit `--channel` is
  persisted. The installers write `update.channel` on every install.
- **Installers record a chosen channel.** They write `update.channel` only when
  a channel was passed (`--channel`/`--prerelease`/`DIRA_CHANNEL`). Otherwise
  background updates follow the installed version's own channel, so a pinned
  prerelease keeps following prereleases. `dira update` keeps its backups and
  the `--rollback` copy in one owned directory, `bin_dir/.dira-update/`.
  Uninstall removes it, along with the `.old.<pid>` rename-aside files the
  installers share with the updater (D-0003).
- **Rollback.** After every successful update the replaced binaries are kept as
  `.dira-update/{name}.prev`. `dira update --rollback` swaps them back (rename-only),
  restarts the daemon, and records the version it left in
  `update.skip_version`. A rollback can itself be rolled back.

- `install.sh` detects OS/arch, resolves a version, downloads the archive and
  the release manifest, checks the sha256 it lists, then installs both binaries atomically. It
  never edits a dotfile, never installs a service unless asked, and makes no
  network call beyond the artifact host. On WSL it prints a note pointing
  native-Windows users at `install.ps1`; on a native-Windows shell it errors
  toward `install.ps1` (D-0010: no Windows branch in the POSIX script, ever).
- `install.ps1` mirrors install.sh section-for-section: PowerShell 5.1 floor,
  truncation-safe all-functions layout, mandatory `Get-FileHash` verify,
  same-dir staged swap that renames a locked running exe aside first
  (D-0003), dev-install refusal (D-0004), user-scope PATH via
  `[Environment]::SetEnvironmentVariable` (never `setx`), default bin dir
  `%USERPROFILE%\.local\bin`.
- **The service handoff.** Neither installer registers a launchd/systemd agent
  or a scheduled task silently. When a terminal exists, both *ask*, and install
  it on yes. install.sh reads `/dev/tty` rather than stdin. Under
  `curl … | sh` stdin is the script being read, which is why the script used to
  claim it could not ask at all; install.ps1 gates on
  `[Console]::IsInputRedirected`/`IsOutputRedirected` and its own `$Host.UI`.
  With no terminal, or under `--no-interactive`/`-NoInteractive`, the
  historical hands-off behaviour is unchanged. install.ps1's Administrator
  branch keeps precedence and never prompts: a service installed from an
  elevated shell is the broken setup that branch exists to warn about
  (DIRASH-0029).
  Both installers decide the service question **before** touching the daemon
  at all, then take exactly one of three arms: want-service (flag or a "yes"
  answer) does a best-effort, silent `dira daemon stop` followed by
  `dira daemon install`; otherwise a daemon that was already running gets
  restarted; otherwise `--daemon`/`-Daemon` starts one. The old
  restart/start-then-install ordering left a freshly-installed launchd
  (`KeepAlive=true`) / systemd (`Restart=always`) / scheduled-task service
  racing an already-live bare process for D-0009's single-instance
  control-socket flock. Both sides lose the race in turn and respawn
  indefinitely. Deciding the question first and taking a single arm removes the
  race rather than papering over it; the silent best-effort stop is deliberate,
  since "nothing was running" is not a warning-worthy outcome there, only a
  failed *install* is.
  `dira daemon install` now does the stop **itself**, and waits for the process
  to exit. The pre-stop used to live in three callers, the onboard step and
  both installers, and not in the fourth, so a bare `dira daemon install` on a
  machine with a hand-started `dirad` walked straight into the flap, which is
  the documented path anyone following the old `daemon start` advice was on. It
  stops only a daemon nothing is supervising; stopping a supervised one would
  just make its supervisor restart it mid-install. The installers keep their
  own best-effort stop because they may be driving a binary older than this.
  Unix `stop` confirms the exit rather than assuming it: SIGTERM, wait for the
  process, escalate to SIGKILL, wait again, and only then release the pidfile
  and socket. It previously signalled, unlinked both immediately and printed
  "stopped". So even the callers that did pre-stop were racing the guard, and
  unlinking the socket under a live daemon made it worse. D-0019's directive is
  not platform-scoped; unix was exempt only because the flock makes a duplicate
  *safe*, which is not the same as unnecessary. A stop that cannot confirm exit
  is a hard error naming the pid, and `install` refuses rather than registering
  a service over it.
  "Confirmed exited" means the *process* is gone, and `kill -0` does not answer
  that. It answers whether the pid still exists, which stays true for a zombie
  until its parent reaps it, force-kill included. `dira daemon start` orphans
  `dirad` onto pid 1, so on a container whose pid 1 is not a reaper (`tail -f
  /dev/null`, the shape CI container jobs use) an exited daemon read as alive
  forever and `stop` burned its whole budget before refusing. A zombie is
  exited for every purpose here. The kernel closed its fds, so the flock and
  socket are already free. So the liveness probe checks for it: `/proc` on
  Linux (no subprocess, and the musl/BusyBox images are where this bites),
  `ps -o state=` on macOS, which cannot be the single implementation because
  BusyBox `ps` has neither `-p` nor `-o`. A probe that cannot answer reports
  *alive*: absence of evidence is not exit, and over-reporting exit is the one
  direction D-0019 forbids.
- **Next steps are one command.** Both installers end on `dira onboard`. The
  previous three-line block (`--version` / `daemon start` / `status`) omitted
  `dira init`, so following it produced a daemon that captured nothing, and it
  recommended `daemon start`, which takes the control socket and blocks the
  `daemon install` the user actually wanted (D-0009).
- Both installers make the same best-effort `dira daemon` calls around the
  swap (`status`, `stop`, `restart`, `uninstall`) and ignore their failures.
  install.sh neutralises them with `|| true`; install.ps1 routes every one
  through `Invoke-BestEffort`, which is not merely `|| true` in PowerShell
  clothing. It also drops `$ErrorActionPreference` to `Continue` for the
  duration of the call, because Windows PowerShell 5.1 converts a *redirected*
  native command's stderr into error records that are terminating under
  `Stop`. `dira daemon uninstall` shells out to `schtasks`/`reg`, which
  print `ERROR: ...` whenever there is nothing to remove. Before that, the
  call threw on every clean machine, its exit code was never read, and the
  scheduled-task teardown always fell through to its fallback branch.
- Target selection is deliberately coarse: macOS maps to one universal
  binary regardless of arch, Linux to `${arch}-unknown-linux-musl`, Windows
  to `${arch}-pc-windows-msvc` zips. There is no arch branch on macOS and no
  libc probe on Linux (D-0002/D-0010).
- Version resolution has two paths. Unauthenticated scrapes `tag_name` with
  grep/sed and constructs asset URLs without `jq`. Authenticated (a token in the
  environment) resolves asset ids via `jq` and fetches with
  `Accept: application/octet-stream`, because `browser_download_url` is not
  bearer-fetchable on a private repo. Now that the repo is public the
  unauthenticated path is the one real users take; a token is worth setting
  only to lift GitHub's 60 req/hr per-IP anonymous rate limit, which is the
  failure the installer's error text points at.
- `dira update` resolves → downloads → verifies → swaps → restarts, then
  asserts the installed binary reports the expected version. `--check`
  resolves only and exits 0 in every non-error case, including offline, so it
  is safe in a script. A resolve is one API call almost every time. When the
  newest release does not fit (incomplete, or another major) it looks through the
  300 newest, 100 at a time, so it never makes more than four.
  `--check --json` (`--json` requires `--check`) prints
  exactly one object on stdout in every case, a failed resolve included, so a
  script can parse stdout unconditionally; it still exits 0. Its `status` is
  the same three-way `compare_versions` verdict the text line words
  (`available` / `up_to_date` / `ahead`), plus `error`:

  ```json
  {
    "channel": "stable",
    "current_version": "0.11.1-develop.2",
    "error": null,
    "requested_version": null,
    "resolved_version": "0.11.0",
    "status": "ahead",
    "update_available": false
  }
  ```
- After a successful swap-and-restart, `dira update` also spawns the freshly
  installed `bin_dir/dira cloud refresh --after-update` (DIRASH-0038): it
  refreshes the *cwd repo's* committed cloud wiring (`.dira/hook.sh` +
  `.dira/bootstrap.sh`'s pin, and any harness config already wired) up to the
  new version, and lists (never writes) other repos the local event log has
  seen that still pin an older dira. `dira cloud refresh` is also a standalone
  command — run it by hand any time. Both only ever touch a repo whose
  `.dira/` already exists (never create it — that's `dira cloud init` /
  `dira onboard`'s job) and never lower a pin newer than the running `dira`.
  `--no-cloud` skips the step on `dira update`; under `--after-update` a
  failure is one printed line, never a non-zero exit — a step glued to every
  update must never turn its success into a failure over something as
  recoverable as running `dira cloud refresh` by hand later.
- Every network step is time-bounded, both by inactivity and by total
  duration, and the artifact download is also retried and size-capped. The
  download makes up to 4 attempts on a 500ms-seeded ladder capped at 4s,
  retrying transport failures, timeouts, 5xx and 429 (honouring `Retry-After`,
  itself capped);
  a 4xx is **never** retried, because it is deterministic. The 404 keeps its
  "asset not found on that release" wording and fails on the first attempt.
  Two independent time bounds apply: a client-wide 30s `read_timeout` (an
  *inactivity* timeout. It resets on every read that makes progress, shared
  safely across every call regardless of payload size) catches a connection
  that has genuinely stalled, while each per-request `.timeout()` is a
  *total* backstop: 30s for the small JSON API calls, 600s for the archive
  download. It is sized per call because a tiny JSON response and a ~20MB
  artifact want very different budgets. Both sit behind a shared 10s
  `connect_timeout`.
  The 600s download backstop is deliberately generous (comfortably covers a
  ~20MB artifact down to ~0.3 Mbps): it used to be the *only* bound, at 120s,
  which was the regression. `reqwest`'s per-request `.timeout()` covers the
  whole request including the body read, so any working link slower than
  ~1.4 Mbps blew that budget on every one of the 4 attempts and failed
  deterministically, even though nothing had actually stalled. The
  `read_timeout` addition is what now catches a genuine stall quickly (30s)
  while the backstop only fires on the pathological case a `read_timeout`
  can't (a trickle just fast enough to keep resetting it).
  Both installers already retried (`install.ps1`'s 3-attempt loop,
  `install.sh`'s `curl --retry 3`); the updater was the one downloader that
  did not, so a single mid-stream abort, routine on a lossy or
  TLS-inspecting corporate link, failed the whole update. This is not
  platform-specific: it fails identically on macOS, Linux and Windows.
  The manifest and its signatures ride the same ladder with a per-attempt timeout
  sized to a few KB rather than to the archive, so a stall there costs
  seconds, not minutes.
  A declared `Content-Length` over 200MB (10x the ~20MB largest real
  artifact) is fatal and never retried, before a single body byte is read.
  The body is buffered in memory, and the size cap is what bounds that rather
  than wall clock alone. A response with no declared length still passes, since
  a proxy may drop the header, but it is counted as it arrives and is fatal
  once it is past the cap. The manifest and its signatures have a cap of 1 MiB,
  and are read before anything about the release has been verified.
  **Both** network hops ride this ladder. `resolve::gh_get` used to be bounded
  by a timeout and never retried, so a transient abort on the resolve hop
  failed the whole update. That is the same stranded state one step earlier.
  It runs on `Policy::api()` (3 attempts, 30s per attempt): fewer than the
  download's four because it is a small JSON GET that also runs on
  `--check`'s foreground path, where a long ladder is worse than a miss. It
  is the hop most exposed to a 429, anonymous API calls being capped at
  60/hr per IP.
  The retried unit is "request **and** fully read the body", not "send the
  request": the reported failure comes from the body read, after `send()`
  has already returned `Ok`, so a driver wrapped around `send()` alone would
  not retry the failure it exists for. One driver, `retry::with_retry`, serves
  both hops; the status→error mapping stays per-caller, which is what keeps the
  download's bespoke 404 text and the API hop's typed `Unauthorized` intact. A
  4xx stays fatal, so the authenticated→anonymous token fallback is unaffected.
  The ladder itself is `dira_core::sync::Backoff`, shared with the daemon
  (DIRASH-0031); the attempt budget stays with each caller.
  *Known gap:* the body is buffered whole up to that cap, so a
  retry re-pulls the entire archive rather than resuming with a `Range` request
  (#116: deliberately not taken. The retry already makes the reported incident
  invisible, and streaming-to-file is what the size cap and the sha256 gate
  currently rest on).
- A failed `dira update` is recorded, not just returned, **except** for a
  deterministic, permanent-by-design refusal (the D-0004 dev-install guard, or
  an implicit channel downgrade), which never counts. Those two error paths
  are tagged with an internal `Refusal` marker `update::run` downcasts for,
  because no amount of retrying `dira update` changes their answer. Only the
  user acting on it does (`--force`, `--version`, `--channel`). Before this, a
  `just install` contributor who ran an ordinary `dira update` against their
  dev symlink got the refusal *and* a bumped failure counter, and two such
  runs alone triggered the escalated notice below for a condition retrying
  could never resolve. Every other failure still counts. The passive notice's
  cache carries this consecutive-failure count next to the resolve half, and
  after 2 (countable) failures the notice escalates from "run `dira update`"
  to naming how many attempts failed. The two halves are independent on
  purpose: a resolve that succeeds says nothing about whether installing
  works, and that exact combination, a healthy check advertising a version
  every update attempt fails to install, is what let a user lose a week to a
  retryable blip with no signal anywhere. The count survives
  `write_sentinel`'s TTL rollover, or it would silently un-escalate about once
  a day. Writing happens only in `update::run`; the foreground notice path
  stays read-only and network-free per D-0006. The passive notice's own
  dev-build suppression (`notice::is_dev_build`) canonicalizes the running
  executable's path before checking for a `target/{release,debug}` ancestor.
  `current_exe()` does not canonicalize consistently across platforms (notably
  macOS), so without this a symlinked dev install could pass D-0004's own,
  more precise PATH-entry check unnoticed by this cheaper heuristic and still
  get nagged.
- Every comparison of a resolved release against the **running** version goes
  through `resolve::compare_versions` (SemVer 2.0 §11), never string equality.
  Three callers share it: `--check`'s message, the passive notice, and the
  downgrade guard. An unorderable version means "make no claim", never
  "different, therefore newer". Being *ahead* of a channel is a normal state,
  not an upgrade: a prerelease against the stable channel reports up to date
  (`--check` names the channel head it is ahead of; the passive notice stays
  silent, since it fires on ordinary commands).
- A `GH_TOKEN`/`GITHUB_TOKEN` the API **rejects** is never fatal, in any of the
  three code paths that read it (`install.sh`, `install.ps1`, `dira update`).
  On a public repo a token is purely an optimization: it lifts GitHub's
  60 req/hr anonymous per-IP limit and nothing else. So a 401 drops the token,
  warns once on stderr, and resolution continues anonymously. An expired or
  wrong-account token exported in a user's shell is common and has nothing to
  do with dira; before this it made the product uninstallable and
  un-updatable. Dropping the token (rather than retrying the one call) is what
  also moves the *download* off the authenticated asset-id path, which would
  otherwise resend the same rejected bearer. Only 401 is recoverable. A 404 or
  a 5xx stays fatal rather than being retried as if it were an auth problem.
- Daemon restart covers launchd, systemd-user, and pidfile supervision. The
  running daemon reports its own pid over the socket, so a missing pidfile is
  not a dead end.
- Every one of those probes dials the control socket, so they all depend on
  client and daemon resolving the same path with no coordination, hence the
  fixed per-user socket location (D-0008). `dira daemon restart` (and the
  restart inside `dira update`) detects a bare pre-D-0008 daemon still bound
  to the old `$TMPDIR` socket, kills it, removes its socket and pidfile, and
  starts a fresh daemon on the fixed path, rather than treating it as
  `NotRunning` and no-op'ing. If its pid can't be determined, restart errors
  with manual instructions instead of starting a second daemon beside it.
- `dira daemon status` exits 0 when any daemon is running: healthy,
  degraded, or still on the legacy socket. It exits 1 when none is;
  `install.sh` keys its post-upgrade restart decision off that exit code, so
  a legacy daemon must count as "running" (a restart will migrate it) rather
  than "down" (which would make install.sh skip the restart and strand it).
  `--json` prints one object (`running`, `state`, `degraded`, `socket`,
  `legacy_socket`, `supervision`, `supervision_label`, `daemon`) and keeps the
  same exit code. `state` is `up` / `unexpected` / `legacy` / `denied` /
  `busy` / `down`: a refusing daemon is `denied`, never `down` (D-0016).
- `dira version --json` prints one object with the same facts as the text:
  this CLI's `version` and `schema_version`, `daemon_state`, the daemon's
  self-report under `daemon` (or `null`), `legacy_socket`, and the two
  comparisons the text warns about, `version_skew` (bool) and
  `store_divergence` (`{cli_db_path, daemon_db_path}` or `null`). A daemon too
  old or too absent to say yields `false`/`null`, never an invented finding:

  ```json
  {
    "daemon": { "version": "0.11.0", "schema_version": "1.8.0", "pid": 4242,
                "uptime_seconds": 3600, "db_path": "/Users/u/.local/share/dira/dira.db",
                "http_ingress_error": null, "control_channel_warning": null,
                "storage_warning": null },
    "daemon_state": "up",
    "legacy_socket": null,
    "schema_version": "1.8.0",
    "store_divergence": null,
    "version": "0.11.1-develop.2",
    "version_skew": true
  }
  ```
- Every `--json` above follows `dira doctor --json`'s stdout rule
  (DIRASH-0022): stdout carries exactly one object. The hook breadcrumb stays
  on stderr and the passive update notice is skipped. Keys are snake_case and
  additive-only: a new key is free, a rename or removal breaks scripts.

## Interfaces & data

- `install.sh` is configured entirely by `DIRA_*` environment variables and
  flags of the same name; flags win. `DIRA_BIN_DIR` is shared with the
  `justfile` on purpose so the dev and released paths agree on one location.
- Release artifacts are `dira-v<version>-<target>.tar.gz` (unix) or `.zip`
  (windows) with a **flat** root (`dira`/`dirad`, or `dira.exe`/`dirad.exe`,
  at top level) plus `dira-v<version>-<target>.sha256`. The `v` keeps 0.x
  updaters off 1.x archives (DIRASH-0072). The digests used for verification are
  the manifest's; the `.sha256` files feed `checksums.txt` and an unpinned cloud
  bootstrap. That is an
  extension-less base name, containing one `sha256sum`-style line per asset
  produced in that job. Consumers must select the line whose filename field
  matches the archive, not line 1.
- `cli/dira/src/update/` splits into `resolve` (API, channels, semver),
  `artifact` (target detection, download, checksum, extract), `replace`
  (install discovery, atomic swap, rollback), and `notice` (the passive
  update-available line).
- The archive is hashed by streaming it through a 64 KiB buffer into the
  sha2 hasher: sha2 0.11 (digest 0.11) dropped the hasher's `io::Write` impl,
  so `io::copy` is no longer available. Constant-memory either way.
- TLS uses aws-lc-rs and offers X25519MLKEM768 first (DIRASH-0075). It validates against roots
  compiled into the binary, not the host trust store, per D-0011. That is
  what keeps the static musl artifact self-sufficient on an unknown host.
- Extraction shells out to `tar -xzf` on unix rather than vendoring
  `tar`+`flate2`; `tar` is already a hard requirement of the installer. On
  windows the updater uses the `zip` crate (target-gated dep). There is no
  guaranteed tar on constrained images, and the archive contents are
  restricted to the two expected binary names (zip-slip guard).
- Daemon supervision spans launchd, systemd-user, a windows per-user logon
  task, the HKCU Run key, and pidfile (DIRASH-0048).
  - The task is registered from XML (`schtasks /Create /XML`, UTF-16 with a BOM).
    It names the current user in the trigger and the principal (no admin),
    starts on battery and keeps running when unplugged, has no execution time
    limit, restarts on failure every minute, and is hidden.
  - If the task cannot be registered, the Run key is written and `dirad` is
    started at once.
  - `Supervision::RunKey` is its own variant: restart stops the process and
    spawns the replacement directly.
  - `dirad` is a windows-subsystem binary, so neither path opens a console
    window.
  - Windows stop is graceful `Request::Shutdown` over the control pipe,
    escalating to `taskkill /F`, with exit confirmed by `tasklist` (D-0019).
    `dira daemon stop` and `uninstall` apply it to task- and Run-key-launched
    daemons too, and `install` stops one before re-registering, so the new
    binary is what starts.

## Invariants

- `dira update` may refresh the zavet *plugin* (machine scope, the blast radius
  it already has) but never a repo's adapters or git hooks (DIRASH-0024). It may
  also refresh dira's own generated `.dira/` cloud-wiring artifacts in the cwd
  repo the update was run from (DIRASH-0038) — but only when they already
  exist (never creates them), only upward (never lowers a pin), via the
  freshly installed binary (not the old process — see the next bullet's
  D-0003 note applied to this step too), and opt-out (`--no-cloud`). It never
  touches zavet adapters/hooks and never writes to any *other* repo — other
  repos the local event log has seen are only listed, read-only. Beyond that
  one cwd repo's own `.dira/`, no cwd is resolved anywhere in this path.
- The plugin refresh runs only inside the successful swap-and-restart arm: never
  on `--no-restart`, never on `--check` (D-0006 keeps that path free of network
  I/O), and never after a rollback. A rolled-back machine must not come out of
  an update with a bumped plugin.
- An update never *installs* a plugin the user never asked for. Absent or
  inconclusive detection is a silent no-op.
- The installers prompt only where a terminal exists, and a non-interactive
  run is byte-for-byte the behaviour that shipped before the prompt existed.
  `install.sh`'s single prompt helper is `_confirm <prompt> [default]
  [notty]`: it reads from `/dev/tty`, never stdin (under `curl | sh` stdin is
  the script being read, so testing or reading it is meaningless. `/dev/tty`
  is the controlling terminal regardless of how stdin is plumbed). It answers
  immediately, without ever touching `/dev/tty`, when
  `no_interactive=1`, `! _is_tty` (`[ -t 1 ]`), or `/dev/tty` is unreadable,
  in which case it returns `notty`'s answer (default `yes`). `default`
  (default `no`) is separately the answer to a bare Enter once a real prompt
  is shown. The two knobs are deliberately independent, not one shared
  fallback: a scripted `--uninstall` wants unattended runs to proceed
  (`_confirm`'s own default call has `notty=yes`), and the service
  no longer prompts at all (DIRASH-0051): the per-user service is installed by
  default, terminal or not, unless `--no-service`, `--no-daemon`,
  `--no-interactive` or `CI=true`. With a terminal the installer then runs
  `dira onboard` itself. Every call site is a single
  `_confirm` invocation; there is no second hand-rolled `/dev/tty` read
  anywhere in the script.
- Checksum verification is mandatory and has no override flag. An
  unverifiable download is a pipeline bug, not a user decision.
- The binary being replaced is never opened for writing, only renamed onto
  (D-0003). Staging happens inside the destination directory so the rename is
  same-filesystem and therefore atomic.
- `dirad` is replaced before `dira`, so an interrupted update leaves the
  version skew that `dira version` already warns about, rather than a
  new CLI silently driving an old daemon.
- Neither the installer nor the updater will overwrite a development install
  (D-0004).
- The update check never performs network I/O on the foreground path
  (D-0006), and its notice goes to stderr so piped output is unchanged.
- `dira update` never installs a version older than the running one unless
  `--version` asked for it by name. The channel-resolved path refuses with
  both escape hatches spelled out; `--force` does not override it (that flag
  means the D-0004 dev-install guard and nothing else). Without this the
  notice and `update` disagreed: the check offered stable `0.1.0` to a
  `0.1.1-develop.1` build and the command carried the downgrade out.
- The post-swap `dira --version` probe retries on `ETXTBSY`. This is the
  *other* ETXTBSY, distinct from D-0003's "never open the destination for
  writing": Linux also refuses to **exec** an inode any process holds open for
  writing, and staging plus a concurrent fork elsewhere in the process creates
  exactly that window. Rename discipline cannot prevent it; a bounded retry
  can.
- The control socket is never resolved through `$TMPDIR` (D-0008): it differs
  per process, so a client and a healthy daemon would silently miss each
  other and the daemon would present as "down".
- A successful `install.ps1` run leaves `$LASTEXITCODE` at 0. That is set
  explicitly as the file's last statement, not merely "0 or untouched". The
  script signals failure by throwing, never through an exit code, so any
  non-zero code it leaves behind is spurious. This is not cosmetic: GitHub
  Actions ends every `shell: powershell` step with `exit $LASTEXITCODE`,
  which is how a
  `-Uninstall` that printed every success message and removed both binaries
  still failed both Windows smoke legs of the v0.1.1-develop.1 release.
- Any caller comparing `$LASTEXITCODE` must test `Test-Path variable:` first,
  the way GitHub's own wrapper does. `$null -ne 0` is **TRUE** in PowerShell, so
  a bare `if ($LASTEXITCODE -ne 0) { throw }` fires after a script that ran no
  native command at all and therefore never created the variable. The smoke
  assertions in `build-release.yml` shipped without that guard and failed both
  windows legs of v0.1.1-develop.2 on a *successful* fresh install. That is
  the same null trap the #58 note in that file already warned about.
  Normalising inside `install.ps1` and guarding in the caller are both
  needed: one keeps the contract true, the other survives an older or
  truncated script.

## Open Questions

- `--bin-dir` does not isolate the daemon restart: supervision detection
  probes the instance's label, so updating a secondary
  install still restarts the machine's daemon. Should `--bin-dir` imply
  `--no-restart` unless it matches the directory the running daemon was
  launched from?
- The gnu Linux targets are dropped rather than deprecated over a release or
  two. If a musl-specific problem surfaces (DNS resolution differences, the
  allocator under sustained load) there is no published fallback artifact.
- Windows arm64 now builds and smokes natively on `windows-11-arm` (D-0014),
  closing the "ships untested" gap; the exes are still unsigned (Authenticode
  remains a follow-up. Unsigned logon-task daemons are prime AV
  false-positive material), and the XML logon task + HKCU-fallback path
  still needs validation on a real standard-user Windows account (Parallels
  runbook, plan 2026-11-09 Phase 0).
- The Windows binaries link the MSVC CRT **statically** (`.cargo/config.toml`,
  `-C target-feature=+crt-static`), so they need no VC++ Redistributable on the
  target host. This closes #60 and puts Windows on the same footing as the
  other targets: static musl on Linux (D-0002), bundled TLS roots (D-0011).
  The artifact carries what it needs rather than depending on the host.
  A build-release step asserts the binaries import neither `VCRUNTIME140` nor
  `api-ms-win-crt-*`, because nothing else can catch a regression: every GitHub
  Windows image ships the redistributable, so the smoke legs would stay green
  while shipping a binary that dies at process start on a clean box.
