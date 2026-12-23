//! Three daemons in one home directory, told apart by nothing but their instance
//! name (DIRASH-0072): each has its own files, socket and port, and none touches
//! what a 0.x install left there.
#![cfg(unix)]

use dira_core::protocol::{Request, Response};
use dira_core::Config;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Kills the daemon on drop, so a failed assertion leaves nothing running.
struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The config a process of `instance` resolves, with the environment this test set.
fn config_of(instance: &str) -> Config {
    std::env::set_var("DIRA_INSTANCE", instance);
    let config = Config::load().unwrap();
    std::env::remove_var("DIRA_INSTANCE");
    config
}

async fn ask(sock: &Path, req: &Request) -> Option<Response> {
    let mut stream = dira_ipc::connect(sock).await.ok()?;
    dira_ipc::write_frame(&mut stream, &serde_json::to_vec(req).unwrap())
        .await
        .ok()?;
    serde_json::from_slice(&dira_ipc::read_frame(&mut stream).await.ok()?).ok()
}

/// `(pid, db path, port problem)` once the daemon on `sock` answers.
async fn info(sock: &Path) -> (u32, String, Option<String>) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(Response::DaemonInfo {
            pid,
            db_path,
            http_ingress_error,
            ..
        }) = ask(sock, &Request::DaemonInfo).await
        {
            return (pid, db_path.unwrap(), http_ingress_error);
        }
        assert!(Instant::now() < deadline, "nothing on {}", sock.display());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn files_under(dir: &Path, out: &mut BTreeSet<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        // Not `is_dir()` on the path: a socket must be listed, not followed.
        if entry.file_type().unwrap().is_dir() {
            files_under(&entry.path(), out);
        } else {
            out.insert(entry.path());
        }
    }
}

#[tokio::test]
async fn instances_run_side_by_side_and_leave_a_0_x_install_alone() {
    // Under /tmp, not $TMPDIR: on macOS that alone nearly fills `sun_path`.
    let home = tempfile::Builder::new()
        .prefix("dira")
        .tempdir_in("/tmp")
        .unwrap();
    let home = home.path();
    for (key, value) in [
        ("HOME", home.to_path_buf()),
        ("XDG_RUNTIME_DIR", home.join("run")),
        ("XDG_DATA_HOME", home.join("data")),
        ("XDG_CONFIG_HOME", home.join("config")),
        ("XDG_CACHE_HOME", home.join("cache")),
    ] {
        std::env::set_var(key, value);
    }
    for (key, _) in std::env::vars() {
        if key.starts_with("DIRA_") {
            std::env::remove_var(key);
        }
    }

    // What 0.x keeps, on either platform. Not a valid database or socket, so a
    // daemon that opened one would also fail to start.
    let old: Vec<PathBuf> = [
        "run/dira.sock",
        "run/dirad.pid",
        "data/dira/dira.db",
        "config/dira/config.toml",
        "Library/Application Support/sh.dirahq.dira/dira.db",
        "Library/Application Support/sh.dirahq.dira/dira.sock",
        "Library/Application Support/sh.dirahq.dira/config.toml",
    ]
    .map(|p| home.join(p))
    .into();
    for path in &old {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "0.x").unwrap();
    }

    let names = ["", "e2e-a", "e2e-b"];
    let mut daemons = Vec::new();
    let mut seen = BTreeSet::new();
    for name in names {
        let config = config_of(name);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_dirad"));
        if name.is_empty() {
            // The one fixed port, which a real install may hold on this machine.
            cmd.env("DIRA_HTTP_PORT", "0");
        } else {
            // The way a service manager names an instance.
            cmd.args(["--instance", name]);
        }
        let child = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Daemon(child);
        let (pid, db, port_error) = info(&config.socket_path).await;
        assert_eq!(pid, daemon.0.id(), "`{name}` answered from another process");
        assert_eq!(db, config.db_path.display().to_string());
        assert_eq!(port_error, None, "`{name}` could not bind its port");
        assert!(seen.insert(db));
        daemons.push((daemon, config));
    }

    // Every file belongs to exactly one instance, or to 0.x.
    let mut files = BTreeSet::new();
    files_under(home, &mut files);
    for file in files.iter().filter(|f| !old.contains(f)) {
        let owner = file
            .components()
            .filter(|c| c.as_os_str().to_string_lossy().contains("dira-v1"))
            .count();
        assert_eq!(owner, 1, "{} belongs to no instance", file.display());
    }
    for path in &old {
        assert_eq!(std::fs::read(path).unwrap(), b"0.x", "{}", path.display());
    }

    // Stopping one leaves the others running.
    let (mut first, config) = daemons.remove(1);
    ask(&config.socket_path, &Request::Shutdown).await;
    let deadline = Instant::now() + Duration::from_secs(15);
    while first.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the instance did not stop");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for (daemon, config) in &daemons {
        assert_eq!(info(&config.socket_path).await.0, daemon.0.id());
    }
}
