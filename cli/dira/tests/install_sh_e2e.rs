//! End-to-end `install.sh`: the real script, against copies of dira in a temporary
//! home. Only the service manager is a stand-in, so nothing here can reach the
//! developer's own service.

#![cfg(unix)]

mod common;
use common::{
    build_fixture_archive, isolate_user_dirs, lock_staging, output_staged, signed_manifest, TARGET,
};
use dira_core::instance::Instance;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        let machine = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        for tool in ["launchctl", "systemctl"] {
            machine.script(&machine.path("tools").join(tool), &machine.logs(tool));
        }
        machine
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Shell that records a call as `<who> <arguments>`.
    fn logs(&self, who: &str) -> String {
        format!("echo \"{who} $*\" >> '{}'", self.path("calls").display())
    }

    fn script(&self, path: &Path, body: &str) {
        let _staging = lock_staging();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // A daemon of the last round may still be exiting, and Linux lets nobody write
        // to the file of a running program.
        let _ = std::fs::remove_file(path);
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The service file `name` has on this platform, starting the dirad in `bin`.
    /// dira registers the real path, however the folder was spelled.
    fn service(&self, name: &str, bin: &str) -> PathBuf {
        let file = if cfg!(target_os = "macos") {
            format!("home/Library/LaunchAgents/sh.dirahq.{name}.plist")
        } else {
            format!("home/.config/systemd/user/{name}.service")
        };
        let (file, bin) = (self.path(&file), self.path(bin));
        std::fs::create_dir_all(&bin).unwrap();
        let dirad = bin.canonicalize().unwrap().join("dirad");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let text = if cfg!(target_os = "macos") {
            format!("<array><string>{}</string></array>\n", dirad.display())
        } else {
            format!("[Service]\nExecStart={}\n", dirad.display())
        };
        std::fs::write(&file, text).unwrap();
        file
    }

    /// A copy of the dira under test in `bin`.
    fn install_this_build(&self, bin: &str) {
        let bin = self.path(bin);
        self.script(&bin.join("dirad"), "exit 0");
        let _staging = lock_staging();
        std::fs::copy(env!("CARGO_BIN_EXE_dira"), bin.join("dira")).unwrap();
    }

    /// A 0.x dira in `bin`: it can stop its daemon and remove its own service.
    fn install_0_x(&self, bin: &str, service: &Path) {
        let bin = self.path(bin);
        let config = if cfg!(target_os = "macos") {
            "home/Library/Application Support/sh.dirahq.dira/config.toml"
        } else {
            "home/.config/dira/config.toml"
        };
        self.script(&bin.join("dirad"), "exit 0");
        self.script(
            &bin.join("dira"),
            &format!(
                "{log}\ncase \"$*\" in\n--version) echo 'dira 0.15.0' ;;\n\
                 'daemon status --json') cat '{status}'; [ ! -e '{status}.next' ] || mv '{status}.next' '{status}' ;;\n\
                 'daemon status') [ -e '{running}' ] ;;\n'daemon stop') rm -f '{running}' ;;\n\
                 'daemon uninstall') rm -f '{service}'\n\
                 kill -0 \"$(sed -n 's/.*\"pid\": //p' '{status}' | tr -d ,)\" 2>/dev/null || : > '{late}' ;;\n\
                 'config path') echo '{config}' ;;\nesac",
                log = self.logs("old"),
                status = self.path("status").display(),
                running = self.path("running").display(),
                late = self.path("daemon-stopped-first").display(),
                service = service.display(),
                config = self.path(config).display(),
            ),
        );
    }

    /// Start `bin/dirad` without a service, as `dira daemon start` does. Any
    /// program of that name will do, so it is a dira that waits for its input.
    fn start_daemon(&self, bin: &str) -> Daemon {
        let dirad = self.path(bin).join("dirad");
        self.start_daemon_as(bin, dirad.to_str().unwrap())
    }

    /// The same, typed as `command`, which is the name `ps` shows on macOS.
    fn start_daemon_as(&self, bin: &str, command: &str) -> Daemon {
        let dirad = self.path(bin).join("dirad");
        let mut child = {
            let _staging = lock_staging();
            let _ = std::fs::remove_file(&dirad);
            std::fs::copy(env!("CARGO_BIN_EXE_dira"), &dirad).unwrap();
            let mut cmd = Command::new(&dirad);
            isolate_user_dirs(&mut cmd, &self.path("home"));
            cmd.arg0(command).args(["hook", "claude"]);
            cmd.stdin(Stdio::piped()).spawn().unwrap()
        };
        std::fs::write(self.path("running"), "").unwrap();
        let status = format!("{{\n  \"daemon\": {{\n    \"pid\": {},\n", child.id());
        std::fs::write(self.path("status"), status).unwrap();
        let input = child.stdin.take().unwrap();
        let (exited, exit) = mpsc::channel();
        std::thread::spawn(move || exited.send(child.wait()));
        Daemon {
            _input: input,
            exit,
        }
    }

    /// Run install.sh and return what it called, in order.
    fn install_sh(&self, args: &[&str]) -> Vec<String> {
        self.install_sh_in(".", &[], args)
    }

    /// The same from the directory `cwd`, with `env` set.
    fn install_sh_in(&self, cwd: &str, env: &[(&str, &Path)], args: &[&str]) -> Vec<String> {
        let _ = std::fs::remove_file(self.path("calls"));
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../install.sh");
        let mut cmd = Command::new("sh");
        cmd.arg(script).args(args).current_dir(self.path(cwd));
        for (key, _) in std::env::vars().filter(|(key, _)| key.starts_with("DIRA_")) {
            cmd.env_remove(key);
        }
        isolate_user_dirs(&mut cmd, &self.path("home"));
        let tools = self.path("tools");
        cmd.env("PATH", format!("{}:/usr/bin:/bin", tools.display()))
            .env("DIRA_ALLOW_ROOT", "1")
            .env(
                "DIRA_DOWNLOAD_URL",
                format!("file://{}", self.path("release").display()),
            )
            .env_remove("CI")
            .env_remove("XDG_BIN_HOME")
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .envs(env.iter().copied());
        let out = output_staged(&mut cmd).unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let calls = std::fs::read_to_string(self.path("calls")).unwrap_or_default();
        calls.lines().map(str::to_string).collect()
    }

    fn uninstall(&self, bin: &str) -> Vec<String> {
        let bin = self.path(bin);
        self.install_sh(&["--uninstall", "--force", "--bin-dir", bin.to_str().unwrap()])
    }

    /// Replace the 0.x in `bin` with a 1.0.0, without a service.
    fn replace_with_1_0(&self, bin: &str) -> Vec<String> {
        let release = self.path("release");
        std::fs::create_dir_all(&release).unwrap();
        build_fixture_archive(&release, "1.0.0", &self.logs("new"));
        let (manifest, _) = signed_manifest(&release, "1.0.0", &[TARGET]);
        std::fs::write(release.join(dira_release::MANIFEST_NAME), manifest).unwrap();
        self.install_sh(&[
            "--allow-major",
            "--no-interactive",
            "--version=1.0.0",
            &format!("--target={TARGET}"),
            &format!("--bin-dir={}", self.path(bin).display()),
        ])
    }
}

