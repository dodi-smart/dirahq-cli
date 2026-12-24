//! Daemon lifecycle: start/stop/status plus OS-service install.
//!
//! For the dev/dogfood loop, `start` spawns `dirad` detached and tracks it with a
//! pidfile; `install` writes a launchd/systemd-user unit (or, on windows, a
//! scheduled task) for persistence across reboots. `restart` (below) builds on
//! both: it works out *how* the daemon is currently supervised, then restarts it
//! the way that supervisor expects.

use crate::client;
use anyhow::{Context, Result};
use dira_core::instance::Instance;
use dira_core::protocol::{Request, Response};
use dira_core::Config;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The pidfile that sits beside a given socket. Unix shape only — a windows pipe
/// endpoint has no filesystem parent to sit beside (see [`pidfile`]).
fn pidfile_beside(sock: &Path) -> PathBuf {
    sock.parent()
        .unwrap_or_else(|| Path::new("/tmp"))
        .join("dirad.pid")
}

/// The pidfile for the configured control endpoint.
///
/// unix: beside the socket, via [`pidfile_beside`].
///
/// windows: `socket_path` is a `\\.\pipe\...` device-namespace path whose
/// "parent" (`\\.\pipe`) isn't a writable filesystem directory, so the pidfile
/// lives under [`Config::runtime_dir`] (the per-user data dir) instead. That
/// directory is shared — there is no per-socket parent for isolation — so the
/// file name carries the endpoint identity: two daemons (or two tests) with
/// distinct pipe endpoints must not fight over a single dirad.pid.
fn pidfile(config: &Config) -> PathBuf {
    // One definition, shared with `dirad`, which now writes this file itself
    // once it holds the single-instance guard.
    config.pidfile_path()
}

/// The Windows scheduled task, launchd label and systemd unit `install`
/// registers, for this process's instance (DIRASH-0072). One spelling, shared by
/// install, detection, restart and the hook shim's autostart, so they can never
/// disagree about what is registered.
#[derive(Debug, Clone)]
struct Service {
    instance: Instance,
    task: String,
    label: String,
    unit: String,
}

impl Service {
    fn current() -> Self {
        Self::of(Instance::current())
    }

    fn of(instance: Instance) -> Self {
        Self {
            task: instance.task_name(),
            label: instance.launchd_label(),
            unit: instance.systemd_unit(),
            instance,
        }
    }

    fn plist_path(&self, home: &Path) -> PathBuf {
        home.join("Library/LaunchAgents")
            .join(format!("{}.plist", self.label))
    }

    fn unit_path(&self, home: &Path) -> PathBuf {
        home.join(".config/systemd/user").join(&self.unit)
    }

    /// The launchd agent. Pure, so it is tested on every platform.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn plist(&self, dirad: &str, home: &str) -> String {
        let args: String = std::iter::once(dirad.to_string())
            .chain(self.instance.daemon_args())
            .map(|a| format!("<string>{}</string>", xml_escape(&a)))
            .collect();
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <key>ProgramArguments</key>
  <array>{args}</array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>{home}/Library/Logs/{log}.log</string>
  <key>StandardErrorPath</key><string>{home}/Library/Logs/{log}.err.log</string>
</dict>
</plist>
"#,
            label = self.label,
            home = xml_escape(home),
            log = self.instance.log_stem(),
        )
    }

    /// The systemd-user unit. Pure, so it is tested on every platform.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn unit_file(&self, dirad: &str) -> String {
        let exec = std::iter::once(dirad.to_string())
            .chain(self.instance.daemon_args())
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "[Unit]\nDescription=Dira capture daemon\nAfter=default.target\n\n[Service]\nType=simple\nExecStart={exec}\nRestart=always\nRestartSec=3\n# Stopping the unit stops dirad only: the background updater it spawns\n# restarts this unit and must survive that (DIRASH-0050).\nKillMode=process\n\n[Install]\nWantedBy=default.target\n",
        )
    }
}

/// Locate the `dirad` binary: `DIRAD_BIN`, else a sibling of this exe, else PATH.
pub(crate) fn locate_dirad() -> PathBuf {
    if let Ok(p) = std::env::var("DIRAD_BIN") {
        return PathBuf::from(p);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            // The sibling lookup needs the platform file extension explicitly
            // (`dirad.exe` on windows) — unlike the bare-name PATH fallback
            // below, this builds an exact path rather than something `Command`
            // resolves itself, so there's no implicit `.exe` appending here.
            let sibling = dir.join(dira_ipc::DIRAD_BIN);
            if sibling.exists() {
                return sibling;
            }
        }
    }
    PathBuf::from(dira_ipc::DIRAD_BIN)
}

/// A truncating file for the spawned daemon's stdout/stderr, or `None` when no
/// log location resolves (in which case the caller nulls them, as before).
///
/// Deliberately truncating and separate from the daemon's own rolling log: this
/// only ever holds one process's pre-`tracing` output, so it cannot grow, and a
/// crash loop leaves the *latest* failure rather than an unbounded pile.
fn spawn_log(config: &Config) -> Option<std::fs::File> {
    let dir = match std::env::var("DIRA_LOG_DIR") {
        Ok(d) if !d.is_empty() => PathBuf::from(d),
        _ if cfg!(windows) => config.runtime_dir().join("logs"),
        _ => return None,
    };
    std::fs::create_dir_all(&dir).ok()?;
    std::fs::File::create(dir.join("dirad.spawn.log")).ok()
}

/// Record a started daemon's pid, warning rather than failing.
///
/// A running daemon with a missing pidfile is strictly better than aborting an
/// otherwise-successful start: the pidfile is a convenience for `stop`/`restart`,
/// not a correctness requirement (`detect_supervision` also probes the socket).
/// But the failure is no longer swallowed with `.ok()` — silence here is how a
/// stale pid survives unnoticed.
fn write_pidfile(pf: &Path, pid: u32) {
    if let Some(dir) = pf.parent() {
        // `runtime_dir()` isn't guaranteed to exist yet — on unix it's the
        // socket's own parent (already created when the daemon binds), but on
        // windows it's the project data dir, which may never have been touched
        // before this first `dira daemon start`.
        if let Err(e) = std::fs::create_dir_all(dir) {
            eprintln!("warning: could not create {} ({e})", dir.display());
            return;
        }
    }
    if let Err(e) = std::fs::write(pf, pid.to_string()) {
        eprintln!(
            "warning: could not write the pidfile at {} ({e}) — `dira daemon stop` \
             will fall back to a process-name kill",
            pf.display()
        );
    }
}

/// Is a daemon answering `Ping` on this exact socket?
pub async fn answers(sock: &Path) -> bool {
    matches!(client::send(sock, &Request::Ping).await, Ok(Response::Pong))
}

/// Is the daemon answering on the socket?
pub async fn is_up(config: &Config) -> bool {
    answers(&config.socket_path).await
}

/// Tri-state liveness: `Up`, `Down`, or *refusing us*.
///
/// [`is_up`] answers "can I talk to it", which is the right question for most
/// callers and is left alone. This answers "is one there at all", which is a
/// different question whenever the endpoint is permission-gated — and collapsing
/// the two is what let a running-but-unreachable daemon be reported as `down`,
/// with advice that made it worse.
pub async fn reach(config: &Config) -> client::Reach {
    match dira_ipc::connect(&config.socket_path).await {
        Ok(_) => client::Reach::Up,
        Err(e) => client::classify(&e),
    }
}

pub async fn start(config: &Config) -> Result<()> {
    if is_up(config).await {
        println!("dirad already running");
        if let Some(line) = probe(config)
            .await
            .info
            .and_then(|i| version_skew_line(env!("CARGO_PKG_VERSION"), &i.version))
        {
            println!("{line}");
        }
        return Ok(());
    }
    // A daemon that refuses us is still a daemon. Spawning a second one cannot
    // help: it fails `first_pipe_instance` against the live one and exits — after
    // this function has already overwritten the real daemon's pidfile, leaving
    // `stop`/`restart`/`status` pointing at a dead pid. Refuse before spawning.
    if reach(config).await == client::Reach::Denied {
        anyhow::bail!(
            "{}",
            dira_ipc::elevation::EndpointAccess::probe(&config.socket_path).denied_advice()
        );
    }
    let bin = locate_dirad();
    println!("starting {} ...", bin.display());
    // A daemon that dies *before* `tracing` initialises — a config parse error, a
    // missing DLL, a panic in startup — writes to stderr and nothing else, so its
    // output goes to a per-start log where one resolves. Windowless, its own
    // process group, never holding our stdout (see
    // `dira_core::process::spawn_background`).
    let mut child =
        dira_core::process::spawn_background(&mut Command::new(&bin), spawn_log(config), 0)
            .with_context(|| format!("failed to spawn {}", bin.display()))?;

    // The pidfile is written only once the child has proven itself (below), never
    // here. Writing it up front meant a start that failed — the common case when
    // an already-running daemon refuses us — clobbered the live daemon's pidfile
    // on its way out, so `stop`/`restart`/`status` all lost track of the real
    // process. Cross-platform.
    let pf = pidfile(config);

    // Poll for readiness. Startup can be slow on first run — a keychain unlock
    // prompt (for the device key) or a large event-log hydration both delay the
    // socket bind — so poll generously (~10s) and distinguish a real crash from
    // a slow start by checking whether the child is still alive, instead of
    // reporting a false "did not come up".
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        if is_up(config).await {
            write_pidfile(&pf, child.id());
            println!("dirad up (pid {})", child.id());
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            anyhow::bail!(
                "dirad exited during startup ({status}); run `dirad` in the foreground to see why"
            );
        }
    }

    // Still alive but not answering yet — almost certainly waiting on a keychain
    // prompt. It will come up on its own, so record the pid and report that
    // rather than fail; this branch DID produce a live daemon.
    write_pidfile(&pf, child.id());
    println!(
        "dirad starting (pid {}) but not answering yet — it may be waiting on a \
         keychain prompt. Check `dira daemon status`.",
        child.id()
    );
    Ok(())
}

/// Attempts × interval for "did dirad actually go down after we asked?" polling,
/// shared by `stop`'s and `restart_bare`'s windows branches and by
/// `restart_scheduled_task` — ~5s total, generous enough to cover a slow
/// shutdown (event-log flush, keychain teardown) without hanging the CLI
/// indefinitely on a wedged daemon.
/// 15 s. Must exceed `dirad`'s worst-case teardown, which is the 3 s shutdown
/// offline beat (`heartbeat::SHUTDOWN_BEAT_TIMEOUT`) plus the 5 s WAL checkpoint
/// budget, plus slack. The old 5 s sat *below* that, so an orderly shutdown was
/// routinely force-killed partway through its checkpoint.
const STOP_GRACE_ATTEMPTS: u32 = 150;
const STOP_GRACE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
/// 5 s. After `taskkill /F` the kernel should reap almost immediately; this only
/// has to cover handle release, and a long wait here would just delay the error
/// path for a process that is never coming back.
const KILL_CONFIRM_ATTEMPTS: u32 = 50;

/// Poll [`is_up`] every `interval`, up to `attempts` times; `true` if the daemon
/// is still answering after all of them. `attempts`/`interval` are parameters —
/// rather than the grace window being hardcoded inline — purely so tests can
/// exercise the "still up → escalate" branch on a short fake budget instead of
/// a real multi-second sleep; every production call site passes
/// [`STOP_GRACE_ATTEMPTS`]/[`STOP_GRACE_INTERVAL`].
async fn still_up_after(config: &Config, attempts: u32, interval: std::time::Duration) -> bool {
    for _ in 0..attempts {
        tokio::time::sleep(interval).await;
        if !is_up(config).await {
            return false;
        }
    }
    true
}

/// Ask a bare (non-service-managed) dirad to shut down, wait for the PROCESS to
/// exit, then escalate to a forced kill and wait again.
///
/// Returns whether the process is confirmed gone. Callers that are about to
/// start a replacement MUST NOT proceed on `false` — the single-instance guard
/// is the socket/pipe bind, and the name stays taken until the old process's
/// handles are released, so spawning early races a guard that cannot yet refuse
/// (D-0019).
///
/// One function with the platform seam inside, matching how `pid_is_alive`,
/// `wait_for_exit` and `alive_pidfile_pid` already take `os`. Only the ask and the
/// force differ; the sequence — parse, wait, escalate, re-wait on the capped
/// budget — is the invariant, and two copies of it would be two copies to keep
/// identical by hand. That is the same reasoning DIRASH-0031 applied to the
/// backoff ladder.
///
/// **Windows** has no unix-style signal a process can trap, so it asks nicely
/// via the in-band `Request::Shutdown` that `dirad` answers with `Response::Ok`
/// before winding down, and escalates straight to `taskkill /F` — a plain
/// `taskkill` cannot reliably stop a windowless background process. **Unix**
/// sends SIGTERM and escalates to SIGKILL.
async fn graceful_then_force(
    config: &Config,
    pid: &str,
    runner: &dyn Runner,
    os: Os,
    attempts: u32,
    interval: std::time::Duration,
) -> bool {
    let windows = os == Os::Windows;
    if windows {
        let _ = client::send(&config.socket_path, &Request::Shutdown).await;
    } else {
        let _ = runner.run("kill", &[pid]);
    }

    // Without a parseable pid there is no process to wait on. Windows falls back
    // to the channel-based probe first — it is the platform where a lingering
    // pipe handle is the whole hazard — but both report honestly that exit was
    // not confirmed.
    let Ok(parsed) = pid.trim().parse::<u32>() else {
        if windows {
            let _ = still_up_after(config, attempts, interval).await;
        }
        return false;
    };

    if wait_for_exit(parsed, runner, os, attempts, interval).await {
        return true;
    }
    if windows {
        let _ = runner.run("taskkill", &["/PID", pid, "/F"]);
    } else {
        let _ = runner.run("kill", &["-9", pid]);
    }
    // Cap the post-kill confirmation at the production budget, but never exceed
    // the caller's own — a test injecting a few milliseconds must not then block
    // on a five-second reap.
    wait_for_exit(
        parsed,
        runner,
        os,
        attempts.min(KILL_CONFIRM_ATTEMPTS),
        interval,
    )
    .await
}

/// Stop the daemon the way whatever runs it expects.
///
/// `dirad` writes its own pidfile now, so a supervised daemon has one too, and a
/// plain pid kill under launchd (`KeepAlive`) or systemd (`Restart=always`)
/// would only be undone by the supervisor. Those are stopped through the
/// supervisor instead, until the next login. A windows task- or Run-key daemon
/// has no supervisor to ask, so it gets the confirmed-exit stop (D-0019).
pub async fn stop(config: &Config) -> Result<()> {
    let runner = SystemRunner;
    let unit = Service::current().unit;
    let os = current_os();
    match detect_supervision(config).await {
        Supervision::Launchd => stop_launchd(&runner),
        Supervision::SystemdUser => {
            let ok = runner
                .run("systemctl", &["--user", "stop", &unit])
                .is_some_and(|o| o.status.success());
            if !ok {
                anyhow::bail!(
                    "could not stop the systemd-user unit — run this yourself:\n  \
                     systemctl --user stop {unit}"
                );
            }
            println!("stopped dirad (systemctl --user stop {unit})");
            Ok(())
        }
        Supervision::ScheduledTask | Supervision::RunKey => {
            stop_windows_confirmed(
                config,
                &runner,
                STOP_GRACE_ATTEMPTS,
                STOP_GRACE_INTERVAL,
                "dira daemon start",
            )
            .await?;
            std::fs::remove_file(pidfile(config)).ok();
            println!("stopped dirad");
            Ok(())
        }
        _ => {
            stop_with(
                config,
                &runner,
                os,
                STOP_GRACE_ATTEMPTS,
                STOP_GRACE_INTERVAL,
            )
            .await
        }
    }
}

