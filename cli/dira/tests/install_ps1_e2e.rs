//! Whose service and daemon `install.ps1` may touch, under the Windows PowerShell 5.1
//! it is written for. The rules are the real script's. Everything that would reach the
//! developer's own service is a stand-in.

#![cfg(windows)]

mod common;
use common::{isolate_user_dirs, lock_staging, output_staged};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// Defined after the script's own functions, so these win. What the machine has comes
/// from `T_*` variables: the program of the logon task, the Run key, the daemon's pid.
/// `T_STATE` is what dira says about a daemon that gives no pid. `T_OLD` makes it a dira
/// before 0.12, whose `daemon status` exits with that code. `T_HIDDEN` makes processes
/// unreadable, as an elevated one is.
const STAND_INS: &str = r#"
function Get-ScheduledTask {
    param($TaskName)
    if ($env:T_TASK -eq 'unreadable') { throw 'Get-ScheduledTask is not available' }
    if ($env:T_TASK -and $TaskName -eq 'DiraDaemon-v1') {
        [pscustomobject]@{ Actions = @([pscustomobject]@{ Execute = $env:T_TASK }) }
    }
}
function Get-ItemProperty {
    param($Path, $Name)
    if ($env:T_RUN_KEY -and $Name -eq 'DiraDaemon-v1') { [pscustomobject]@{ $Name = $env:T_RUN_KEY } }
}
function Unregister-ScheduledTask { [Console]::Out.WriteLine('unregister the task') }
function Remove-ItemProperty { [Console]::Out.WriteLine('remove the Run key') }
function Get-ExeOutput {
    param($Exe, $Arguments)
    switch ("$Arguments") {
        'config path' {
            if ($env:DIRA_CONFIG_DIR) { "$env:DIRA_CONFIG_DIR\config.toml" }
            else { 'C:\Users\me\AppData\Roaming\dirahq\dira-v1\config\config.toml' }
        }
        'daemon status --json' {
            if ($env:T_OLD) { '' }
            elseif ($env:T_DAEMON) { "{`n  `"state`": `"up`",`n  `"pid`": $env:T_DAEMON`n}" }
            else {
                $state = if ($env:T_STATE) { $env:T_STATE } else { 'down' }
                "{`n  `"state`": `"$state`",`n  `"daemon`": null`n}"
            }
        }
    }
}
function Invoke-BestEffort {
    param($Exe, $Arguments)
    if ("$Arguments" -in 'daemon stop', 'daemon uninstall') {
        [Console]::Out.WriteLine("dira $Arguments")
        $env:T_DAEMON = $env:T_NEXT
        $env:T_NEXT = ''
        $env:T_STATE = ''
    }
    if ("$Arguments" -eq 'daemon status') { [int]$env:T_OLD } else { 0 }
}
if ($env:T_HIDDEN) {
    function Get-Process { }
    function Get-CimInstance { }
}
Set-Location $env:T_LOCATION
"#;

const UNINSTALL: &str = "Invoke-Main -Channel stable -Uninstall -Force -BinDir $env:T_BIN_DIR";
/// What replacing another major version does first. Its answer decides whether a daemon
/// of the new version is started.
const TEAR_DOWN: &str = r#"
[Console]::Out.WriteLine("a daemon was stopped: $(Invoke-TearDown -Exe 'dira.exe' -BinDir $env:T_BIN_DIR)")
"#;

struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    /// A machine with an install in each of `bins`.
    fn new(bins: &[&str]) -> Self {
        let machine = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        for bin in bins {
            std::fs::create_dir_all(machine.path(bin)).unwrap();
            for name in ["dira.exe", "dirad.exe"] {
                std::fs::write(machine.path(bin).join(name), "").unwrap();
            }
        }
        machine
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn dirad(&self, bin: &str) -> String {
        self.path(bin).join("dirad.exe").display().to_string()
    }

    /// Uninstall `bin_dir` as typed in the folder `location`. Returns what was stopped
    /// and unregistered, in order.
    fn uninstall(&self, location: &str, bin_dir: &str, vars: &[(&str, &str)]) -> Vec<String> {
        self.run(UNINSTALL, location, bin_dir, vars)
    }

    fn run(
        &self,
        command: &str,
        location: &str,
        bin_dir: &str,
        vars: &[(&str, &str)],
    ) -> Vec<String> {
        let installer = include_str!("../../../install.ps1");
        let (functions, _) = installer
            .split_once("\nInvoke-Main -Version")
            .expect("install.ps1 ends by calling Invoke-Main");
        let script = self.path("uninstall.ps1");
        std::fs::write(&script, format!("{functions}\n{STAND_INS}\n{command}\n")).unwrap();

        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-NonInteractive"])
            .args(["-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script);
        for (key, _) in std::env::vars().filter(|(key, _)| key.starts_with("DIRA_")) {
            cmd.env_remove(key);
        }
        isolate_user_dirs(&mut cmd, &self.path("home"));
        // Set by a PowerShell 7 that runs the tests, it hides 5.1's own modules.
        cmd.env_remove("PSModulePath")
            .env("T_LOCATION", self.path(location))
            .env("T_BIN_DIR", bin_dir)
            .envs(vars.iter().copied());
        let out = output_staged(&mut cmd).unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let calls = String::from_utf8_lossy(&out.stdout);
        calls.lines().map(str::to_string).collect()
    }
}

/// A running `dirad.exe` in `bin`. Any program of that name will do, so it is a dira
/// that waits for its input.
struct Daemon(Child);

impl Daemon {
    fn start(bin: &Path, home: &Path) -> Self {
        let _staging = lock_staging();
        let dirad = bin.join("dirad.exe");
        std::fs::copy(env!("CARGO_BIN_EXE_dira"), &dirad).unwrap();
        let mut cmd = Command::new(dirad);
        isolate_user_dirs(&mut cmd, home);
        cmd.args(["hook", "claude"]).stdin(Stdio::piped());
        Self(cmd.spawn().unwrap())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const STOP: &str = "dira daemon stop";
const UNREGISTER: &str = "dira daemon uninstall";
const SWEEP: [&str; 2] = ["unregister the task", "remove the Run key"];
/// What removes the service of the install that owns it. The stand-ins still have it
/// after `dira daemon uninstall`, so the script's own sweep finds it too.
const SERVICE: [&str; 3] = [UNREGISTER, SWEEP[0], SWEEP[1]];

#[test]
fn the_install_that_owns_the_service_takes_it_along() {
    let machine = Machine::new(&["main"]);
    let bin_dir = machine.path("main").display().to_string();
    let calls = machine.uninstall(".", &bin_dir, &[("T_TASK", &machine.dirad("main"))]);
    assert_eq!(calls, SERVICE);
    assert!(!machine.path("main/dira.exe").exists());
}

/// `cd` moves PowerShell and not the process, which is what .NET goes by.
#[test]
fn a_relative_folder_is_relative_to_where_powershell_is() {
    let machine = Machine::new(&["tools/bin"]);
    let task = machine.dirad("tools/bin").replace('/', "\\");
    let calls = machine.uninstall("tools", "bin", &[("T_TASK", &task)]);
    assert_eq!(calls, SERVICE);
    assert!(!machine.path("tools/bin/dira.exe").exists());
}

/// dira registers the real path, whatever leads there.
#[test]
fn a_folder_reached_through_a_junction_is_the_same_install() {
    let machine = Machine::new(&["main"]);
    let link = machine.path("link").display().to_string();
    let mut mklink = Command::new("cmd");
    mklink
        .args(["/c", "mklink", "/J", &link])
        .arg(machine.path("main"));
    let made = output_staged(&mut mklink).unwrap();
    assert!(made.status.success());
    let calls = machine.uninstall(".", &link, &[("T_TASK", &machine.dirad("main"))]);
    assert_eq!(calls, SERVICE);
}

/// `DIRA_CONFIG_DIR` moves the settings, not the service.
#[test]
fn a_moved_config_does_not_hide_the_main_service() {
    let machine = Machine::new(&["main", "second"]);
    let second = machine.path("second").display().to_string();
    let config = machine.path("dotfiles").display().to_string();
    let calls = machine.uninstall(
        ".",
        &second,
        &[
            ("T_TASK", &machine.dirad("main")),
            ("DIRA_CONFIG_DIR", &config),
        ],
    );
    assert!(calls.is_empty(), "{calls:?}");
    assert!(!machine.path("second/dira.exe").exists());

    let main = machine.path("main").display().to_string();
    let vars = [
        ("T_TASK", machine.dirad("main")),
        ("DIRA_CONFIG_DIR", config),
    ];
    let vars = vars.each_ref().map(|(key, value)| (*key, value.as_str()));
    assert_eq!(machine.uninstall(".", &main, &vars), SERVICE);
}

/// Where tasks cannot be read, dira has registered the Run key.
#[test]
fn an_unreadable_task_does_not_hide_the_run_key() {
    let machine = Machine::new(&["main", "second"]);
    let second = machine.path("second").display().to_string();
    let run_key = format!("\"{}\" --instance default", machine.dirad("main"));
    let calls = machine.uninstall(
        ".",
        &second,
        &[("T_TASK", "unreadable"), ("T_RUN_KEY", &run_key)],
    );
    assert!(calls.is_empty(), "{calls:?}");
}

/// `dira daemon stop` and `dira daemon uninstall` stop whichever daemon runs, so neither
/// may be called while it is another copy's, whoever has the service.
#[test]
fn a_copy_stops_its_own_daemon_and_no_other() {
    let unregistered = [SWEEP[0], SWEEP[1], SWEEP[0], SWEEP[1]];
    let cases: [(Option<&str>, &str, &[&str]); 6] = [
        (
            Some("second"),
            "second",
            &[STOP, UNREGISTER, SWEEP[0], SWEEP[1]],
        ),
        (Some("second"), "main", &unregistered),
        (Some("main"), "second", &[STOP]),
        (Some("main"), "main", &[]),
        (None, "second", &[STOP, SWEEP[0], SWEEP[1]]),
        (None, "main", &SWEEP),
    ];
    for (service_of, daemon_of, expected) in cases {
        let machine = Machine::new(&["main", "second"]);
        let second = machine.path("second").display().to_string();
        let daemon = Daemon::start(&machine.path(daemon_of), &machine.path("home"));
        let pid = daemon.0.id().to_string();
        let task = service_of.map(|bin| machine.dirad(bin)).unwrap_or_default();
        let vars = [("T_TASK", task.as_str()), ("T_DAEMON", &pid)];

        let state = format!("service of {service_of:?}, daemon of {daemon_of}");
        let calls = machine.run(TEAR_DOWN, ".", &second, &vars);
        let stopped = if daemon_of == "second" {
            "True"
        } else {
            "False"
        };
        let answer = format!("a daemon was stopped: {stopped}");
        assert_eq!(calls.last(), Some(&answer), "{state}");
        assert_eq!(machine.uninstall(".", &second, &vars), expected, "{state}");
    }
}

/// dira can be unable to say whose daemon runs: it is busy, or was started as
/// administrator. Windows keeps the file of a running program from being written to.
#[test]
fn a_daemon_that_cannot_be_looked_up_is_known_by_its_locked_file() {
    let unregistered = [SWEEP[0], SWEEP[1], SWEEP[0], SWEEP[1]];
    for (daemon_of, expected) in [
        ("second", &[STOP, UNREGISTER, SWEEP[0], SWEEP[1]][..]),
        ("main", &unregistered),
    ] {
        let machine = Machine::new(&["main", "second"]);
        let daemon = Daemon::start(&machine.path(daemon_of), &machine.path("home"));
        let pid = daemon.0.id().to_string();
        let task = machine.dirad("second");
        for why in [
            &[("T_DAEMON", pid.as_str()), ("T_HIDDEN", "1")][..],
            &[("T_STATE", "busy")],
        ] {
            let vars = [&[("T_TASK", task.as_str())][..], why].concat();
            let calls = machine.uninstall(".", "second", &vars);
            assert_eq!(calls, expected, "daemon of {daemon_of}, {why:?}");
            // The uninstall could not delete the running file, but dira.exe is gone.
            std::fs::write(machine.path("second/dira.exe"), "").unwrap();
        }
    }
}

/// A hook of a running agent starts a daemon that is down.
#[test]
fn a_daemon_started_again_meanwhile_is_stopped_too() {
    let machine = Machine::new(&["main"]);
    let main = machine.path("main").display().to_string();
    let daemon = Daemon::start(&machine.path("main"), &machine.path("home"));
    let pid = daemon.0.id().to_string();
    let calls = machine.uninstall(".", &main, &[("T_DAEMON", &pid), ("T_NEXT", &pid)]);
    assert_eq!(calls, [STOP, STOP, SWEEP[0], SWEEP[1]]);
}

/// Before 0.12 a dira cannot say which daemon runs, and one that is still starting looks
/// like none. It is stopped anyway, except beside another copy's service.
#[test]
fn an_old_dira_stops_its_daemon_unless_another_copy_has_the_service() {
    for (service_of, exit_code, expected) in [
        (None, "0", &[STOP, UNREGISTER][..]),
        (None, "1", &[STOP, UNREGISTER]),
        (Some("second"), "0", &[STOP, UNREGISTER]),
        (Some("main"), "0", &[]),
    ] {
        let machine = Machine::new(&["main", "second"]);
        let second = machine.path("second").display().to_string();
        let task = service_of.map(|bin| machine.dirad(bin)).unwrap_or_default();
        let vars = [("T_TASK", task.as_str()), ("T_OLD", exit_code)];
        let mut calls = machine.run(TEAR_DOWN, ".", &second, &vars);
        let ran = exit_code == "0" && service_of != Some("main");
        let answer = format!(
            "a daemon was stopped: {}",
            if ran { "True" } else { "False" }
        );
        assert_eq!(calls.pop(), Some(answer), "{service_of:?} {exit_code}");
        assert_eq!(calls, expected, "{service_of:?} {exit_code}");
    }
}