/// A running dirad. It ends when it is stopped, or when this is dropped.
struct Daemon {
    _input: ChildStdin,
    exit: mpsc::Receiver<std::io::Result<std::process::ExitStatus>>,
}

impl Daemon {
    fn was_stopped(&self) -> bool {
        self.exit.recv_timeout(Duration::from_secs(1)).is_ok()
    }
}

/// The login service of the default instance, without its file extension.
fn default_service() -> String {
    let unit = Instance::parse("default").unwrap().systemd_unit();
    unit.trim_end_matches(".service").to_string()
}

/// Calls that stop or unregister a service, on either platform.
fn teardowns(calls: &[String]) -> Vec<&String> {
    let words = [" unload", " bootout", " disable", " stop"];
    calls
        .iter()
        .filter(|c| words.iter().any(|w| c.contains(w)))
        .collect()
}

fn position(calls: &[String], call: &str) -> Option<usize> {
    calls.iter().position(|c| c == call)
}

/// The service belongs to the install it starts. Removing another copy used to
/// stop and unregister it, which ended time tracking.
#[test]
fn uninstalling_a_second_copy_leaves_the_main_service_alone() {
    let machine = Machine::new();
    machine.install_this_build("main");
    machine.install_this_build("second");
    let service = machine.service(&default_service(), "main");
    let before = std::fs::read(&service).unwrap();

    let calls = machine.uninstall("second");
    assert!(!machine.path("second/dira").exists());
    assert!(teardowns(&calls).is_empty(), "{calls:?}");
    assert_eq!(std::fs::read(&service).unwrap(), before);

    // The install that owns the service takes it along.
    machine.uninstall("main");
    assert!(!machine.path("main/dira").exists());
    assert!(!service.exists());
}