/// `launchctl unload` the agent: it stops the daemon and keeps launchd from
/// respawning it until the agent is loaded again (next login, or
/// `dira daemon start`/`install`).
fn stop_launchd(runner: &dyn Runner) -> Result<()> {
    let plist = Service::current().plist_path(&dira_core::config::home_dir()?);
    let plist = plist.to_string_lossy();
    let ok = runner
        .run("launchctl", &["unload", plist.as_ref()])
        .is_some_and(|o| o.status.success());
    if !ok {
        anyhow::bail!(
            "could not unload the launchd agent — run this yourself:\n  launchctl unload {plist}"
        );
    }
    println!("stopped dirad (launchd agent unloaded until next login)");
    Ok(())
}

/// `attempts`/`interval` are parameters for the same reason `restart_*` take
/// them: so the "will not die" branch runs on a millisecond budget in tests
/// instead of spending the real 15s grace window. Every production call site
/// passes [`STOP_GRACE_ATTEMPTS`]/[`STOP_GRACE_INTERVAL`].
async fn stop_with(
    config: &Config,
    runner: &dyn Runner,
    os: Os,
    attempts: u32,
    interval: std::time::Duration,
) -> Result<()> {
    let pf = pidfile(config);
    let pid = match std::fs::read_to_string(&pf) {
        Ok(s) => s.trim().to_string(),
        Err(_) => {
            println!("no pidfile; daemon may be managed by launchd/systemd or not running");
            return Ok(());
        }
    };

    // One escalation sequence, one call. The pidfile is released only once exit
    // is CONFIRMED: it is the last handle on a process we could not stop, and
    // printing "stopped" over it would be a plain lie.
    if !graceful_then_force(config, &pid, runner, os, attempts, interval).await {
        anyhow::bail!("{}", unconfirmed_exit_advice(&pid, os));
    }
    std::fs::remove_file(&pf).ok();
    if os != Os::Windows {
        // A named pipe isn't a filesystem object, so there is nothing to unlink
        // on windows — `run()`'s own teardown already gates this the same way.
        std::fs::remove_file(&config.socket_path).ok();
    }

    println!("stopped dirad (pid {pid})");
    Ok(())
}

/// What to tell a user whose daemon would not die. The cause is almost always a
/// privilege mismatch, and the command that fixes it is per-OS — which is why
/// this stays split while the escalation itself does not.
fn unconfirmed_exit_advice(pid: &str, os: Os) -> String {
    if os == Os::Windows {
        format!(
            "could not confirm dirad (pid {pid}) exited — it may be running with \
             different privileges (e.g. started from an Administrator terminal). \
             Stop it from a terminal at the same privilege level:\n  \
             taskkill /PID {pid} /F"
        )
    } else {
        format!(
            "could not confirm dirad (pid {pid}) exited — it may be running as another \
             user. Stop it from a terminal with the same privileges:\n  kill -9 {pid}"
        )
    }
}

/// A warning when `dira` and `dirad` resolved DIFFERENT capture stores.
///
/// Neither process can see this alone. `project_dirs()` succeeds on both sides;
/// they just land in two profiles — a daemon started from an elevated shell, a
/// service account, or `runas`. The daemon reports itself healthy, `dira status`
/// reads an empty database, and the user concludes their history is gone. The
/// only signal is the comparison, which is why the daemon publishes `db_path`.
///
/// `None` when they agree, and `None` when the daemon is too old to say — an
/// unknown is not a divergence, and inventing a warning from a missing field
/// would be worse than silence.
pub(crate) fn store_divergence_line(cli_db: &Path, daemon_db: Option<&str>) -> Option<String> {
    let daemon_db = daemon_db?;
    if Path::new(daemon_db) == cli_db {
        return None;
    }
    Some(format!(
        "note: the daemon's capture store is {daemon_db}\n      \
         but this CLI resolves {}\n      \
         the daemon is most likely running as a different user or elevated, so \
         it is writing a history you are not reading",
        cli_db.display(),
    ))
}

/// The `dirad: up` line. A daemon whose hook ingress failed to bind answers
/// every control request but captures nothing, so it is reported as **degraded**
/// with the reason rather than as a healthy "up" (D-0009).
fn up_message(sock: &std::path::Path, ingress_error: Option<&str>) -> String {
    match ingress_error {
        None => format!("dirad: up  (socket {})", sock.display()),
        Some(reason) => format!(
            "dirad: up, DEGRADED  (socket {})\n  {reason}\n  \
             capture will not flow until this resolves; the daemon retries in the background",
            sock.display(),
        ),
    }
}

/// What the daemon said about itself, in one `DaemonInfo` round-trip.
///
/// Mirrors `Response::DaemonInfo` field for field so callers never have to
/// re-send: `dira version`, `dira daemon status` and four `dira doctor` checks
/// all read from one probe.
///
/// Serialized as-is for the `daemon` object of `dira daemon status --json` and
/// `dira version --json`, so a field name here IS a JSON key: renaming one is a
/// breaking change for scripts (additive-only, like `dira doctor --json`).
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct Info {
    pub version: String,
    pub schema_version: String,
    pub pid: u32,
    pub uptime_seconds: u64,
    pub db_path: Option<String>,
    pub http_ingress_error: Option<String>,
    pub control_channel_warning: Option<String>,
    pub storage_warning: Option<String>,
    pub device_key_waiting_since: Option<String>,
}

/// One round-trip's worth of daemon truth.
///
/// Exists because the three diagnostic surfaces used to each ask the daemon
/// their own question and print the answer inline, so nothing could compose
/// them. Gathering once also keeps [`client::Reach`] intact: [`client::send`]
/// collapses a typed `io::Error` into a string, and the `Denied` discriminant
/// is precisely the one a diagnostic must not lose.
///
/// Diagnostic only. Nothing here licenses a restart decision — that path asks
/// whether the *process* exited, not whether the channel answers (D-0019).
#[derive(Debug, Clone)]
pub(crate) struct DaemonProbe {
    /// How the control endpoint answered a connect attempt. Recorded here
    /// rather than re-derived, because `client::send` collapses the typed
    /// `io::Error` into a string and `Denied` — a daemon that is running and
    /// refusing us — is the one discriminant a diagnostic cannot afford to
    /// lose (D-0016).
    pub reach: client::Reach,
    /// `Some` when the daemon answered `DaemonInfo`.
    pub info: Option<Info>,
    /// The daemon answered *something* — either `DaemonInfo`, or `Ping` during
    /// a partial update where it is too old for `DaemonInfo`. Distinct from
    /// `info.is_some()`, and distinct again from no daemon at all.
    pub answered_ping: bool,
    /// The daemon answered the `DaemonInfo` request with something that was not
    /// a `DaemonInfo`. Kept separate from `answered_ping` because `dira version`
    /// says "unexpected daemon response" for this and "not running" for a
    /// transport failure, and collapsing the two would change its output.
    pub unexpected: bool,
}

/// How the daemon answered one [`DaemonProbe`], classified once.
///
/// The single source [`DaemonProbe::running`] (the exit code install.sh keys
/// off), [`daemon_state`] (the `--json` word) and [`DaemonProbe::status_line`]
/// (the text) all derive from, so the three cannot drift apart.
///
/// `Denied` and `Busy` are kept apart from `Down` for the same reason
/// [`client::Reach`] is: a daemon that is running and refusing us is the
/// opposite of one that is absent (D-0016).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DaemonState {
    /// Answered `DaemonInfo`, or `Ping` (too old for `DaemonInfo`).
    Up,
    /// Answered `DaemonInfo` with something that was not a `DaemonInfo`.
    Unexpected,
    /// The control endpoint refused us.
    Denied,
    /// The control endpoint is there but did not take the connection.
    Busy,
    /// Nothing answered.
    Down,
}

impl DaemonState {
    /// The stable word both `--json` shapes report.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Unexpected => "unexpected",
            Self::Denied => "denied",
            Self::Busy => "busy",
            Self::Down => "down",
        }
    }

    /// A daemon is running — healthy, degraded or confused.
    fn is_running(self) -> bool {
        matches!(self, Self::Up | Self::Unexpected)
    }
}

impl DaemonProbe {
    /// The one classification of this probe; see [`DaemonState`].
    pub(crate) fn state(&self) -> DaemonState {
        if self.unexpected {
            return DaemonState::Unexpected;
        }
        if self.info.is_some() || self.answered_ping {
            return DaemonState::Up;
        }
        match self.reach {
            client::Reach::Denied => DaemonState::Denied,
            client::Reach::Busy => DaemonState::Busy,
            client::Reach::Up | client::Reach::Down | client::Reach::Other => DaemonState::Down,
        }
    }

    /// The `dira daemon status` line, unchanged from when `status_with` built
    /// it inline.
    ///
    /// Coarser than [`DaemonState`] on purpose (the text predates it): every
    /// not-running state prints the `dirad: down` line, while `--json` names
    /// `denied`/`busy`.
    pub(crate) fn status_line(&self, sock: &Path) -> String {
        match self.state() {
            DaemonState::Up | DaemonState::Unexpected => up_message(
                sock,
                self.info
                    .as_ref()
                    .and_then(|i| i.http_ingress_error.as_deref()),
            ),
            DaemonState::Denied | DaemonState::Busy | DaemonState::Down => {
                "dirad: down".to_string()
            }
        }
    }

    /// `true` iff a daemon is running, see [`status`].
    pub(crate) fn running(&self) -> bool {
        self.state().is_running()
    }
}

/// Probe the daemon once.
///
/// The order is load-bearing: `DaemonInfo` first (only it carries the
/// degradation), then `Ping` (a daemon too old for `DaemonInfo` still answers it,
/// so a partial update must not be called down).
pub(crate) async fn probe(config: &Config) -> DaemonProbe {
    match client::send(&config.socket_path, &Request::DaemonInfo).await {
        Ok(Response::DaemonInfo {
            version,
            schema_version,
            pid,
            uptime_seconds,
            http_ingress_error,
            control_channel_warning,
            db_path,
            storage_warning,
            device_key_waiting_since,
        }) => {
            return DaemonProbe {
                reach: client::Reach::Up,
                info: Some(Info {
                    version,
                    schema_version,
                    pid,
                    uptime_seconds,
                    http_ingress_error,
                    control_channel_warning,
                    db_path,
                    storage_warning,
                    device_key_waiting_since,
                }),
                answered_ping: true,
                unexpected: false,
            };
        }
        // The daemon answered, just not with what we asked for. It is up.
        Ok(_) => {
            return DaemonProbe {
                reach: client::Reach::Up,
                info: None,
                answered_ping: true,
                unexpected: true,
            };
        }
        Err(_) => {}
    }

    if is_up(config).await {
        return DaemonProbe {
            reach: client::Reach::Up,
            info: None,
            answered_ping: true,
            unexpected: false,
        };
    }

    DaemonProbe {
        reach: reach(config).await,
        info: None,
        answered_ping: false,
        unexpected: false,
    }
}

/// The CLI/daemon skew warning, or `None` when they match. Pure so the wording
/// is testable without a live daemon.
pub(crate) fn version_skew_line(cli: &str, daemon: &str) -> Option<String> {
    (cli != daemon).then(|| {
        format!(
            "warning: CLI ({cli}) and daemon ({daemon}) differ — restart the daemon \
             (`dira daemon stop && dira daemon start`) so they match"
        )
    })
}

/// The human label for a supervision state, or `None` when there is nothing to
/// say. Pure so `dira daemon status` and `dira doctor` speak with one voice.
pub(crate) fn supervision_label(s: &Supervision) -> Option<String> {
    Some(match s {
        Supervision::Launchd => "launchd".to_string(),
        Supervision::SystemdUser => "systemd --user".to_string(),
        Supervision::ScheduledTask => "scheduled task".to_string(),
        Supervision::RunKey => "Run key (starts at logon)".to_string(),
        Supervision::Pidfile(pid) => format!("pidfile (pid {pid})"),
        Supervision::Socket(pid) => format!("unmanaged (pid {pid}, no pidfile)"),
        Supervision::NotRunning => return None,
    })
}

/// Say on stderr that the store is a dira 0.x file, for the commands that
/// succeed at their own job while the daemon cannot do its (DIRASH-0080).
pub(crate) fn warn_refused_store(config: &Config) {
    if let Err(e) = dira_core::Store::check_compatible(&config.db_path) {
        eprintln!("error: {e}");
    }
}

/// `true` iff a daemon is running, healthy or degraded. install.sh (and any other
/// scripted caller) keys a restart-after-upgrade decision off this exit code.
pub async fn status(config: &Config) -> Result<bool> {
    let probe = probe(config).await;
    println!("{}", probe.status_line(&config.socket_path));
    if let Some(since) = probe
        .info
        .as_ref()
        .and_then(|i| i.device_key_waiting_since.as_deref())
    {
        println!("{}", crate::render::waiting_for_key(Some(since)));
    }
    Ok(probe.running())
}

/// `dira daemon status --json`: [`status_json`] as one object on stdout.
/// Returns [`DaemonProbe::running`], so the exit code contract install.sh keys
/// off is the same in both modes.
pub async fn status_json_print(config: &Config) -> Result<bool> {
    let probe = probe(config).await;
    let supervision = detect_supervision(config).await;
    println!(
        "{}",
        serde_json::to_string_pretty(&status_json(&probe, &config.socket_path, &supervision))?
    );
    Ok(probe.running())
}

/// `dira version --json`: [`version_json`] as one object on stdout.
pub async fn version_json_print(config: &Config) -> Result<()> {
    let probe = probe(config).await;
    println!(
        "{}",
        serde_json::to_string_pretty(&version_json(
            env!("CARGO_PKG_VERSION"),
            dira_contract::SCHEMA_VERSION,
            &probe,
            &config.db_path,
        ))?
    );
    Ok(())
}

/// One word for how the daemon answered, shared by both `--json` shapes:
/// [`DaemonProbe::state`] as its stable string.
pub(crate) fn daemon_state(p: &DaemonProbe) -> &'static str {
    p.state().as_str()
}

/// The machine-readable kind of a supervision state (the human form is
/// [`supervision_label`]).
pub(crate) fn supervision_kind(s: &Supervision) -> &'static str {
    match s {
        Supervision::Launchd => "launchd",
        Supervision::SystemdUser => "systemd_user",
        Supervision::ScheduledTask => "scheduled_task",
        Supervision::RunKey => "run_key",
        Supervision::Pidfile(_) => "pidfile",
        Supervision::Socket(_) => "socket",
        Supervision::NotRunning => "not_running",
    }
}

/// The daemon's self-report as JSON, or `null` when it did not answer
/// `DaemonInfo`.
fn info_json(i: Option<&Info>) -> serde_json::Value {
    // `Option<&Info>` serializes `None` as `null`; a plain-data struct cannot
    // fail to serialize, so the fallback is unreachable in practice.
    serde_json::to_value(i).unwrap_or(serde_json::Value::Null)
}

/// `dira daemon status --json`. Pure so the shape is pinned by a test.
/// Additive-only, like `dira doctor --json`: new keys are free, renames are
/// breaking.
pub(crate) fn status_json(
    p: &DaemonProbe,
    sock: &Path,
    supervision: &Supervision,
) -> serde_json::Value {
    serde_json::json!({
        "running": p.running(),
        "state": daemon_state(p),
        "degraded": p.info.as_ref().is_some_and(|i| i.http_ingress_error.is_some()),
        "socket": sock.display().to_string(),
        "supervision": supervision_kind(supervision),
        "supervision_label": supervision_label(supervision),
        "daemon": info_json(p.info.as_ref()),
    })
}

/// `dira version --json`. Pure so the shape is pinned by a test.
///
/// `version_skew` and `store_divergence` are the same comparisons the text
/// form prints as warnings; both are `false`/`null` when the daemon is too
/// old (or too absent) to say, because an unknown is not a finding.
pub(crate) fn version_json(
    cli: &str,
    schema: &str,
    p: &DaemonProbe,
    cli_db: &Path,
) -> serde_json::Value {
    let info = p.info.as_ref();
    serde_json::json!({
        "version": cli,
        "schema_version": schema,
        "daemon_state": daemon_state(p),
        "daemon": info_json(info),
        "version_skew": info.is_some_and(|i| version_skew_line(cli, &i.version).is_some()),
        "store_divergence": info
            .and_then(|i| i.db_path.as_deref())
            .filter(|d| store_divergence_line(cli_db, Some(d)).is_some())
            .map(|d| serde_json::json!({
                "cli_db_path": cli_db.display().to_string(),
                "daemon_db_path": d,
            })),
    })
}

/// Write and load an OS service so the daemon survives reboots.
///
/// Stops an unmanaged daemon first, and waits for it to actually exit.
///
/// This is not a convenience — it is the only ordering that works. D-0009 makes
/// the control socket the single-instance guard, so a service installed while a
/// bare-started daemon holds it cannot bind: launchd (`KeepAlive=true`), systemd
/// (`Restart=always`) and the windows logon task all then restart the loser, in
/// a loop, for as long as the old process lives.
///
/// It used to live in the callers, which meant it lived in *three* of them —
/// the onboard step, `install.sh` and `install.ps1` — and not in the fourth. A
/// bare `dira daemon install` on a machine with a hand-started `dirad` walked
/// straight into the flap, and that is the documented path a user following the
/// old "run `dira daemon start`" advice was on. Centralising it here is what
/// makes every caller correct by construction; the installers keep their own
/// best-effort `dira daemon stop` only because they may be driving an older
/// binary that lacks this.
///
/// A daemon under launchd or systemd is left alone: stopping it would just make
/// its supervisor restart it mid-install, and re-registering restarts it anyway.
/// On windows a task- or Run-key-launched daemon is stopped first, because
/// re-registering does not replace it.
pub async fn install(config: &Config) -> Result<()> {
    install_with_supervision(config, detect_supervision(config).await).await
}

/// [`install`] for a caller that has already probed supervision.
///
/// `detect_supervision` is not cheap — a `launchctl list` / `schtasks /Query`
/// plus `reg query` subprocess, a pidfile probe and a socket round-trip — and
/// `onboard` holds the answer already. Same guarantee either way: the pre-stop
/// is inside, not at the call site.
pub async fn install_with_supervision(config: &Config, supervision: Supervision) -> Result<()> {
    service_manager_answers(&SystemRunner, current_os())?;
    stop_unmanaged_before_install(
        config,
        supervision,
        &SystemRunner,
        current_os(),
        STOP_GRACE_ATTEMPTS,
        STOP_GRACE_INTERVAL,
    )
    .await?;
    if install_service(config)? == Launch::NeedsStart {
        start(config).await?;
        return Ok(());
    }
    // The service manager starts it asynchronously (`schtasks /Run`,
    // `launchctl load`, `systemctl restart`). Wait briefly so the installer's
    // next step, or the user's next command, finds it answering; a slow start
    // is reported, never an error.
    for _ in 0..100 {
        if is_up(config).await {
            println!("dirad is running");
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    println!("dirad has not answered yet; check `dira daemon status` in a moment");
    Ok(())
}

/// Refuse to install a service nobody will run.
///
/// Without a systemd user session (a container, some SSH logins) `systemctl
/// --user enable` still links the unit and exits 0. The install then looked done
/// with no daemon running, after it had stopped the one that was. Asked before
/// anything is stopped or written.
fn service_manager_answers(runner: &dyn Runner, os: Os) -> Result<()> {
    if os != Os::Linux {
        return Ok(());
    }
    match runner.run("systemctl", &["--user", "show-environment"]) {
        Some(out) if out.status.success() => Ok(()),
        _ => anyhow::bail!(
            "there is no systemd user session here to run it. `dira daemon start` runs dirad \
             without one"
        ),
    }
}

/// Stop a bare-started daemon so [`install`] can bind the control socket.
///
/// Silent and inert when there is nothing to do, which is the common case: no
/// pidfile, or the daemon already supervised. A stop that cannot confirm the
/// process exited is a hard error — installing on top of it would produce
/// exactly the flap this exists to prevent, and D-0019 forbids proceeding to
/// start a replacement without that confirmation.
async fn stop_unmanaged_before_install(
    config: &Config,
    supervision: Supervision,
    runner: &dyn Runner,
    os: Os,
    attempts: u32,
    interval: std::time::Duration,
) -> Result<()> {
    // Only the states that mean "running, and nothing is supervising it". A
    // daemon a service manager already owns is left alone — stopping it would
    // just make its supervisor restart it mid-install — and `NotRunning` has
    // nothing to stop.
    //
    // `supervision` is a parameter rather than probed here so the three arms are
    // unit-testable without a live daemon, the same seam `restart_*` already use
    // for their grace budgets.
    // Windows is the exception. Re-registering the task (`IgnoreNew`) or the Run
    // key neither stops nor replaces a daemon that is already running, so a
    // reinstall over a live one kept the old binary's process running, and with
    // the Run key nothing would restart it either. Stop it (confirmed exit,
    // D-0019) so the fresh registration starts the new binary.
    if os == Os::Windows
        && matches!(
            supervision,
            Supervision::ScheduledTask | Supervision::RunKey
        )
    {
        return stop_windows_confirmed(config, runner, attempts, interval, "dira daemon install")
            .await
            .context("could not stop the running daemon before re-registering it");
    }
    let running_unmanaged = matches!(
        supervision,
        Supervision::Pidfile(_) | Supervision::Socket(_)
    );
    if !running_unmanaged {
        return Ok(());
    }
    println!("stopping the unsupervised daemon first (it holds the control socket)");
    stop_with(config, runner, os, attempts, interval)
        .await
        .context("could not stop the running daemon, so the service cannot bind the socket")
}

/// The service-manager half of [`install`], with no daemon handling of its own.
fn install_service(config: &Config) -> Result<Launch> {
    let bin = locate_dirad();
    // `dunce::canonicalize` behaves exactly like `std::fs::canonicalize` on
    // unix, but on windows it strips the `\\?\` verbatim-prefix windows'
    // canonicalize adds — a prefix neither `schtasks /TR` nor the registry's
    // Run key resolves, so the plain (non-`\\?\`) form is what must be written
    // out below.
    let bin = dunce::canonicalize(&bin).unwrap_or(bin);
    let service = Service::current();

    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").context("HOME not set")?;
        let plist_path = service.plist_path(Path::new(&home));
        if let Some(dir) = plist_path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let plist = service.plist(&bin.to_string_lossy(), &home);
        std::fs::write(&plist_path, plist)?;
        let _ = Command::new("launchctl")
            .args(["unload", plist_path.to_str().unwrap()])
            .status();
        Command::new("launchctl")
            .args(["load", plist_path.to_str().unwrap()])
            .status()?;
        println!("installed launchd agent at {}", plist_path.display());
        let _ = config; // socket path is environment-resolved by the agent
    }

    #[cfg(target_os = "linux")]
    {
        let home = std::env::var("HOME").context("HOME not set")?;
        let unit_path = service.unit_path(Path::new(&home));
        if let Some(dir) = unit_path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let unit = service.unit_file(&bin.to_string_lossy());
        std::fs::write(&unit_path, unit)?;
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
        Command::new("systemctl")
            .args(["--user", "enable", &service.unit])
            .status()?;
        // `restart`, not `enable --now`: `--now` is a no-op for a unit that is
        // already running, so a reinstall over a live daemon kept the old
        // binary's process. `restart` starts a stopped unit too.
        Command::new("systemctl")
            .args(["--user", "restart", &service.unit])
            .status()?;
        println!("installed systemd-user unit at {}", unit_path.display());
        let _ = config;
    }

    #[cfg(target_os = "windows")]
    let launch = {
        let bin_str = bin
            .to_str()
            .context("dirad's install path must be valid UTF-8")?;
        let _ = config;
        install_windows(bin_str, &service)?
    };
    #[cfg(not(target_os = "windows"))]
    let launch = Launch::Started;
    Ok(launch)
}

/// What [`install_service`] left running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Launch {
    /// The service manager started (or will start) the daemon itself.
    Started,
    /// Registered, but nothing launches it until the next logon (the HKCU Run
    /// key). The caller must start it now.
    NeedsStart,
}