/// `bin/dirad` is also the end of `~/.local/bin/dirad`.
#[test]
fn a_relative_bin_dir_is_not_mistaken_for_the_main_install() {
    let machine = Machine::new();
    machine.install_this_build("home/.local/bin");
    machine.install_this_build("try/bin");
    let service = machine.service(&default_service(), "home/.local/bin");
    let uninstall = ["--uninstall", "--force", "--bin-dir", "bin"];

    let calls = machine.install_sh_in("try", &[], &uninstall);
    assert!(!machine.path("try/bin/dira").exists());
    assert!(teardowns(&calls).is_empty(), "{calls:?}");
    assert!(service.exists());

    // Named the same way, the install that owns the service still takes it along.
    machine.install_sh_in("home/.local", &[], &uninstall);
    assert!(!machine.path("home/.local/bin/dira").exists());
    assert!(!service.exists());
}

/// `DIRA_CONFIG_DIR` moves the settings, not the service.
#[test]
fn a_moved_config_does_not_hide_the_main_service() {
    let machine = Machine::new();
    machine.install_this_build("main");
    machine.install_this_build("second");
    let service = machine.service(&default_service(), "main");
    // Left from a 0.x that was in this folder. A settings folder called `dira` makes this
    // dira look like that one.
    machine.service("dirad", "second");
    let (config, second) = (machine.path("dotfiles/dira"), machine.path("second"));

    let calls = machine.install_sh_in(
        ".",
        &[("DIRA_CONFIG_DIR", &config)],
        &[
            "--uninstall",
            "--force",
            "--bin-dir",
            second.to_str().unwrap(),
        ],
    );
    assert!(!machine.path("second/dira").exists());
    assert!(teardowns(&calls).is_empty(), "{calls:?}");
    assert!(service.exists());
}

/// `..` leads out of the folder a symlink points to, not out of the one it is in.
#[test]
fn a_folder_reached_through_a_symlink_is_the_one_on_disk() {
    let machine = Machine::new();
    machine.install_this_build("home/bin");
    machine.install_this_build("other/bin");
    let service = machine.service(&default_service(), "home/bin");
    std::fs::create_dir(machine.path("other/tools")).unwrap();
    let link = machine.path("home/tools");
    std::os::unix::fs::symlink(machine.path("other/tools"), &link).unwrap();

    let calls = machine.install_sh_in(
        "home/tools",
        &[("PWD", &link)],
        &["--uninstall", "--force", "--bin-dir", "../bin"],
    );
    assert!(!machine.path("other/bin/dira").exists());
    assert!(machine.path("home/bin/dira").exists());
    assert!(teardowns(&calls).is_empty(), "{calls:?}");
    assert!(service.exists());
}

/// With both folders gone there is nothing left to compare but their names.
#[test]
fn a_service_of_another_deleted_install_is_left_alone() {
    let machine = Machine::new();
    let service = machine.service(&default_service(), "main");
    std::fs::remove_dir(machine.path("main")).unwrap();

    let calls = machine.uninstall("second");
    assert!(teardowns(&calls).is_empty(), "{calls:?}");
    assert!(service.exists());
}

/// macOS opens a folder whatever case its name is typed in.
#[test]
#[cfg(target_os = "macos")]
fn a_folder_typed_in_another_case_is_the_same_install() {
    let machine = Machine::new();
    machine.install_this_build("main");
    let service = machine.service(&default_service(), "main");
    if !machine.path("MAIN").exists() {
        return; // a case-sensitive volume
    }
    machine.uninstall("MAIN");
    assert!(!machine.path("main/dira").exists());
    assert!(!service.exists());
}