/// Register the per-user logon launch on windows: a scheduled task defined by
/// [`logon_task_xml`], else the HKCU Run key. Neither needs elevation.
///
/// The old `schtasks /SC ONLOGON` form registers a trigger for *any* user, which
/// needs admin, so on a standard account it always fell through to the Run key.
/// The XML form names the current user in the trigger and the principal, which a
/// standard user may register for themselves. It also sets what the flat form
/// cannot: start on battery and keep running when unplugged, no 72 h execution
/// limit, and restart on failure.
#[cfg(target_os = "windows")]
fn install_windows(bin: &str, service: &Service) -> Result<Launch> {
    let task = service.task.as_str();
    let user = windows_user();
    let args = service.instance.daemon_args();
    let xml = logon_task_xml(bin, &args, user.as_deref());
    let xml_path = std::env::temp_dir().join(format!("dira-task-{}.xml", std::process::id()));
    std::fs::write(&xml_path, utf16le_with_bom(&xml))
        .with_context(|| format!("could not write {}", xml_path.display()))?;
    let created = dira_core::process::command("schtasks")
        .args(["/Create", "/F", "/TN", task, "/XML"])
        .arg(&xml_path)
        .stdout(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    std::fs::remove_file(&xml_path).ok();

    if created {
        // A task supersedes any earlier Run key, which would otherwise launch a
        // second daemon at logon (it loses the pipe bind and exits, but noisily).
        let _ = delete_run_key(task);
        let _ = dira_core::process::command("schtasks")
            .args(["/Run", "/TN", task])
            .stdout(std::process::Stdio::null())
            .status();
        println!("installed scheduled task {task} (starts at logon, restarts on failure)");
        return Ok(Launch::Started);
    }

    println!("could not register the scheduled task — using an HKCU Run key instead");
    let quoted = std::iter::once(format!("\"{bin}\""))
        .chain(args)
        .collect::<Vec<_>>()
        .join(" ");
    let reg_ok = dira_core::process::command("reg")
        .args([
            "add",
            RUN_KEY,
            "/v",
            task,
            "/t",
            "REG_SZ",
            "/d",
            quoted.as_str(),
            "/f",
        ])
        .stdout(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !reg_ok {
        anyhow::bail!("could not install {task} via schtasks or the HKCU Run key fallback");
    }
    println!("installed HKCU Run key {task} (starts at logon)");
    Ok(Launch::NeedsStart)
}

/// The per-user Run key the fallback writes.
#[cfg_attr(not(windows), allow(dead_code))]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

#[cfg(target_os = "windows")]
fn delete_run_key(task: &str) -> bool {
    dira_core::process::command("reg")
        .args(["delete", RUN_KEY, "/v", task, "/f"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// `DOMAIN\user` for the task's trigger and principal, from the environment.
#[cfg(target_os = "windows")]
fn windows_user() -> Option<String> {
    let user = std::env::var("USERNAME").ok().filter(|u| !u.is_empty())?;
    Some(match std::env::var("USERDOMAIN") {
        Ok(d) if !d.is_empty() => format!("{d}\\{user}"),
        _ => user,
    })
}

/// The scheduled task definition. Pure, so the exact XML is golden-tested on
/// every platform.
///
/// - The logon trigger and the principal both name `user`. That is what lets a
///   standard user register it; without a `UserId` the trigger means "any user"
///   and needs admin. `None` (no `USERNAME`) leaves both out and lets schtasks
///   refuse, which falls through to the Run key.
/// - `InteractiveToken` + `LeastPrivilege`: runs only while the user is logged
///   on, unelevated (D-0016: an elevated daemon is the broken combination).
/// - Battery: start on battery and keep running when unplugged. The defaults
///   skipped the logon start on a laptop on battery and killed the daemon on
///   unplug.
/// - `ExecutionTimeLimit` `PT0S`: no limit. The default killed it after 72 h.
/// - `RestartOnFailure`: every minute, effectively forever, so a crash is
///   resupervised the way launchd's `KeepAlive` and systemd's `Restart=always`
///   are.
/// - `IgnoreNew`: a second start while one runs is a no-op.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn logon_task_xml(dirad: &str, args: &[String], user: Option<&str>) -> String {
    let user_id = user
        .map(|u| format!("<UserId>{}</UserId>", xml_escape(u)))
        .unwrap_or_default();
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Author>Dira</Author>
    <Description>Dira capture daemon (dirad). Per-user, runs unelevated while you are logged on.</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      {user_id}
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      {user_id}
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>true</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>999</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>
      <Arguments>{arguments}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        command = xml_escape(dirad),
        arguments = xml_escape(&args.join(" ")),
    )
}

#[cfg_attr(not(windows), allow(dead_code))]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// schtasks reads a task file as UTF-16 when it carries a BOM, which is the one
/// encoding every Windows version accepts for `/XML`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn utf16le_with_bom(s: &str) -> Vec<u8> {
    let mut out = vec![0xFF, 0xFE];
    for unit in s.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// Remove whatever [`install`] set up: the launchd agent, the systemd-user
/// unit, or (windows) BOTH the scheduled task and the HKCU Run key — install
/// writes exactly one of the two depending on whether `schtasks /Create`
/// succeeded, and a caller can't know which, so uninstall sweeps both,
/// best-effort. Does NOT stop a bare (unsupervised) daemon — that's [`stop`]'s
/// job, and installers call it separately before this.
pub async fn uninstall(config: &Config) -> Result<()> {
    // A task- or Run-key-launched daemon outlives its registration otherwise:
    // `/End` only ends a task instance, and nothing ends a Run-key process.
    #[cfg(target_os = "windows")]
    if matches!(
        detect_supervision(config).await,
        Supervision::ScheduledTask | Supervision::RunKey
    ) {
        if let Err(e) = stop_windows_confirmed(
            config,
            &SystemRunner,
            STOP_GRACE_ATTEMPTS,
            STOP_GRACE_INTERVAL,
            "dira daemon uninstall",
        )
        .await
        {
            eprintln!("warning: {e:#}");
        }
    }
    uninstall_registration(config)
}

fn uninstall_registration(config: &Config) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let plist_path = Service::current().plist_path(&dira_core::config::home_dir()?);
        if plist_path.exists() {
            let _ = Command::new("launchctl")
                .args(["unload", plist_path.to_str().unwrap()])
                .status();
            std::fs::remove_file(&plist_path).ok();
            println!("removed launchd agent {}", plist_path.display());
        } else {
            println!("no launchd agent installed");
        }
        let _ = config;
    }

    #[cfg(target_os = "linux")]
    {
        let service = Service::current();
        let unit_path = service.unit_path(&dira_core::config::home_dir()?);
        if unit_path.exists() {
            let _ = Command::new("systemctl")
                .args(["--user", "disable", "--now", &service.unit])
                .status();
            std::fs::remove_file(&unit_path).ok();
            let _ = Command::new("systemctl")
                .args(["--user", "daemon-reload"])
                .status();
            println!("removed systemd-user unit {}", unit_path.display());
        } else {
            println!("no systemd-user unit installed");
        }
        let _ = config;
    }

    #[cfg(target_os = "windows")]
    {
        // `/End` first so a task-launched dirad isn't left running headless
        // after its task disappears; both steps best-effort — an absent task
        // or key is success, not an error.
        // Quiet: an absent task is the common case after a Run-key install, and
        // schtasks' own "cannot find the file" read like a failed uninstall.
        let quiet = |args: &[&str]| {
            dira_core::process::command("schtasks")
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        };
        let task = Service::current().task;
        let _ = quiet(&["/End", "/TN", &task]);
        let task_gone = quiet(&["/Delete", "/F", "/TN", &task]);
        let key_gone = delete_run_key(&task);
        match (task_gone, key_gone) {
            (true, _) => println!("removed scheduled task {task}"),
            (false, true) => println!("removed HKCU Run key {task}"),
            (false, false) => println!("no {task} scheduled task or Run key installed"),
        }
        let _ = config;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Supervision detection + restart
// ---------------------------------------------------------------------------

/// How the currently-running daemon (if any) is being kept alive. Determines
/// how [`restart`] brings it back: a service-managed daemon must be restarted
/// through its service manager (a bare `kill` would just leave it dead, or
/// launchd would relaunch it from a plist that may itself be stale), while a
/// bare `dirad` process started by [`start`] can simply be killed and
/// re-spawned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Supervision {
    /// This instance's launchd agent is loaded (`launchctl list` exits 0).
    Launchd,
    /// This instance's systemd --user unit is active.
    SystemdUser,
    /// This instance's windows scheduled task (logon trigger) is registered
    /// (`schtasks /Query` exits 0). Restarted with `schtasks /Run`.
    ScheduledTask,
    /// The HKCU Run-key fallback `install` writes when the task cannot be
    /// registered. It only launches `dirad` at logon, so there is no supervisor
    /// to ask for a restart: [`restart`] stops the process and spawns a new one
    /// itself. This used to share [`Supervision::ScheduledTask`], and its restart
    /// then ran `schtasks /Run` against a task that did not exist, leaving the
    /// daemon stopped after every `dira update`.
    RunKey,
    /// Neither service manager claims it, but `dirad.pid` next to the socket
    /// names a live process (`kill -0` succeeds, or on windows, `tasklist`
    /// lists it).
    Pidfile(u32),
    /// No pidfile (or a stale one), but the daemon answers on the socket and
    /// self-reports its pid via `Response::DaemonInfo` — e.g. it was started
    /// by something other than `dira daemon start`, or the pidfile was lost.
    Socket(u32),
    /// Nothing answers and no service manager claims it.
    NotRunning,
}

/// Host OS, injected rather than read from `cfg!` inline so [`detect_supervision`]
/// and [`restart`]'s branch logic can be unit-tested for every platform from a
/// single dev machine, mirroring how [`dira_core::config::start_of_day`] injects
/// the UTC offset instead of reading the ambient machine timezone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Os {
    Macos,
    Linux,
    Windows,
    Other,
}

fn current_os() -> Os {
    if cfg!(target_os = "macos") {
        Os::Macos
    } else if cfg!(target_os = "linux") {
        Os::Linux
    } else if cfg!(target_os = "windows") {
        Os::Windows
    } else {
        Os::Other
    }
}

/// A probe for an external command's presence/exit status/stdout —
/// `launchctl`, `systemctl`, `kill -0`, `tasklist`, `schtasks`. Behind a trait
/// purely so [`detect_supervision`]'s branches (and [`restart`]'s) are
/// unit-testable without actually shelling out or standing up a live daemon.
pub trait Runner {
    /// Run `prog args…` and return its `Output`, or `None` if the command
    /// could not even be spawned (not installed, no permission, etc.) —
    /// mirrors `Command::spawn` failing with `NotFound`.
    fn run(&self, prog: &str, args: &[&str]) -> Option<Output>;
}

/// The real `Runner`, backed by `std::process::Command`.
struct SystemRunner;

impl Runner for SystemRunner {
    fn run(&self, prog: &str, args: &[&str]) -> Option<Output> {
        // Windowless: the hook shim runs these too, from a harness that may have
        // no console, where a bare `schtasks` would flash one.
        dira_core::process::command(prog).args(args).output().ok()
    }
}

/// Does this PROCESS still exist? Distinct from [`is_up`], which asks whether the
/// control channel answers — a strictly weaker question, because the channel
/// keeps serving for the whole of `dirad`'s teardown (offline beat + WAL
/// checkpoint) and the process outlives it.
///
/// A probe failure reads as "not alive": the callers use this to decide whether
/// to escalate or give up, and both are safer than looping forever on a probe
/// that cannot answer.
fn pid_is_alive(pid: u32, runner: &dyn Runner, os: Os) -> bool {
    if os == Os::Windows {
        // `tasklist /FI "PID eq <pid>"` exits 0 whether or not anything
        // matched — a non-matching filter just prints an "INFO: No tasks are
        // running which match the specified criteria." line to stdout instead
        // of a nonzero exit code — so the exit status alone can't distinguish
        // alive from dead here, unlike the unix `kill -0` branch below. The
        // stdout content is the real signal: check the filtered listing
        // actually names `dirad` (its Image Name column) before calling it
        // alive.
        let filter = format!("PID eq {pid}");
        let Some(out) = runner.run("tasklist", &["/FI", &filter, "/NH"]) else {
            return false;
        };
        return out.status.success() && String::from_utf8_lossy(&out.stdout).contains("dirad");
    }

    let Some(out) = runner.run("kill", &["-0", &pid.to_string()]) else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    // `kill -0` answers "does this PID exist", which is not the same question as
    // "is this process running". A pid stays allocated after exit until its
    // parent reaps it, and `kill -0` succeeds on that zombie — SIGKILL included,
    // since there is nothing left to kill.
    //
    // `dira daemon start` spawns `dirad` and exits, so `dirad` is orphaned onto
    // pid 1. Any init reaps it immediately and this never shows. A container
    // whose pid 1 is not a reaper (`tail -f /dev/null`, the shape GitHub
    // Actions' container jobs use) never does, so the process reads as alive
    // forever: `stop` burned its whole grace budget, force-killed a corpse, and
    // then reported it could not confirm exit.
    //
    // A zombie IS exited for every purpose a caller here has: the kernel closed
    // its fds at exit, so D-0009's flock and the control socket are already
    // released and a replacement can bind. Treating it as alive is the bug.
    !pid_is_zombie(pid, runner, os)
}

/// True if `pid` exists but has already exited and is only awaiting reaping.
///
/// Two probes because there is no one portable answer. Linux — including the
/// musl/BusyBox images this matters most on — has `/proc`, which needs no
/// subprocess at all. macOS has no `/proc` and needs `ps`; that is also why
/// `ps` cannot be the single implementation, since BusyBox's `ps` supports
/// neither `-p` nor `-o`.
///
/// Anything unreadable answers `false`: a probe that cannot see is not evidence
/// of death, and over-reporting "exited" would let a replacement start against
/// a daemon that is genuinely still running (D-0019).
fn pid_is_zombie(pid: u32, runner: &dyn Runner, os: Os) -> bool {
    if os == Os::Linux {
        return std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| proc_stat_state(&stat))
            == Some('Z');
    }
    let Some(out) = runner.run("ps", &["-o", "state=", "-p", &pid.to_string()]) else {
        return false;
    };
    out.status.success()
        && String::from_utf8_lossy(&out.stdout)
            .trim_start()
            .starts_with('Z')
}

/// The process-state field of a `/proc/<pid>/stat` line.
///
/// The format is `pid (comm) state ...`, and `comm` is the raw executable name:
/// it can contain spaces *and* parentheses, so neither splitting on whitespace
/// nor finding the first `)` is safe. The kernel's own documented parse is to
/// anchor on the LAST `)`, which is what this does.
fn proc_stat_state(stat: &str) -> Option<char> {
    let after_comm = &stat[stat.rfind(')')? + 1..];
    after_comm.split_whitespace().next()?.chars().next()
}

/// Poll until `pid` is gone, up to `attempts × interval`. Returns whether exit
/// was actually observed.
///
/// This is the question the restart path has to ask and never did. It polled
/// [`is_up`] instead — but `dirad`'s control listener is a detached accept loop
/// that nothing cancels, and the shutdown notify fires only *after* the response
/// is written, so the pipe answers `Ping` throughout teardown. "Still answering"
/// therefore meant "still tearing down", not "wedged", and the old 5 s budget
/// sat below the ~8 s worst case (3 s offline beat + 5 s WAL checkpoint) — so a
/// daemon honouring the request exactly as designed got `taskkill /F` mid
/// checkpoint, and its replacement was spawned into a pipe whose handles had not
/// been released.
async fn wait_for_exit(
    pid: u32,
    runner: &dyn Runner,
    os: Os,
    attempts: u32,
    interval: std::time::Duration,
) -> bool {
    for _ in 0..attempts {
        if !pid_is_alive(pid, runner, os) {
            return true;
        }
        tokio::time::sleep(interval).await;
    }
    !pid_is_alive(pid, runner, os)
}

/// The pid in the pidfile, if it is alive. `None` if there is no pidfile, it
/// doesn't parse, or the pid is dead. Liveness is decided by `os` (through the
/// [`Runner`] seam), not `cfg!`, mirroring how the launchd/systemd detection
/// below branches on `os` — so the windows probe is unit-testable from any host.
fn alive_pidfile_pid(config: &Config, runner: &dyn Runner, os: Os) -> Option<u32> {
    let contents = std::fs::read_to_string(pidfile(config)).ok()?;
    let pid: u32 = contents.trim().parse().ok()?;
    pid_is_alive(pid, runner, os).then_some(pid)
}

/// Work out how the daemon is currently supervised. See [`Supervision`] for
/// the possible outcomes and the order they're checked in.
pub async fn detect_supervision(config: &Config) -> Supervision {
    detect_supervision_with(config, &SystemRunner, current_os()).await
}

/// Whether `socket` is this instance's own control endpoint, the one its
/// registered service runs. Pure, so it is tested without a service manager. (The unit
/// tests of [`detect_supervision_with`] drive custom endpoints and treat them as
/// the default instance.)
fn is_default_endpoint(socket: &Path, default: &Path) -> bool {
    socket == default
}

async fn detect_supervision_with(config: &Config, runner: &dyn Runner, os: Os) -> Supervision {
    let service = Service::current();
    // The registered service (launchd agent, systemd unit, logon task, Run key)
    // runs the instance on its own endpoint. A daemon moved to another one with
    // `DIRA_SOCKET_PATH` is never what it supervises, so labelling it
    // "supervised by" the service was wrong, and acting on that label would
    // restart the user's real daemon instead.
    let default_instance =
        cfg!(test) || is_default_endpoint(&config.socket_path, &Config::default().socket_path);
    if default_instance && os == Os::Macos {
        if let Some(out) = runner.run("launchctl", &["list", &service.label]) {
            if out.status.success() {
                return Supervision::Launchd;
            }
        }
    }

    if default_instance && os == Os::Linux {
        if let Some(out) = runner.run("systemctl", &["--user", "is-active", &service.unit]) {
            if out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "active" {
                return Supervision::SystemdUser;
            }
        }
    }

    if default_instance && os == Os::Windows {
        if let Some(out) = runner.run("schtasks", &["/Query", "/TN", &service.task]) {
            if out.status.success() {
                return Supervision::ScheduledTask;
            }
        }
        // The HKCU Run-key fallback `install` uses when the task could not be
        // registered. See [`Supervision::RunKey`].
        if let Some(out) = runner.run(
            "reg",
            &[
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                &service.task,
            ],
        ) {
            if out.status.success() {
                return Supervision::RunKey;
            }
        }
    }

    if let Some(pid) = alive_pidfile_pid(config, runner, os) {
        return Supervision::Pidfile(pid);
    }

    if let Ok(Response::DaemonInfo { pid, .. }) =
        client::send(&config.socket_path, &Request::DaemonInfo).await
    {
        return Supervision::Socket(pid);
    }

    Supervision::NotRunning
}

/// What is registered to run the daemon, whether or not it is running now.
///
/// Distinct from [`Supervision`], which describes the RUNNING daemon. The two
/// differ exactly when the daemon is down, which is when the hook shim's
/// autostart asks. A stopped systemd unit reports `is-active` false, so
/// detection says `NotRunning`, yet the unit is still installed with
/// `Restart=always`. A bare spawn beside it would hold the single-instance guard
/// and respawn-loop the unit (D-0009).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Registration {
    Launchd,
    SystemdUser,
    ScheduledTask,
    RunKey,
    None,
}

pub(crate) fn registration() -> Registration {
    registration_with(&SystemRunner, current_os())
}

fn registration_with(runner: &dyn Runner, os: Os) -> Registration {
    let service = Service::current();
    let home = dira_core::config::home_dir().ok();
    let home = home.as_deref();
    match os {
        Os::Macos if home.is_some_and(|h| service.plist_path(h).exists()) => Registration::Launchd,
        Os::Linux if home.is_some_and(|h| service.unit_path(h).exists()) => {
            Registration::SystemdUser
        }
        Os::Windows => {
            let ok = |prog: &str, args: &[&str]| {
                runner.run(prog, args).is_some_and(|o| o.status.success())
            };
            if ok("schtasks", &["/Query", "/TN", &service.task]) {
                Registration::ScheduledTask
            } else if ok("reg", &["query", RUN_KEY, "/v", &service.task]) {
                Registration::RunKey
            } else {
                Registration::None
            }
        }
        _ => Registration::None,
    }
}

/// Ask the registered service manager to start the daemon, quietly (the hook
/// shim must never write to stdout). `false` when nothing that can start it is
/// registered (the Run key only runs at logon), and the caller spawns it
/// itself.
pub(crate) fn start_registered(reg: Registration) -> bool {
    start_registered_with(reg, &SystemRunner)
}

fn start_registered_with(reg: Registration, runner: &dyn Runner) -> bool {
    let service = Service::current();
    let ok = |prog: &str, args: &[&str]| runner.run(prog, args).is_some_and(|o| o.status.success());
    match reg {
        Registration::Launchd => {
            let Some(uid) = runner
                .run("id", &["-u"])
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            else {
                return false;
            };
            ok(
                "launchctl",
                &["kickstart", &format!("gui/{uid}/{}", service.label)],
            )
        }
        Registration::SystemdUser => ok(
            "systemctl",
            &["--user", "start", "--no-block", &service.unit],
        ),
        Registration::ScheduledTask => ok("schtasks", &["/Run", "/TN", &service.task]),
        Registration::RunKey | Registration::None => false,
    }
}

/// `launchctl kickstart -k gui/<uid>/<label>`, falling back to
/// `launchctl stop <label>` on older macOS (the plist's `KeepAlive`
/// respawns it — from the *current* `ProgramArguments` path, so this still
/// picks up a swapped inode from an update). Errors with the exact manual
/// command on total failure, rather than reporting success silently.
fn restart_launchd(runner: &dyn Runner) -> Result<()> {
    let label = Service::current().label;
    let uid = runner
        .run("id", &["-u"])
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty());

    if let Some(uid) = &uid {
        let target = format!("gui/{uid}/{label}");
        if let Some(out) = runner.run("launchctl", &["kickstart", "-k", &target]) {
            if out.status.success() {
                println!("launchctl kickstart -k {target}");
                return Ok(());
            }
        }
    }

    if let Some(out) = runner.run("launchctl", &["stop", &label]) {
        if out.status.success() {
            println!("launchctl stop {label} (KeepAlive will respawn it)");
            return Ok(());
        }
    }

    anyhow::bail!(
        "could not restart the launchd agent automatically — run this yourself:\n  \
         launchctl kickstart -k gui/$(id -u)/{label}"
    )
}

/// `systemctl --user restart <unit>`. Errors with the exact manual
/// command on failure — the common real-world case is a headless box without
/// `loginctl enable-linger`, where `systemctl --user` may not even be
/// reachable, and that failure must be visible, not swallowed.
fn restart_systemd(runner: &dyn Runner) -> Result<()> {
    let unit = Service::current().unit;
    if let Some(out) = runner.run("systemctl", &["--user", "restart", &unit]) {
        if out.status.success() {
            println!("systemctl --user restart {unit}");
            return Ok(());
        }
    }

    anyhow::bail!(
        "could not restart the systemd-user unit automatically (headless box without \
         `loginctl enable-linger`? systemd --user unreachable?) — run this yourself:\n  \
         systemctl --user restart {unit}"
    )
}

/// Restart a windows daemon supervised by the scheduled task or Run-key
/// fallback (see [`Supervision::ScheduledTask`]): stop the running daemon and
/// CONFIRM IT EXITED, then relaunch via `schtasks /Run`, the same start-now step
/// `install` uses.
///
/// This used to send `Shutdown`, wait 5 s, **discard the result**, and run
/// `schtasks /Run` regardless — no force-kill on this path at all. That is a
/// guaranteed second daemon rather than a race whenever the old one is slow,
/// wedged, or unreachable, and it is the branch every user who ran
/// `dira daemon install` takes. `detect_supervision` returns `ScheduledTask` on
/// mere *registration*, returning before the pidfile probe, so the pid is
/// resolved here explicitly rather than inherited from detection.
///
/// With no resolvable pid and something still answering, this refuses and prints
/// manual instructions, rather than starting a second daemon beside the first.
async fn restart_scheduled_task(config: &Config, runner: &dyn Runner) -> Result<()> {
    restart_scheduled_task_with(config, runner, STOP_GRACE_ATTEMPTS, STOP_GRACE_INTERVAL).await
}

/// [`restart_scheduled_task`] with an injectable grace budget — see
/// [`restart_bare_with`].
async fn restart_scheduled_task_with(
    config: &Config,
    runner: &dyn Runner,
    attempts: u32,
    interval: std::time::Duration,
) -> Result<()> {
    let task = Service::current().task;
    let relaunch = format!("schtasks /Run /TN {task}");
    stop_windows_confirmed(config, runner, attempts, interval, &relaunch).await?;

    if let Some(out) = runner.run("schtasks", &["/Run", "/TN", &task]) {
        if out.status.success() {
            println!("{relaunch}");
            return Ok(());
        }
    }

    anyhow::bail!(
        "could not restart the scheduled task automatically — run this yourself:\n  \
         {relaunch}"
    )
}

/// Restart a daemon launched by the HKCU Run key: there is no supervisor to ask,
/// so stop it (confirmed exit, D-0019) and spawn the replacement directly, the
/// same windowless spawn `dira daemon start` uses.
async fn restart_run_key(config: &Config, runner: &dyn Runner) -> Result<()> {
    stop_windows_confirmed(
        config,
        runner,
        STOP_GRACE_ATTEMPTS,
        STOP_GRACE_INTERVAL,
        "dira daemon start",
    )
    .await?;
    std::fs::remove_file(pidfile(config)).ok();
    start(config).await
}

/// Stop a windows daemon and CONFIRM its process exited (D-0019), or refuse.
/// `Ok` also when nothing is running. `relaunch` is the command the refusal
/// messages tell the user to run once they have stopped it by hand.
///
/// The pid is resolved here (pidfile, else `DaemonInfo`) rather than inherited
/// from detection, because detection returns on mere task/key registration.
async fn stop_windows_confirmed(
    config: &Config,
    runner: &dyn Runner,
    attempts: u32,
    interval: std::time::Duration,
    relaunch: &str,
) -> Result<()> {
    let pid = match alive_pidfile_pid(config, runner, Os::Windows) {
        Some(p) => Some(p),
        None => match client::send(&config.socket_path, &Request::DaemonInfo).await {
            Ok(Response::DaemonInfo { pid, .. }) => Some(pid),
            _ => None,
        },
    };

    match pid {
        Some(pid) => {
            if !graceful_then_force(
                config,
                &pid.to_string(),
                runner,
                Os::Windows,
                attempts,
                interval,
            )
            .await
            {
                anyhow::bail!(
                    "dirad (pid {pid}) did not exit — refusing to start a second daemon \
                     beside it. Stop it yourself, then start it again:\n  \
                     taskkill /PID {pid} /F\n  {relaunch}"
                );
            }
        }
        // Nothing there and no pid: nothing to stop, so relaunching is safe.
        // Anything else with no resolvable pid is refused.
        //
        // The tri-state `reach` rather than `is_up` (D-0016): `is_up` collapses
        // ERROR_ACCESS_DENIED into "down", so an elevated daemon refusing this
        // non-elevated caller would read as "nothing running" — and this is
        // precisely the function that would then launch a second one beside it.
        None => match reach(config).await {
            client::Reach::Down => {}
            client::Reach::Up => anyhow::bail!(
                "a dirad is answering but its pid could not be determined — refusing \
                 to start a second daemon beside it. Stop it via Task Manager, then:\n  \
                 {relaunch}"
            ),
            client::Reach::Denied => anyhow::bail!(
                "a dirad is running but refuses this connection — it was very likely \
                 started with different privileges (e.g. from an Administrator \
                 terminal). Refusing to start a second daemon beside it. Stop it from \
                 a terminal at the same privilege level, then:\n  \
                 {relaunch}"
            ),
            // Busy means a daemon IS listening, every instance just happened to
            // be taken. That is emphatically not "nothing running".
            client::Reach::Busy => anyhow::bail!(
                "a dirad is listening but every pipe instance was busy — refusing to \
                 start a second daemon beside it. Retry in a moment:\n  \
                 dira daemon restart"
            ),
            // An unclassified connect error is not evidence of absence either.
            client::Reach::Other => anyhow::bail!(
                "could not determine whether a dirad is running — refusing to start a \
                 second daemon beside it. Check `dira daemon status` first."
            ),
        },
    }
    Ok(())
}

/// Kill the `dirad` at `pid` answering on `sock` (escalating to `-9` if it
/// doesn't let go within 5s), then remove its pidfile and socket file so
/// nothing stumbles over a stale rendezvous point afterward. Split out from
/// [`restart_bare`] so the cleanup half is unit-testable without spawning a
/// real daemon — starting one is still the part no test here attempts.
///
/// Unix shape (`kill`, files beside the socket): windows bare daemons go
/// through [`graceful_then_force`] in [`restart_bare`] instead — a
/// pipe endpoint has no files to clean, and windows has no `kill`.
async fn reap(pid: u32, sock: &Path, runner: &dyn Runner) {
    let _ = runner.run("kill", &[&pid.to_string()]);

    let mut still_up = true;
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        if !answers(sock).await {
            still_up = false;
            break;
        }
    }
    if still_up {
        let _ = runner.run("kill", &["-9", &pid.to_string()]);
    }

    std::fs::remove_file(pidfile_beside(sock)).ok();
    std::fs::remove_file(sock).ok();
}

/// Kill a bare (non-service-managed) `dirad` we found by pidfile or by asking
/// the socket, then reuse [`start`] to bring it back — the plain dev/dogfood
/// path `install()` doesn't touch.
async fn restart_bare(config: &Config, pid: u32, runner: &dyn Runner, os: Os) -> Result<()> {
    restart_bare_with(
        config,
        pid,
        runner,
        os,
        STOP_GRACE_ATTEMPTS,
        STOP_GRACE_INTERVAL,
    )
    .await
}

/// [`restart_bare`] with an injectable grace budget, so tests can exercise the
/// refuse-to-spawn branch on a few milliseconds instead of the real 15 s window
/// — the same seam, and for the same reason, as
/// [`graceful_then_force`]'s parameters.
async fn restart_bare_with(
    config: &Config,
    pid: u32,
    runner: &dyn Runner,
    os: Os,
    attempts: u32,
    interval: std::time::Duration,
) -> Result<()> {
    if os == Os::Windows {
        // Confirm the PROCESS is gone before spawning a replacement. On windows
        // the single-instance guard is the pipe bind, and the pipe name stays
        // taken until the old process's handles are released — so starting while
        // it lingers races a guard that cannot yet refuse, and the replacement
        // either dies on `first_pipe_instance` (leaving zero daemons) or, on the
        // scheduled-task path, lands beside a live one.
        if !graceful_then_force(
            config,
            &pid.to_string(),
            runner,
            Os::Windows,
            attempts,
            interval,
        )
        .await
        {
            // Deliberately leave the pidfile: it is the only remaining handle on
            // a process we could not stop, and deleting it would make the
            // survivor untrackable by `daemon status`/`stop`.
            anyhow::bail!(
                "dirad (pid {pid}) did not exit after a graceful shutdown and a forced kill — \
                 refusing to start a second daemon beside it. Stop it yourself, then \
                 `dira daemon start`:\n  taskkill /PID {pid} /F"
            );
        }
        std::fs::remove_file(pidfile(config)).ok();
    } else {
        reap(pid, &config.socket_path, runner).await;
    }
    start(config).await
}