/// A copy can run its own dirad while the service belongs to another one. Left
/// running, it would keep that service from starting.
#[test]
fn a_second_copy_takes_its_own_daemon_along() {
    let machine = Machine::new();
    let service = machine.service("dirad", "main");
    machine.install_0_x("second", &service);
    let daemon = machine.start_daemon("second");

    let calls = machine.uninstall("second");
    assert!(daemon.was_stopped(), "{calls:?}");
    assert!(teardowns(&calls).is_empty(), "{calls:?}");
    assert!(service.exists());

    machine.install_0_x("second", &service);
    let daemon = machine.start_daemon("second");
    let calls = machine.replace_with_1_0("second");
    assert!(daemon.was_stopped(), "{calls:?}");
    assert!(teardowns(&calls).is_empty(), "{calls:?}");
    assert!(service.exists());
    assert!(
        position(&calls, "new daemon start").is_some(),
        "a daemon of the new version takes over: {calls:?}"
    );
}

/// The daemon that runs may be the main install's.
#[test]
fn a_second_copy_leaves_the_main_daemon_running() {
    let machine = Machine::new();
    let service = machine.service("dirad", "main");
    machine.install_0_x("main", &service);
    machine.install_0_x("second", &service);
    let daemon = machine.start_daemon("main");

    machine.uninstall("second");
    assert!(!daemon.was_stopped());
}

/// Someone may have stopped the service's daemon and started another copy's.
#[test]
fn owning_the_service_is_not_owning_the_daemon() {
    let machine = Machine::new();
    let service = machine.service("dirad", "second");
    machine.install_0_x("main", &service);
    let daemon = machine.start_daemon("main");

    machine.install_0_x("second", &service);
    let calls = machine.uninstall("second");
    assert!(!service.exists());
    assert_eq!(position(&calls, "old daemon stop"), None, "{calls:?}");

    let service = machine.service("dirad", "second");
    machine.install_0_x("second", &service);
    let calls = machine.replace_with_1_0("second");
    assert!(!service.exists());
    assert_eq!(position(&calls, "old daemon stop"), None, "{calls:?}");
    assert_eq!(position(&calls, "new daemon start"), None, "{calls:?}");
    assert!(!daemon.was_stopped());
}

/// The usual case: the service and the daemon that runs are both this install's.
#[test]
fn an_install_takes_its_service_and_its_daemon_along() {
    let machine = Machine::new();
    let service = machine.service("dirad", "bin");
    machine.install_0_x("bin", &service);
    let daemon = machine.start_daemon("bin");
    machine.uninstall("bin");
    assert!(!service.exists());
    assert!(daemon.was_stopped());
    // The service would start it again.
    assert!(!machine.path("daemon-stopped-first").exists());

    let service = machine.service("dirad", "bin");
    machine.install_0_x("bin", &service);
    let daemon = machine.start_daemon("bin");
    let calls = machine.replace_with_1_0("bin");
    assert!(!service.exists());
    assert!(daemon.was_stopped());
    assert!(position(&calls, "new daemon start").is_some(), "{calls:?}");
}

/// A hook of a running agent starts a daemon that is down.
#[test]
fn a_daemon_started_again_meanwhile_is_stopped_too() {
    let machine = Machine::new();
    let service = machine.service("dirad", "bin");
    machine.install_0_x("bin", &service);
    let (status, next) = (machine.path("status"), machine.path("status.next"));
    let first = machine.start_daemon("bin");
    let first_status = std::fs::read(&status).unwrap();
    let second = machine.start_daemon("bin");
    std::fs::rename(&status, &next).unwrap();
    std::fs::write(&status, first_status).unwrap();

    machine.uninstall("bin");
    assert!(first.was_stopped());
    assert!(second.was_stopped());
}

/// Without a service, `dira daemon stop` stops whichever daemon runs.
#[test]
fn without_a_service_only_its_own_daemon_is_stopped() {
    let machine = Machine::new();
    let none = machine.path("no-service");
    machine.install_0_x("main", &none);

    let daemon = machine.start_daemon("main");
    machine.install_0_x("second", &none);
    let calls = machine.uninstall("second");
    assert!(teardowns(&calls).is_empty(), "{calls:?}");
    machine.install_0_x("second", &none);
    let calls = machine.replace_with_1_0("second");
    assert!(teardowns(&calls).is_empty(), "{calls:?}");
    assert_eq!(position(&calls, "new daemon start"), None, "{calls:?}");
    assert!(!daemon.was_stopped());

    let daemon = machine.start_daemon("main");
    machine.uninstall("main");
    assert!(daemon.was_stopped());
}