/// Poll `DaemonInfo` for up to 10s and report the version the daemon that
/// answers is running — the final check that a restart actually landed a new,
/// live process, regardless of which supervision mode restarted it.
async fn wait_up_and_report(config: &Config) -> Result<()> {
    for _ in 0..100 {
        if let Ok(Response::DaemonInfo { version, pid, .. }) =
            client::send(&config.socket_path, &Request::DaemonInfo).await
        {
            println!("dirad restarted (pid {pid}, version {version})");
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    anyhow::bail!("dirad did not come back up within 10s after restart")
}

/// Restart the daemon, however it is currently supervised.
///
/// Detects [`Supervision`], restarts the way that supervisor expects, then
/// polls until the daemon answers again and reports its version. A
/// service-managed restart that fails prints the exact command to run by
/// hand rather than pretending it succeeded; a daemon that wasn't running is
/// a no-op, not an error.
pub async fn restart(config: &Config) -> Result<()> {
    restart_with(config, &SystemRunner, current_os()).await
}

async fn restart_with(config: &Config, runner: &dyn Runner, os: Os) -> Result<()> {
    let supervision = detect_supervision_with(config, runner, os).await;
    println!("supervision: {supervision:?}");

    match &supervision {
        Supervision::Launchd => restart_launchd(runner)?,
        Supervision::SystemdUser => restart_systemd(runner)?,
        Supervision::ScheduledTask => restart_scheduled_task(config, runner).await?,
        Supervision::RunKey => restart_run_key(config, runner).await?,
        Supervision::Pidfile(pid) | Supervision::Socket(pid) => {
            restart_bare(config, *pid, runner, os).await?;
        }
        Supervision::NotRunning => {
            println!("daemon was not running");
            return Ok(());
        }
    }

    wait_up_and_report(config).await
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    fn info(version: &str) -> Info {
        Info {
            version: version.to_string(),
            schema_version: "3".into(),
            pid: 1,
            uptime_seconds: 0,
            http_ingress_error: None,
            control_channel_warning: None,
            db_path: None,
            storage_warning: None,
            device_key_waiting_since: None,
        }
    }

    fn probe_of(info: Option<Info>, answered_ping: bool) -> DaemonProbe {
        DaemonProbe {
            reach: if answered_ping {
                client::Reach::Up
            } else {
                client::Reach::Down
            },
            info,
            answered_ping,
            unexpected: false,
        }
    }

    /// install.sh keys a restart-after-upgrade decision off `dira daemon
    /// status`'s exit code. This is that contract, pinned away from the printing.
    #[test]
    fn running_matches_the_install_sh_contract() {
        assert!(probe_of(Some(info("0.3.0")), true).running());
        assert!(probe_of(None, true).running());
        assert!(!probe_of(None, false).running());
    }

    #[test]
    fn status_line_reports_degradation_only_from_daemon_info() {
        let sock = Path::new("/run/dira.sock");
        let mut degraded = info("0.3.0");
        degraded.http_ingress_error = Some("port busy".into());
        assert!(probe_of(Some(degraded), true)
            .status_line(sock)
            .contains("DEGRADED"));
        // A daemon too old for `DaemonInfo` is up, not degraded.
        assert_eq!(
            probe_of(None, true).status_line(sock),
            up_message(sock, None)
        );
        assert_eq!(probe_of(None, false).status_line(sock), "dirad: down");
    }

    /// `dira daemon status --json` carries what the text prints, plus the
    /// machine-readable supervision kind, under stable snake_case keys.
    #[test]
    fn status_json_has_the_documented_shape() {
        let sock = Path::new("/run/dira.sock");
        let mut degraded = info("0.3.0");
        degraded.http_ingress_error = Some("port busy".into());
        let v = status_json(&probe_of(Some(degraded), true), sock, &Supervision::Launchd);
        assert_eq!(v["running"], true);
        assert_eq!(v["state"], "up");
        assert_eq!(v["degraded"], true);
        assert_eq!(v["socket"], "/run/dira.sock");
        assert_eq!(v["supervision"], "launchd");
        assert_eq!(v["supervision_label"], "launchd");
        assert_eq!(v["daemon"]["version"], "0.3.0");
        assert_eq!(v["daemon"]["pid"], 1);
        assert_eq!(v["daemon"]["http_ingress_error"], "port busy");
        // `Info` is serialized by derive, so its field names are the keys:
        // pin the whole set so a field rename cannot slip through.
        let mut got: Vec<&str> = v["daemon"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut want = vec![
            "version",
            "schema_version",
            "pid",
            "uptime_seconds",
            "db_path",
            "http_ingress_error",
            "control_channel_warning",
            "storage_warning",
            "device_key_waiting_since",
        ];
        got.sort_unstable();
        want.sort_unstable();
        assert_eq!(got, want);

        let down = status_json(&probe_of(None, false), sock, &Supervision::NotRunning);
        assert_eq!(down["running"], false);
        assert_eq!(down["state"], "down");
        assert_eq!(down["supervision"], "not_running");
        assert!(down["supervision_label"].is_null());
        assert!(down["daemon"].is_null());
    }

    /// A refusing daemon is `denied`, never `down` (D-0016).
    #[test]
    fn a_refusing_daemon_is_denied_not_down() {
        let mut p = probe_of(None, false);
        p.reach = client::Reach::Denied;
        assert_eq!(daemon_state(&p), "denied");
        p.reach = client::Reach::Busy;
        assert_eq!(daemon_state(&p), "busy");
        // Refusing or busy is not "running" for install.sh's exit code, and
        // the text keeps its `dirad: down` line.
        assert!(!p.running());
        assert_eq!(p.status_line(Path::new("/run/dira.sock")), "dirad: down");
    }

    /// `dira version --json` names both builds and the two comparisons the
    /// text form warns about.
    #[test]
    fn version_json_has_the_documented_shape() {
        let cli_db = Path::new("/home/u/.local/share/dira/dira.db");
        let mut i = info("0.3.0");
        i.db_path = Some("/var/root/dira.db".into());
        let v = version_json("0.4.0", "1.5.0", &probe_of(Some(i), true), cli_db);
        assert_eq!(v["version"], "0.4.0");
        assert_eq!(v["schema_version"], "1.5.0");
        assert_eq!(v["daemon_state"], "up");
        assert_eq!(v["daemon"]["version"], "0.3.0");
        assert_eq!(v["daemon"]["schema_version"], "3");
        assert_eq!(v["version_skew"], true);
        assert_eq!(v["store_divergence"]["daemon_db_path"], "/var/root/dira.db");
        assert_eq!(
            v["store_divergence"]["cli_db_path"],
            "/home/u/.local/share/dira/dira.db"
        );

        let mut same = info("0.4.0");
        same.db_path = Some(cli_db.display().to_string());
        let v = version_json("0.4.0", "1.5.0", &probe_of(Some(same), true), cli_db);
        assert_eq!(v["version_skew"], false);
        assert!(v["store_divergence"].is_null());

        // Not running: no daemon object, no invented skew.
        let v = version_json("0.4.0", "1.5.0", &probe_of(None, false), cli_db);
        assert_eq!(v["daemon_state"], "down");
        assert!(v["daemon"].is_null());
        assert_eq!(v["version_skew"], false);
    }

    #[test]
    fn version_skew_line_is_silent_when_they_match() {
        assert!(version_skew_line("0.3.0", "0.3.0").is_none());
        let line = version_skew_line("0.4.0", "0.3.0").expect("skew");
        assert!(line.contains("0.4.0") && line.contains("0.3.0"));
        assert!(line.contains("dira daemon stop && dira daemon start"));
    }

    #[test]
    fn supervision_label_covers_every_variant() {
        assert_eq!(
            supervision_label(&Supervision::Launchd).as_deref(),
            Some("launchd")
        );
        assert_eq!(
            supervision_label(&Supervision::SystemdUser).as_deref(),
            Some("systemd --user")
        );
        assert_eq!(
            supervision_label(&Supervision::ScheduledTask).as_deref(),
            Some("scheduled task")
        );
        assert_eq!(
            supervision_label(&Supervision::RunKey).as_deref(),
            Some("Run key (starts at logon)")
        );
        assert_eq!(
            supervision_label(&Supervision::Pidfile(7)).as_deref(),
            Some("pidfile (pid 7)")
        );
        assert_eq!(
            supervision_label(&Supervision::Socket(7)).as_deref(),
            Some("unmanaged (pid 7, no pidfile)")
        );
        // Nothing running has nothing to say — this reproduces the early
        // `return` `print_supervision` used to do inline.
        assert!(supervision_label(&Supervision::NotRunning).is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::process::ExitStatus;

    /// Build a fake `ExitStatus` from a process exit code. `ExitStatusExt` is
    /// split by platform (unix's `from_raw` takes the raw wait(2) status word,
    /// shifted; windows' takes a plain `u32` exit code) — this hides the split
    /// behind one signature so `FakeRunner` compiles and behaves the same way
    /// on every host `cargo test -p dira` runs on.
    #[cfg(unix)]
    fn fake_exit_status(code: i32) -> ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        ExitStatus::from_raw(code << 8)
    }
    #[cfg(windows)]
    fn fake_exit_status(code: i32) -> ExitStatus {
        use std::os::windows::process::ExitStatusExt;
        ExitStatus::from_raw(code as u32)
    }

    /// A scripted [`Runner`]: `key(prog, args) -> (exit_code, stdout)`. A
    /// missing key means the command wasn't stubbed and behaves like
    /// `Command::spawn` failing to find it — `run` returns `None`, exactly
    /// like a real `Runner::run` when `launchctl`/`systemctl`/`schtasks` isn't
    /// installed. Every call (stubbed or not) is recorded in `calls` so tests
    /// can assert a command was (or wasn't) invoked, not just what it would
    /// have returned.
    #[derive(Default)]
    pub(super) struct FakeRunner {
        responses: HashMap<String, (i32, String)>,
        calls: std::cell::RefCell<Vec<String>>,
        /// When set, `tasklist` reports the process alive until a `taskkill` has
        /// been issued, then reports it gone. Models the one transition the
        /// restart sequence turns on.
        dies_when_killed: bool,
    }

    impl FakeRunner {
        pub(super) fn returning(
            mut self,
            prog: &str,
            args: &[&str],
            code: i32,
            stdout: &str,
        ) -> Self {
            self.responses
                .insert(key(prog, args), (code, stdout.to_string()));
            self
        }

        /// `tasklist` reports alive until `taskkill` runs, then reports gone.
        fn dying_when_killed(mut self) -> Self {
            self.dies_when_killed = true;
            self
        }

        /// `tasklist` always reports the process alive — a daemon that survives
        /// even a forced kill (the access-denied-against-elevated case).
        fn always_alive(self) -> Self {
            self.returning(
                "tasklist",
                &["/FI", "PID eq 4242", "/NH"],
                0,
                "dirad.exe                     4242 Console   1     12,345 K",
            )
        }

        /// The container case: `kill -0` keeps succeeding because the pid is a
        /// zombie nobody has reaped, and `ps` reports state `Z`.
        fn zombie_unix(self) -> Self {
            self.returning("kill", &["-0", "4242"], 0, "").returning(
                "ps",
                &["-o", "state=", "-p", "4242"],
                0,
                "Z+\n",
            )
        }

        /// The unix twin of [`Self::always_alive`]: `kill -0` keeps succeeding,
        /// so the process is never confirmed gone however hard it is signalled.
        fn always_alive_unix(self) -> Self {
            self.returning("kill", &["-0", "4242"], 0, "")
        }

        fn called(&self, prog: &str, args: &[&str]) -> bool {
            self.calls.borrow().contains(&key(prog, args))
        }
    }

    fn key(prog: &str, args: &[&str]) -> String {
        std::iter::once(prog)
            .chain(args.iter().copied())
            .collect::<Vec<_>>()
            .join(" ")
    }

    impl Runner for FakeRunner {
        fn run(&self, prog: &str, args: &[&str]) -> Option<Output> {
            self.calls.borrow_mut().push(key(prog, args));
            // A live process that stops being live once it is killed. Static
            // responses can't express that, and the whole point of the restart
            // sequence is the transition — "still listed" before the kill,
            // "gone" after it.
            // The unix liveness probe, with the same transition: `kill -0`
            // succeeds until the process has been signalled, then fails.
            if self.dies_when_killed && prog == "kill" && args.first() == Some(&"-0") {
                let signalled = self
                    .calls
                    .borrow()
                    .iter()
                    .any(|c| c.starts_with("kill ") && !c.starts_with("kill -0 "));
                return Some(Output {
                    status: fake_exit_status(i32::from(signalled)),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                });
            }
            if self.dies_when_killed && prog == "tasklist" {
                let killed = self
                    .calls
                    .borrow()
                    .iter()
                    .any(|c| c.starts_with("taskkill "));
                return Some(Output {
                    status: fake_exit_status(0),
                    stdout: if killed {
                        b"INFO: No tasks are running which match the specified criteria.".to_vec()
                    } else {
                        b"dirad.exe                     4242 Console   1     12,345 K".to_vec()
                    },
                    stderr: Vec::new(),
                });
            }
            let (code, stdout) = self.responses.get(&key(prog, args))?;
            Some(Output {
                status: fake_exit_status(*code),
                stdout: stdout.as_bytes().to_vec(),
                stderr: Vec::new(),
            })
        }
    }

    /// A unique temp dir per test, mirroring `project.rs`'s `temp_repo_dir` —
    /// pid + a clock suffix so parallel tests never collide.
    ///
    /// Deliberately terse. Everything here ends up inside a `sun_path`, which
    /// caps at 104 bytes on macOS, and `$TMPDIR` alone eats ~49 of those on a
    /// stock mac. A descriptive directory name is what pushed five of these
    /// tests over the limit — they passed under a short `$TMPDIR` locally and
    /// failed in CI with a bare `InvalidInput`. `sock_in` re-checks the budget
    /// so a future long tag fails with an explanation instead of that.
    ///
    /// Unix-only: windows `test_config` builds a pipe name instead of a socket
    /// file, so nothing there needs a temp dir — ungated this is dead code
    /// under the windows CI job's `-D warnings`.
    #[cfg(unix)]
    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        // Hex-truncated: the low 32 bits of the nanosecond clock still separate
        // parallel tests, in 8 characters instead of 19.
        let base = std::env::temp_dir().join(format!(
            "ds-{tag}-{}-{:x}",
            std::process::id(),
            uniq & 0xffff_ffff
        ));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    /// The longest path `UnixListener::bind` accepts: `sun_path` is 104 bytes
    /// on macOS, 108 on Linux. Assert against the smaller so a path that would
    /// only fail on macOS fails everywhere.
    #[cfg(unix)]
    const SUN_MAX: usize = 104;

    /// A socket path inside a fresh temp dir, checked against [`SUN_MAX`] so an
    /// over-long path names itself instead of surfacing as `InvalidInput` from
    /// deep inside a bind.
    #[cfg(unix)]
    fn sock_in(tag: &str, name: &str) -> PathBuf {
        let path = temp_dir(tag).join(name);
        assert!(
            path.as_os_str().len() < SUN_MAX,
            "test socket path is {} bytes, over the {SUN_MAX}-byte sun_path limit: {} \
             — shorten the tag",
            path.as_os_str().len(),
            path.display(),
        );
        path
    }

    fn test_config(tag: &str) -> Config {
        // unix: a socket file in a fresh temp dir (budget-checked by
        // `sock_in`). windows: a filesystem path is NOT a valid pipe name, so
        // build a uniquely-named pipe endpoint instead — nothing is created on
        // disk for it, and `pidfile()` keys off the endpoint name for per-test
        // isolation.
        #[cfg(unix)]
        let socket_path = sock_in(tag, "d.sock");
        #[cfg(windows)]
        let socket_path = std::path::PathBuf::from(format!(
            r"\\.\pipe\dira-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        Config {
            socket_path,
            ..Config::default()
        }
    }

    /// Write a pidfile for `config`, creating its parent first — on windows the
    /// pidfile lives under the per-user data dir, which need not exist yet on a
    /// fresh machine/CI runner (prod `start()` does the same `create_dir_all`).
    fn write_pidfile(config: &Config, contents: &str) {
        let pf = pidfile(config);
        if let Some(parent) = pf.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(pf, contents).unwrap();
    }

    /// Answer one `DaemonInfo` request on an accepted connection with a
    /// canned response carrying `pid` — a minimal stand-in for a running
    /// `dirad`, speaking the same length-prefixed-JSON framing as
    /// `client::send` (via `dira_ipc`), so `detect_supervision`'s socket
    /// fallback can be exercised without a real daemon.
    async fn respond_daemon_info(mut stream: dira_ipc::Stream, pid: u32) {
        if dira_ipc::read_frame(&mut stream).await.is_err() {
            return;
        }

        let resp = Response::DaemonInfo {
            version: "9.9.9-test".to_string(),
            schema_version: "1".to_string(),
            pid,
            uptime_seconds: 1,
            http_ingress_error: None,
            control_channel_warning: None,
            db_path: None,
            storage_warning: None,
            device_key_waiting_since: None,
        };
        let bytes = serde_json::to_vec(&resp).unwrap();
        let _ = dira_ipc::write_frame(&mut stream, &bytes).await;
    }

    // -- the "up" line, incl. the degraded-ingress flag ----------------------

    // -- the store-divergence line -------------------------------------------
    //
    // The elevated / service-account case: `project_dirs()` resolves on BOTH
    // sides, so neither process can detect it alone — the daemon is happily
    // writing into one profile's AppData while `dira` reads another's and finds
    // an empty database. Comparing the two answers is the only way to see it.

    /// Without a systemd user session nothing would run the unit, so nothing is
    /// installed, and the caller hears it before the running daemon is stopped.
    #[test]
    fn a_service_nobody_would_run_is_refused() {
        let env: &[&str] = &["--user", "show-environment"];
        let dead = FakeRunner::default().returning("systemctl", env, 1, "");
        assert!(service_manager_answers(&dead, Os::Linux).is_err());
        assert!(service_manager_answers(&FakeRunner::default(), Os::Linux).is_err());
        let up = FakeRunner::default().returning("systemctl", env, 0, "HOME=/h");
        assert!(service_manager_answers(&up, Os::Linux).is_ok());
        for os in [Os::Macos, Os::Windows] {
            assert!(service_manager_answers(&FakeRunner::default(), os).is_ok());
        }
    }

    #[test]
    fn store_divergence_is_quiet_when_the_paths_agree() {
        assert!(
            store_divergence_line(
                Path::new("/home/u/.local/share/dira/dira.db"),
                Some("/home/u/.local/share/dira/dira.db")
            )
            .is_none(),
            "the normal case must not nag"
        );
    }

    #[test]
    fn store_divergence_names_both_paths_when_they_differ() {
        let line = store_divergence_line(
            Path::new("/Users/me/Library/Application Support/dira/dira.db"),
            Some("C:\\Windows\\system32\\config\\systemprofile\\AppData\\dira.db"),
        )
        .expect("a divergence must be reported");
        assert!(
            line.contains("/Users/me/Library/Application Support/dira/dira.db"),
            "must name the CLI's store, got: {line}"
        );
        assert!(
            line.contains("systemprofile"),
            "must name the DAEMON's store, got: {line}"
        );
        assert!(
            line.to_lowercase().contains("elevated")
                || line.to_lowercase().contains("different user"),
            "must name the likely cause, got: {line}"
        );
    }

    #[test]
    fn store_divergence_is_quiet_against_an_older_daemon() {
        // A pre-upgrade daemon omits `db_path`. Unknown is not divergent, and
        // inventing a warning from a missing field would be worse than silence.
        assert!(store_divergence_line(Path::new("/x/dira.db"), None).is_none());
    }

    #[test]
    fn up_message_is_plain_when_the_daemon_is_healthy() {
        let msg = up_message(std::path::Path::new("/x/dira.sock"), None);
        assert_eq!(msg, "dirad: up  (socket /x/dira.sock)");
    }

    #[test]
    fn up_message_flags_a_degraded_hook_ingress() {
        // A daemon whose ingress port is taken answers every control request
        // but captures nothing — it must not read as plain "up".
        let msg = up_message(
            std::path::Path::new("/x/dira.sock"),
            Some("could not bind the hook ingress on 127.0.0.1:8722: Address already in use"),
        );
        assert!(
            msg.to_lowercase().contains("degraded"),
            "must be flagged as degraded, got: {msg}"
        );
        assert!(
            msg.contains("8722"),
            "must carry the underlying reason, got: {msg}"
        );
    }

    // -- `status`'s exit-code contract ---------------------------------------

    #[tokio::test]
    async fn status_reports_running_when_the_daemon_answers() {
        let config = test_config("status-up");
        let mut listener = dira_ipc::Listener::bind(&config.socket_path).await.unwrap();
        tokio::spawn(async move {
            while let Ok(stream) = listener.accept().await {
                respond_daemon_info(stream, 111).await;
            }
        });

        let got = status(&config).await;
        assert!(got.unwrap());
    }

    #[tokio::test]
    async fn status_reports_not_running_when_nothing_answers() {
        let config = test_config("status-down");
        let got = status(&config).await;
        assert!(!got.unwrap());
    }

    // -- the `Supervision` branches ------------------------------------------

    #[tokio::test]
    async fn detect_supervision_launchd_when_launchctl_list_succeeds() {
        let config = test_config("launchd");
        let runner =
            FakeRunner::default().returning("launchctl", &["list", "sh.dirahq.dirad-v1"], 0, "");
        let got = detect_supervision_with(&config, &runner, Os::Macos).await;
        assert_eq!(got, Supervision::Launchd);
    }

    #[tokio::test]
    async fn detect_supervision_ignores_launchd_probe_off_macos() {
        // Same stub, but the host isn't macOS — the launchd probe must not
        // even run, so this falls through to NotRunning rather than lying.
        let config = test_config("launchd-off-platform");
        let runner =
            FakeRunner::default().returning("launchctl", &["list", "sh.dirahq.dirad-v1"], 0, "");
        let got = detect_supervision_with(&config, &runner, Os::Linux).await;
        assert_eq!(got, Supervision::NotRunning);
    }

    #[tokio::test]
    async fn detect_supervision_systemd_user_when_unit_is_active() {
        let config = test_config("systemd");
        let runner = FakeRunner::default().returning(
            "systemctl",
            &["--user", "is-active", "dirad-v1.service"],
            0,
            "active\n",
        );
        let got = detect_supervision_with(&config, &runner, Os::Linux).await;
        assert_eq!(got, Supervision::SystemdUser);
    }

    #[tokio::test]
    async fn detect_supervision_systemd_user_ignored_when_unit_inactive() {
        let config = test_config("systemd-inactive");
        let runner = FakeRunner::default().returning(
            "systemctl",
            &["--user", "is-active", "dirad-v1.service"],
            3,
            "inactive\n",
        );
        let got = detect_supervision_with(&config, &runner, Os::Linux).await;
        assert_eq!(got, Supervision::NotRunning);
    }

    #[tokio::test]
    async fn detect_supervision_scheduled_task_when_schtasks_query_succeeds() {
        let config = test_config("schtasks");
        let runner = FakeRunner::default().returning(
            "schtasks",
            &["/Query", "/TN", "DiraDaemon-v1"],
            0,
            "TaskName: DiraDaemon-v1\nStatus: Ready\n",
        );
        let got = detect_supervision_with(&config, &runner, Os::Windows).await;
        assert_eq!(got, Supervision::ScheduledTask);
    }

    #[tokio::test]
    async fn detect_supervision_run_key_when_schtasks_query_fails() {
        // `schtasks /Query` fails (task never registered, e.g. `install` took
        // the HKCU Run-key fallback), but `reg query` finds the fallback key.
        // Its own variant: there is no task to `/Run` on restart.
        let config = test_config("run-key");
        let runner = FakeRunner::default()
            .returning(
                "schtasks",
                &["/Query", "/TN", "DiraDaemon-v1"],
                1,
                "ERROR:\n",
            )
            .returning(
                "reg",
                &[
                    "query",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v",
                    "DiraDaemon-v1",
                ],
                0,
                "DiraDaemon-v1    REG_SZ    \"C:\\bin\\dirad.exe\"\n",
            );
        let got = detect_supervision_with(&config, &runner, Os::Windows).await;
        assert_eq!(got, Supervision::RunKey);
    }

    #[tokio::test]
    async fn detect_supervision_ignores_scheduled_task_probes_off_windows() {
        let config = test_config("schtasks-off-platform");
        let runner =
            FakeRunner::default().returning("schtasks", &["/Query", "/TN", "DiraDaemon-v1"], 0, "");
        let got = detect_supervision_with(&config, &runner, Os::Linux).await;
        assert_eq!(got, Supervision::NotRunning);
    }

    #[tokio::test]
    async fn detect_supervision_falls_through_to_pidfile_when_windows_service_probes_fail() {
        let config = test_config("schtasks-missing");
        let pid = std::process::id();
        write_pidfile(&config, &pid.to_string());
        let filter = format!("PID eq {pid}");
        let runner = FakeRunner::default()
            .returning(
                "schtasks",
                &["/Query", "/TN", "DiraDaemon-v1"],
                1,
                "ERROR:\n",
            )
            .returning(
                "tasklist",
                &["/FI", &filter, "/NH"],
                0,
                "dirad.exe   1234 Console   1   12,345 K\n",
            );
        let got = detect_supervision_with(&config, &runner, Os::Windows).await;
        assert_eq!(got, Supervision::Pidfile(pid));
    }

    #[tokio::test]
    async fn detect_supervision_pidfile_when_process_alive() {
        let config = test_config("pidfile");
        let pid = std::process::id();
        write_pidfile(&config, &pid.to_string());
        let runner = FakeRunner::default().returning("kill", &["-0", &pid.to_string()], 0, "");
        let got = detect_supervision_with(&config, &runner, Os::Other).await;
        assert_eq!(got, Supervision::Pidfile(pid));
    }

    #[tokio::test]
    async fn detect_supervision_pidfile_ignored_when_process_dead() {
        let config = test_config("pidfile-dead");
        write_pidfile(&config, "999999");
        let runner = FakeRunner::default().returning("kill", &["-0", "999999"], 1, "");
        let got = detect_supervision_with(&config, &runner, Os::Other).await;
        assert_eq!(got, Supervision::NotRunning);
    }

    #[tokio::test]
    async fn detect_supervision_socket_when_daemon_answers_without_pidfile() {
        let config = test_config("socket");
        let fake_pid = 424_242u32;
        let mut listener = dira_ipc::Listener::bind(&config.socket_path).await.unwrap();
        tokio::spawn(async move {
            if let Ok(stream) = listener.accept().await {
                respond_daemon_info(stream, fake_pid).await;
            }
        });

        let runner = FakeRunner::default();
        let got = detect_supervision_with(&config, &runner, Os::Other).await;
        assert_eq!(got, Supervision::Socket(fake_pid));
    }

    #[tokio::test]
    async fn detect_supervision_not_running_when_nothing_answers() {
        let config = test_config("notrunning");
        let runner = FakeRunner::default();
        let got = detect_supervision_with(&config, &runner, Os::Other).await;
        assert_eq!(got, Supervision::NotRunning);
    }

    // -- windows liveness probe (`alive_pidfile_pid`) ------------------------

    #[test]
    fn alive_pidfile_pid_windows_alive_when_tasklist_lists_dirad() {
        let config = test_config("win-alive");
        let pid = 4242u32;
        write_pidfile(&config, &pid.to_string());
        let filter = format!("PID eq {pid}");
        let runner = FakeRunner::default().returning(
            "tasklist",
            &["/FI", &filter, "/NH"],
            0,
            "dirad.exe   4242 Console   1   12,345 K\n",
        );
        assert_eq!(alive_pidfile_pid(&config, &runner, Os::Windows), Some(pid));
    }

    #[test]
    fn alive_pidfile_pid_windows_dead_when_tasklist_reports_no_tasks() {
        // `tasklist` exits 0 even with no match — it's an INFO line on stdout,
        // not a nonzero exit — so this must be treated as dead despite the
        // successful exit status.
        let config = test_config("win-dead");
        let pid = 4242u32;
        write_pidfile(&config, &pid.to_string());
        let filter = format!("PID eq {pid}");
        let runner = FakeRunner::default().returning(
            "tasklist",
            &["/FI", &filter, "/NH"],
            0,
            "INFO: No tasks are running which match the specified criteria.\n",
        );
        assert_eq!(alive_pidfile_pid(&config, &runner, Os::Windows), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reap_removes_the_socket_and_pidfile() {
        // Nothing listens — the pid is already dead — but the socket file and
        // pidfile are still on disk, as they would be after a hard crash.
        // `reap` must clean both up so nothing trips on the stale rendezvous
        // point later.
        let sock = sock_in("reap", "l.sock");
        std::fs::write(&sock, b"").unwrap();
        std::fs::write(pidfile_beside(&sock), "999999").unwrap();

        let runner = FakeRunner::default();
        reap(999_999, &sock, &runner).await;

        assert!(!sock.exists(), "the socket file must be removed");
        assert!(
            !pidfile_beside(&sock).exists(),
            "the pidfile must be removed"
        );
    }

    // -- one instance's registration never names another's -------------------

    /// Each service definition starts `dirad` for its own instance and logs to
    /// its own file, and none reuses a 0.x name (DIRASH-0072).
    #[test]
    fn a_named_instance_registers_its_own_service() {
        let default = Service::of(Instance::parse("").unwrap());
        let dev = Service::of(Instance::parse("dev").unwrap());
        let home = Path::new("/h");
        assert_ne!(default.plist_path(home), dev.plist_path(home));
        assert_ne!(default.unit_path(home), dev.unit_path(home));
        assert!(!default.plist_path(home).ends_with("sh.dirahq.dirad.plist"));
        assert!(!default.unit_path(home).ends_with("dirad.service"));

        let plist = dev.plist("/b/dirad", "/h");
        assert!(plist.contains("<string>sh.dirahq.dirad-v1-dev</string>"));
        assert!(plist.contains(
            "<array><string>/b/dirad</string><string>--instance</string><string>dev</string></array>"
        ));
        assert!(plist.contains("/h/Library/Logs/dirad-v1-dev.log"));
        assert!(default
            .plist("/b/dirad", "/h")
            .contains("<string>--instance</string><string>default</string>"));

        assert!(dev
            .unit_file("/b/dirad")
            .contains("ExecStart=/b/dirad --instance dev\n"));
        assert!(default
            .unit_file("/b/dirad")
            .contains("ExecStart=/b/dirad --instance default\n"));

        let xml = logon_task_xml("dirad.exe", &dev.instance.daemon_args(), Some("u"));
        assert!(
            xml.contains("<Arguments>--instance dev</Arguments>"),
            "{xml}"
        );
    }

    // -- restart's per-mode command selection --------------------------------

    #[test]
    fn restart_launchd_uses_kickstart_when_id_and_launchctl_succeed() {
        let runner = FakeRunner::default()
            .returning("id", &["-u"], 0, "501\n")
            .returning(
                "launchctl",
                &["kickstart", "-k", "gui/501/sh.dirahq.dirad-v1"],
                0,
                "",
            );
        assert!(restart_launchd(&runner).is_ok());
    }

    #[test]
    fn restart_launchd_falls_back_to_stop_when_kickstart_unavailable() {
        let runner =
            FakeRunner::default().returning("launchctl", &["stop", "sh.dirahq.dirad-v1"], 0, "");
        assert!(restart_launchd(&runner).is_ok());
    }

    #[test]
    fn restart_launchd_errors_with_manual_command_when_both_fail() {
        let runner = FakeRunner::default();
        let err = restart_launchd(&runner).unwrap_err();
        assert!(err
            .to_string()
            .contains("launchctl kickstart -k gui/$(id -u)/sh.dirahq.dirad-v1"));
    }

    #[test]
    fn restart_systemd_succeeds_when_unit_restarts() {
        let runner = FakeRunner::default().returning(
            "systemctl",
            &["--user", "restart", "dirad-v1.service"],
            0,
            "",
        );
        assert!(restart_systemd(&runner).is_ok());
    }

    #[test]
    fn restart_systemd_errors_with_manual_command_when_unavailable() {
        let runner = FakeRunner::default();
        let err = restart_systemd(&runner).unwrap_err();
        assert!(err
            .to_string()
            .contains("systemctl --user restart dirad-v1.service"));
    }

    #[tokio::test]
    async fn restart_scheduled_task_runs_schtasks_run_after_graceful_shutdown_attempt() {
        let config = test_config("win-restart-task");
        // Nothing is listening at `config.socket_path`, so the graceful
        // `Shutdown` send fails immediately and `still_up_after` reports "not
        // up" on its very first check — this exercises the happy path without
        // a real multi-second wait.
        let runner =
            FakeRunner::default().returning("schtasks", &["/Run", "/TN", "DiraDaemon-v1"], 0, "");
        assert!(restart_scheduled_task(&config, &runner).await.is_ok());
    }

    #[tokio::test]
    async fn restart_scheduled_task_errors_with_manual_command_when_schtasks_run_fails() {
        let config = test_config("win-restart-task-fail");
        let runner = FakeRunner::default();
        let err = restart_scheduled_task(&config, &runner).await.unwrap_err();
        assert!(err.to_string().contains("schtasks /Run /TN DiraDaemon-v1"));
    }

    // -- windows stop/restart escalation (`graceful_then_force`) ------------

    #[tokio::test]
    async fn graceful_then_force_skips_the_kill_when_the_process_exits() {
        let config = test_config("win-stop-graceful");
        // `tasklist` has no stub, so the probe reports the process gone on the
        // first poll — a dirad that honoured the graceful `Shutdown`.
        let runner = FakeRunner::default();
        let stopped = graceful_then_force(
            &config,
            "4242",
            &runner,
            Os::Windows,
            2,
            std::time::Duration::from_millis(5),
        )
        .await;
        assert!(stopped, "an exited process must be reported as stopped");
        assert!(!runner.called("taskkill", &["/PID", "4242", "/F"]));
    }

    // --- a zombie pid is exited, not alive ---------------------------------

    /// The alpine smoke-leg regression. `kill -0` answers "does this pid exist",
    /// and a pid stays allocated after exit until its parent reaps it — so on a
    /// container whose pid 1 is not a reaper, an exited `dirad` read as alive
    /// forever. `stop` burned its full grace budget, force-killed a corpse, and
    /// then refused to confirm the exit that had already happened.
    #[tokio::test]
    async fn a_zombie_pid_is_not_alive() {
        let runner = FakeRunner::default().zombie_unix();
        assert!(
            !pid_is_alive(4242, &runner, Os::Macos),
            "a reaped-pending process has already released its fds, flock and socket"
        );
    }

    /// …and the whole stop sequence therefore succeeds instead of erroring out
    /// after the full 20s budget.
    #[tokio::test]
    async fn stopping_a_zombie_confirms_the_exit_it_already_made() {
        let config = test_config("unix-stop-zombie");
        let pf = pidfile(&config);
        std::fs::write(&pf, "4242").unwrap();
        let runner = FakeRunner::default().zombie_unix();

        stop_with(&config, &runner, Os::Macos, 2, FAST)
            .await
            .expect("an exited-but-unreaped daemon is stopped");

        assert!(
            !runner.called("kill", &["-9", "4242"]),
            "there is nothing left to force-kill"
        );
        assert!(!pf.exists(), "the pidfile is released");
    }

    /// A live process must still read as live — the fix must not make every
    /// `kill -0` hit answer "gone", which would let a replacement start against
    /// a daemon that is genuinely running (D-0019).
    #[tokio::test]
    async fn a_running_pid_is_still_alive() {
        let runner = FakeRunner::default()
            .returning("kill", &["-0", "4242"], 0, "")
            .returning("ps", &["-o", "state=", "-p", "4242"], 0, "S\n");
        assert!(pid_is_alive(4242, &runner, Os::Macos));
    }

    /// An unreadable probe is not evidence of death. `ps` missing or failing
    /// must leave the verdict at "alive", never flip it.
    #[tokio::test]
    async fn an_unanswerable_zombie_probe_leaves_the_pid_alive() {
        // `kill -0` succeeds, `ps` is not scripted at all -> runner returns None.
        let runner = FakeRunner::default().returning("kill", &["-0", "4242"], 0, "");
        assert!(pid_is_alive(4242, &runner, Os::Macos));
    }

    /// `comm` is the raw executable name: it can contain spaces and parentheses,
    /// so the state field is only findable by anchoring on the LAST `)`.
    #[test]
    fn proc_stat_state_survives_a_hostile_comm() {
        assert_eq!(proc_stat_state("154 (dirad) Z 1 154 154 0 -1"), Some('Z'));
        assert_eq!(proc_stat_state("154 (dirad) S 1 154"), Some('S'));
        assert_eq!(
            proc_stat_state("154 (weird (name) with ) spaces) Z 1 154"),
            Some('Z'),
            "the last ')' ends comm, not the first"
        );
        assert_eq!(proc_stat_state("garbage with no parens"), None);
        assert_eq!(proc_stat_state(""), None);
    }

    // --- unix stop confirms exit, and install stops first (#123 / D-0019) ---

    /// A grace budget short enough that the "will not die" branch costs
    /// milliseconds instead of the real 15s window.
    const FAST: std::time::Duration = std::time::Duration::from_millis(5);

    /// A `kill` is a request, not an outcome. Unix used to signal, unlink the
    /// pidfile and the socket, and print "stopped" without ever asking whether
    /// the process had gone — so every caller that pre-stopped before
    /// `daemon install` was racing D-0009's socket guard, and unlinking the
    /// socket out from under a live daemon made it worse.
    #[tokio::test]
    async fn unix_stop_waits_for_the_process_to_actually_exit() {
        let config = test_config("unix-stop-graceful");
        let pf = pidfile(&config);
        std::fs::write(&pf, "4242").unwrap();
        let runner = FakeRunner::default().dying_when_killed();

        stop_with(&config, &runner, Os::Macos, 2, FAST)
            .await
            .expect("a process that exits on SIGTERM stops cleanly");

        assert!(
            runner.called("kill", &["-0", "4242"]),
            "exit must be confirmed by probing the process, not assumed"
        );
        assert!(
            !runner.called("kill", &["-9", "4242"]),
            "a daemon that honoured SIGTERM must never be force-killed"
        );
        assert!(
            !pf.exists(),
            "the pidfile is released once exit is confirmed"
        );
    }

    /// The unix twin of `escalation_keys_on_the_process_not_the_control_channel`.
    /// A daemon that will not die (another user's, say) must escalate and then
    /// report failure — never claim success, because the caller uses that answer
    /// to decide whether it may install a service over the top.
    #[tokio::test]
    async fn unix_stop_escalates_then_refuses_to_claim_an_unconfirmed_exit() {
        let config = test_config("unix-stop-stubborn");
        let pf = pidfile(&config);
        std::fs::write(&pf, "4242").unwrap();
        let runner = FakeRunner::default().always_alive_unix();

        let err = stop_with(&config, &runner, Os::Macos, 2, FAST)
            .await
            .expect_err("a surviving process must not report as stopped");

        assert!(
            runner.called("kill", &["-9", "4242"]),
            "SIGTERM being ignored must escalate to SIGKILL"
        );
        assert!(
            format!("{err:#}").contains("4242"),
            "the error must name the surviving pid: {err:#}"
        );
        assert!(
            pf.exists(),
            "the pidfile is the only handle left on a process we could not stop"
        );
    }

    /// #123: the pre-stop lived in three callers and not in the fourth. A bare
    /// `dira daemon install` walked into the flap — install now owns it.
    #[tokio::test]
    async fn install_stops_a_bare_daemon_before_registering_the_service() {
        let config = test_config("install-stops-bare");
        std::fs::write(pidfile(&config), "4242").unwrap();
        let runner = FakeRunner::default().dying_when_killed();

        stop_unmanaged_before_install(
            &config,
            Supervision::Pidfile(4242),
            &runner,
            Os::Macos,
            2,
            FAST,
        )
        .await
        .expect("a stoppable daemon is stopped");

        assert!(
            runner.called("kill", &["4242"]),
            "an unmanaged daemon holds the socket the service is about to bind"
        );
    }

    /// D-0019's directive applied to this path: never proceed to start a
    /// replacement — which `launchctl load` / `systemctl --now` / `schtasks
    /// /Run` all are — while the old pid is still alive. Installing anyway is
    /// precisely how the supervisor ends up restarting a loser in a loop.
    #[tokio::test]
    async fn install_refuses_when_the_old_daemon_cannot_be_confirmed_gone() {
        let config = test_config("install-stubborn");
        std::fs::write(pidfile(&config), "4242").unwrap();
        let runner = FakeRunner::default().always_alive_unix();

        stop_unmanaged_before_install(
            &config,
            Supervision::Pidfile(4242),
            &runner,
            Os::Macos,
            2,
            FAST,
        )
        .await
        .expect_err("installing over a live daemon is the flap this prevents");
    }

    /// A daemon a service manager already owns must be left alone: stopping it
    /// only makes its supervisor restart it in the middle of the install.
    #[tokio::test]
    async fn install_leaves_an_already_supervised_daemon_running() {
        let config = test_config("install-supervised");
        std::fs::write(pidfile(&config), "4242").unwrap();

        for supervision in [
            Supervision::Launchd,
            Supervision::SystemdUser,
            Supervision::ScheduledTask,
            Supervision::NotRunning,
        ] {
            let runner = FakeRunner::default().dying_when_killed();
            stop_unmanaged_before_install(
                &config,
                supervision.clone(),
                &runner,
                Os::Macos,
                2,
                FAST,
            )
            .await
            .expect("nothing to do");
            assert!(
                !runner.called("kill", &["4242"]),
                "{supervision:?} must not be stopped by install"
            );
        }
    }

    /// A daemon that stops ANSWERING is not a daemon that has exited.
    ///
    /// `dirad`'s control listener is a detached accept loop nothing cancels, and
    /// the shutdown notify fires only after the response is written, so the pipe
    /// answers `Ping` throughout teardown. The escalation must therefore key on
    /// the process, not the channel — this pins that it does, by leaving nothing
    /// listening (channel says "down") while `tasklist` still lists the process.
    #[tokio::test]
    async fn escalation_keys_on_the_process_not_the_control_channel() {
        let config = test_config("win-stop-escalate");
        let runner = FakeRunner::default().always_alive().returning(
            "taskkill",
            &["/PID", "4242", "/F"],
            0,
            "",
        );
        let stopped = graceful_then_force(
            &config,
            "4242",
            &runner,
            Os::Windows,
            2,
            std::time::Duration::from_millis(5),
        )
        .await;
        assert!(
            runner.called("taskkill", &["/PID", "4242", "/F"]),
            "a still-listed process must be force-killed even though nothing answers"
        );
        assert!(
            !stopped,
            "a process still listed after the kill must NOT report as stopped — \
             the caller uses this to refuse spawning a replacement"
        );
    }

    #[tokio::test]
    async fn a_forced_kill_that_works_reports_stopped() {
        let config = test_config("win-stop-escalate-ok");
        let runner = FakeRunner::default().dying_when_killed().returning(
            "taskkill",
            &["/PID", "4242", "/F"],
            0,
            "",
        );
        let stopped = graceful_then_force(
            &config,
            "4242",
            &runner,
            Os::Windows,
            2,
            std::time::Duration::from_millis(5),
        )
        .await;
        assert!(runner.called("taskkill", &["/PID", "4242", "/F"]));
        assert!(stopped, "exit observed after the kill must report stopped");
    }

    /// The reported bug, pinned without a live daemon: a replacement must never
    /// be spawned while the old process is still listed. `restart_bare` is
    /// otherwise untested on windows because its success path calls `start`,
    /// which spawns a real process — the failure path needs no such thing.
    #[tokio::test]
    async fn restart_refuses_to_spawn_a_replacement_while_the_old_pid_lives() {
        let config = test_config("win-restart-no-double");
        let runner = FakeRunner::default().always_alive().returning(
            "taskkill",
            &["/PID", "4242", "/F"],
            0,
            "",
        );
        let err = restart_bare_with(
            &config,
            4242,
            &runner,
            Os::Windows,
            2,
            std::time::Duration::from_millis(5),
        )
        .await
        .expect_err("a surviving daemon must fail the restart, not gain a sibling");
        let msg = err.to_string();
        assert!(
            msg.contains("did not exit") && msg.contains("4242"),
            "the error must name the surviving pid: {msg}"
        );
        assert!(
            msg.contains("taskkill /PID 4242 /F"),
            "and give the manual command: {msg}"
        );
    }

    /// The scheduled-task path used to discard its liveness result and run
    /// `schtasks /Run` unconditionally, with no force-kill at all — a guaranteed
    /// second daemon rather than a race, on the branch every user who ran
    /// `dira daemon install` takes.
    #[tokio::test]
    async fn scheduled_task_restart_never_launches_beside_a_live_daemon() {
        let config = test_config("win-task-no-double");
        write_pidfile(&config, "4242");
        let runner = FakeRunner::default()
            .always_alive()
            .returning("taskkill", &["/PID", "4242", "/F"], 0, "")
            .returning("schtasks", &["/Run", "/TN", "DiraDaemon-v1"], 0, "");
        let err =
            restart_scheduled_task_with(&config, &runner, 2, std::time::Duration::from_millis(5))
                .await
                .expect_err("must refuse while the old daemon is alive");
        assert!(err.to_string().contains("did not exit"));
        assert!(
            !runner.called("schtasks", &["/Run", "/TN", "DiraDaemon-v1"]),
            "schtasks /Run must not fire while the old process is still listed"
        );
    }

    #[tokio::test]
    async fn stop_with_windows_removes_pidfile_without_taskkill_when_shutdown_succeeds() {
        let config = test_config("win-stop-with");
        write_pidfile(&config, "4242");
        // Nothing listening → graceful attempt "succeeds" (there's nothing to
        // force-kill), so `taskkill` must not be invoked.
        let runner = FakeRunner::default();
        assert!(stop_with(&config, &runner, Os::Windows, 2, FAST)
            .await
            .is_ok());
        assert!(!pidfile(&config).exists());
        assert!(!runner.called("taskkill", &["/PID", "4242", "/F"]));
    }
}

#[cfg(test)]
mod windows_task_tests {
    use super::*;

    fn args() -> Vec<String> {
        Instance::parse("").unwrap().daemon_args()
    }

    #[test]
    fn logon_task_names_the_user_so_a_standard_account_can_register_it() {
        let xml = logon_task_xml(
            r"C:\Users\a b\.local\bin\dirad.exe",
            &args(),
            Some(r"PC\ana"),
        );
        // Trigger AND principal carry the user; without it the trigger means
        // "any user", which needs admin.
        assert_eq!(xml.matches(r"<UserId>PC\ana</UserId>").count(), 2);
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(xml.contains(r"<Command>C:\Users\a b\.local\bin\dirad.exe</Command>"));
    }

    #[test]
    fn logon_task_survives_battery_runs_forever_and_restarts_on_failure() {
        let xml = logon_task_xml("dirad.exe", &args(), Some("u"));
        for needle in [
            "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
            "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
            "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>",
            "<RestartOnFailure>",
            "<Interval>PT1M</Interval>",
            "<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>",
            "<Hidden>true</Hidden>",
        ] {
            assert!(xml.contains(needle), "missing {needle}");
        }
    }

    #[test]
    fn logon_task_escapes_xml_in_paths_and_omits_an_unknown_user() {
        let xml = logon_task_xml(r"C:\R&D\<x>\dirad.exe", &args(), None);
        assert!(xml.contains(r"<Command>C:\R&amp;D\&lt;x&gt;\dirad.exe</Command>"));
        assert!(!xml.contains("<UserId>"));
    }

    #[test]
    fn task_file_is_utf16le_with_a_bom() {
        let bytes = utf16le_with_bom("<a>é</a>");
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
        assert_eq!(&bytes[2..4], &[b'<', 0]);
        assert_eq!(bytes.len(), 2 + 2 * "<a>é</a>".encode_utf16().count());
    }
}

#[cfg(test)]
mod instance_tests {
    use super::*;

    #[test]
    fn only_the_default_endpoint_is_the_services_instance() {
        let default = Config::default().socket_path;
        assert!(is_default_endpoint(&default, &default));
        assert!(!is_default_endpoint(
            Path::new(r"\\.\pipe\dira-vmtest-iso"),
            &default
        ));
    }
}

#[cfg(test)]
mod registration_tests {
    use super::tests::FakeRunner;
    use super::*;

    #[test]
    fn a_registered_task_wins_over_the_run_key_and_starts_through_schtasks() {
        let runner = FakeRunner::default()
            .returning("schtasks", &["/Query", "/TN", "DiraDaemon-v1"], 0, "")
            .returning("schtasks", &["/Run", "/TN", "DiraDaemon-v1"], 0, "");
        let reg = registration_with(&runner, Os::Windows);
        assert_eq!(reg, Registration::ScheduledTask);
        assert!(start_registered_with(reg, &runner));
    }

    #[test]
    fn a_run_key_alone_cannot_start_it_now() {
        let runner = FakeRunner::default()
            .returning("schtasks", &["/Query", "/TN", "DiraDaemon-v1"], 1, "")
            .returning("reg", &["query", RUN_KEY, "/v", "DiraDaemon-v1"], 0, "");
        let reg = registration_with(&runner, Os::Windows);
        assert_eq!(reg, Registration::RunKey);
        assert!(
            !start_registered_with(reg, &runner),
            "the caller spawns it bare"
        );
    }

    #[test]
    fn launchd_is_kickstarted_by_label() {
        let runner = FakeRunner::default()
            .returning("id", &["-u"], 0, "501\n")
            .returning(
                "launchctl",
                &["kickstart", "gui/501/sh.dirahq.dirad-v1"],
                0,
                "",
            );
        assert!(start_registered_with(Registration::Launchd, &runner));
    }
}