/// Before 0.12 a dira cannot say which daemon runs. The only copy still stops it.
#[test]
fn an_old_dira_without_a_service_still_stops_its_daemon() {
    let machine = Machine::new();
    machine.install_0_x("bin", &machine.path("no-service"));
    std::fs::write(machine.path("running"), "").unwrap();

    let calls = machine.replace_with_1_0("bin");
    let stopped = position(&calls, "old daemon stop").expect("the old daemon is stopped");
    let started = position(&calls, "new daemon start").unwrap_or_else(|| panic!("{calls:?}"));
    assert!(stopped < started, "{calls:?}");
}

/// Someone may have started dirad by hand, from its folder or from PATH.
#[test]
fn a_daemon_started_by_hand_is_known_by_its_file() {
    let machine = Machine::new();
    let service = machine.service("dirad", "main");
    let uninstall = ["--uninstall", "--force", "--bin-dir", "."];
    for command in ["./dirad", "dirad"] {
        machine.install_0_x("main", &service);
        machine.install_0_x("second", &service);
        let daemon = machine.start_daemon_as("main", command);
        machine.install_sh_in("second", &[], &uninstall);
        assert!(!daemon.was_stopped(), "main's own {command}");

        machine.install_0_x("second", &service);
        let daemon = machine.start_daemon_as("second", command);
        machine.uninstall("second");
        assert!(daemon.was_stopped(), "second's own {command}");
    }
}

/// The same for a 0.x copy, whose service has another name.
#[test]
fn uninstalling_a_second_0_x_copy_leaves_the_main_0_x_service_alone() {
    let machine = Machine::new();
    let service = machine.service("dirad", "main");
    machine.install_0_x("second", &service);

    let calls = machine.uninstall("second");
    assert!(!machine.path("second/dira").exists());
    assert!(teardowns(&calls).is_empty(), "{calls:?}");
    assert!(service.exists());

    machine.install_0_x("main", &service);
    machine.uninstall("main");
    assert!(!service.exists());
}

/// Replacing 0.x stops its daemon, so a daemon of the new version has to take
/// over, also when no service was asked for.
#[test]
fn replacing_a_major_keeps_a_daemon_running() {
    let machine = Machine::new();
    let service = machine.service("dirad", "bin");
    machine.install_0_x("bin", &service);
    std::fs::write(machine.path("running"), "").unwrap();

    let calls = machine.replace_with_1_0("bin");
    assert!(!service.exists());
    let stopped = position(&calls, "old daemon stop").expect("the old daemon is stopped");
    let started = position(&calls, "new daemon start").unwrap_or_else(|| panic!("{calls:?}"));
    assert!(stopped < started, "{calls:?}");
}

#[test]
fn replacing_a_major_starts_nothing_when_nothing_ran() {
    let machine = Machine::new();
    let service = machine.service("dirad", "bin");
    machine.install_0_x("bin", &service);

    let calls = machine.replace_with_1_0("bin");
    assert_eq!(position(&calls, "new daemon start"), None, "{calls:?}");
}

/// Replacing a second 0.x copy is not a reason to touch the main install.
#[test]
fn replacing_a_second_0_x_copy_leaves_the_main_service_alone() {
    let machine = Machine::new();
    let service = machine.service("dirad", "main");
    machine.install_0_x("second", &service);
    std::fs::write(machine.path("running"), "").unwrap();

    let calls = machine.replace_with_1_0("second");
    assert!(teardowns(&calls).is_empty(), "{calls:?}");
    assert!(service.exists());
    assert_eq!(position(&calls, "new daemon start"), None, "{calls:?}");
}

/// Both installers spell the service names out, for an install whose dira is gone.
#[test]
fn the_installers_use_the_service_names_dira_registers() {
    let instance = Instance::parse("default").unwrap();
    let sh = include_str!("../../../install.sh");
    let unit = instance.systemd_unit();
    let unit = unit.trim_end_matches(".service");
    assert!(sh.contains(&format!(
        "svc=\"{unit}${{DIRA_INSTANCE:+-$DIRA_INSTANCE}}\""
    )));
    assert!(sh.contains("LaunchAgents/sh.dirahq.$svc.plist"));
    assert_eq!(instance.launchd_label(), format!("sh.dirahq.{unit}"));

    let ps1 = include_str!("../../../install.ps1");
    let task = instance.task_name();
    assert!(ps1.contains(&format!(
        "\"{task}-$env:DIRA_INSTANCE\" }} else {{ '{task}' }}"
    )));
}
