//! Shared fixtures for the tests that exec the real `dira` binary.
//!
//! D-0021 governs this file. Its two rules are the reason it exists as one
//! module rather than a copy per test binary:
//!
//! 1. **Every env var that steers a write path lives in [`isolate_user_dirs`],
//!    not inline in one test.** Issue #90 was a test that added a var in one
//!    place and polluted the developer's real update-check cache from another.
//!    Two copies of the helper reproduce that failure by construction — and
//!    had already begun to: the copy added with `dira onboard` set
//!    `USERPROFILE`, `DIRA_DB_PATH` and `DIRA_SOCKET_PATH`, and the original
//!    did not.
//! 2. **No bare `Command::output()`/`status()`.** Both go through
//!    [`output_staged`]/[`status_staged`], which serialise the *spawn* against
//!    binary staging. The fork window is what produced the `ETXTBSY` flakes in
//!    issue #80; the lock closes it, and is released before the wait so tests
//!    still overlap.

#![allow(dead_code)] // each test binary uses a different subset
#![allow(unused_imports)] // ditto — a binary that doesn't use MockGitHub doesn't need axum

use std::path::Path;
use std::process::{Command, Output};
use std::sync::Mutex;

/// Serialises `spawn` against binary staging.
///
/// The race is not path contention — each test has its own tempdir — but fd
/// inheritance across a fork inside one process: thread A opens its staged
/// binary for writing while thread B forks, B's child inherits the write fd,
/// and A's exec of that inode hits `ETXTBSY`. Go hit the identical race in
/// golang/go#22315.
///
/// This is also why write-then-rename is not sufficient on its own (the
/// original proposal in issue #80): the inherited fd refers to the inode, and
/// renaming merely gives that inode another name. The window has to be closed
/// on the fork side.
static EXEC_STAGING: Mutex<()> = Mutex::new(());

/// Hold the staging lock directly — for a caller that *writes* staged
/// binaries and must keep other threads from forking across both writes.
pub fn lock_staging() -> std::sync::MutexGuard<'static, ()> {
    // A panicking test elsewhere must not cascade into "all subsequent spawns
    // panic on a poisoned lock" — the guarded data is `()`, so there is no
    // invariant left to protect.
    EXEC_STAGING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// [`Command::output`] with the fork serialised against binary staging.
///
/// Mirrors `output()`'s own stdio setup (stdin null, stdout/stderr piped); the
/// only difference is that the `spawn` happens under [`EXEC_STAGING`].
pub fn output_staged(cmd: &mut Command) -> std::io::Result<Output> {
    let child = {
        let _staging = lock_staging();
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?
    };
    child.wait_with_output()
}

/// [`output_staged`] with `stdin` written to the child and then closed, the
/// way a harness feeds a hook its payload.
pub fn output_with_stdin(cmd: &mut Command, stdin: &[u8]) -> std::io::Result<Output> {
    let mut child = {
        let _staging = lock_staging();
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?
    };
    {
        use std::io::Write;
        child.stdin.take().expect("piped stdin").write_all(stdin)?;
    }
    child.wait_with_output()
}

/// Recursively find a file named `name` under `root`, if any.
pub fn find_file(root: &Path, name: &str) -> Option<std::path::PathBuf> {
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_file(&path, name) {
                return Some(found);
            }
        } else if path.file_name().and_then(|n| n.to_str()) == Some(name) {
            return Some(path);
        }
    }
    None
}

/// Did a `dira hook` under the isolated `home` try to reach the daemon? The
/// isolated socket is never created, so any forward attempt fails and leaves
/// the `hook-health.json` breadcrumb; a hook that never forwards leaves none.
pub fn hook_forward_attempted(home: &Path) -> bool {
    find_file(home, "hook-health.json").is_some()
}

/// [`Command::status`] with the same serialisation. Inherits stdio, as
/// `status()` does.
pub fn status_staged(cmd: &mut Command) -> std::io::Result<std::process::ExitStatus> {
    let mut child = {
        let _staging = lock_staging();
        cmd.spawn()?
    };
    child.wait()
}

/// Point every user-directory lookup the subprocess makes at `home`.
///
/// `directories::ProjectDirs` reads `$HOME` on macOS and
/// `$XDG_CACHE_HOME`/`$HOME` on Linux; `dira_core::config::home_dir` also
/// consults `USERPROFILE`. None of these is exposed as a CLI flag, so
/// `--bin-dir` alone is not containment.
///
/// The socket and database paths are here too, and deliberately point at
/// files that are never created: the control socket is machine-global, so
/// without this a test would find the developer's real `dirad` — a worktree
/// does not isolate it.
///
/// **Add any new write-path env var here**, never inline in one test. That is
/// the whole point of the helper (D-0021).
pub fn isolate_user_dirs(cmd: &mut Command, home: &Path) {
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("DIRA_SOCKET_PATH", home.join("isolated-never-created.sock"))
        .env("DIRA_DB_PATH", home.join("isolated.db"))
        // A developer working on a named instance must not steer the subprocess.
        .env_remove("DIRA_INSTANCE")
        // A developer with a relocated Claude Code config (`CLAUDE_CONFIG_DIR`
        // set in their own shell) must not have it leak into a subprocess that
        // is supposed to see only the isolated `home` above — `hook_yield`
        // and `init::harness_config_paths` both honour this var to find
        // Claude's user-scope settings.json.
        .env_remove("CLAUDE_CONFIG_DIR")
        // Nor the developer's own link: a runner token or a device secret in the
        // shell would claim or sign as a real device, on the real cloud.
        .env_remove("DIRA_RUNNER_TOKEN")
        .env_remove("DIRA_DEVICE_SECRET")
        .env("DIRA_CLOUD_URL", "http://127.0.0.1:9");
}

/// The key every fixture release is signed with, made once per test binary.
pub fn release_key() -> &'static dira_release::sign::SecretKey {
    static KEY: std::sync::OnceLock<dira_release::sign::SecretKey> = std::sync::OnceLock::new();
    KEY.get_or_init(dira_release::sign::SecretKey::generate)
}

/// Make `cmd` trust [`release_key`] and nothing else. Debug builds only: the
/// variable is not compiled into a release binary.
pub fn trust_release_key(cmd: &mut Command) {
    let keys = serde_json::to_string(&[release_key().public()]).unwrap();
    cmd.env("DIRA_TEST_RELEASE_KEYS", keys);
}

/// `(manifest, signatures)` for the archives in `dir`, the way the release
/// workflow makes them.
pub fn signed_manifest(dir: &Path, version: &str, targets: &[&str]) -> (Vec<u8>, Vec<u8>) {
    let manifest = dira_release::sign::build_manifest(dir, version, targets).unwrap();
    let signatures = dira_release::sign::sign_manifest(&manifest, &[release_key()]);
    (manifest, signatures)
}

/// The target of the fixture releases. No real build has this name.
pub const TARGET: &str = "e2e-test-target";

/// Build `dira-v<version>-<TARGET>.tar.gz` in `dir`, with a `dira` that is the
/// shell script `dira` and a `dirad` that only says its version. Returns its name.
#[cfg(unix)]
pub fn build_fixture_archive(dir: &Path, version: &str, dira: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let root = dir.join(format!("root-{version}"));
    std::fs::create_dir_all(&root).unwrap();
    for (name, body) in [
        ("dira", dira),
        ("dirad", &format!("echo 'dirad {version}'")),
    ] {
        let path = root.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let archive = dira_release::archive_name(version, TARGET);
    // `tar` forks like any other subprocess, so its child can inherit a write fd
    // to a binary another thread is staging. Same lock, same reason.
    let mut tar = Command::new("tar");
    tar.arg("-czf")
        .arg(dir.join(&archive))
        .arg("-C")
        .arg(&root)
        .args(["dira", "dirad"]);
    assert!(status_staged(&mut tar).unwrap().success());
    archive
}

// ---------------------------------------------------------------------------
// mock GitHub: one route for `/repos/{repo}/releases/latest`, one generic
// filename-keyed asset route standing in for `DIRA_DOWNLOAD_URL`'s base.
//
// Started life in `update_e2e.rs` (`dira update`'s own e2e suite); moved here
// so `cloud_init_e2e.rs` can reuse `download_base()` for the release-digest
// fetch (WP-G) without a second copy of the same mock server drifting from
// this one.
// ---------------------------------------------------------------------------

use axum::extract::Path as AxPath;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Default)]
struct MockState {
    latest_body: Arc<Mutex<String>>,
    list_body: Arc<Mutex<String>>,
    assets: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    /// When set, answer 401 to any request carrying an `Authorization` header
    /// while still serving anonymous ones — GitHub's behaviour for a stale or
    /// expired token.
    reject_authorized: Arc<Mutex<bool>>,
}

pub struct MockGitHub {
    base_url: String,
    state: MockState,
}

impl MockGitHub {
    pub async fn start() -> Self {
        let state = MockState::default();

        let latest_state = state.clone();
        let list_state = state.clone();
        let assets_state = state.clone();
        let router = Router::new()
            .route(
                "/repos/{repo}/releases",
                get(move || {
                    let body = list_state.list_body.lock().unwrap().clone();
                    async move { ([("content-type", "application/json")], body) }
                }),
            )
            .route(
                "/repos/{repo}/releases/latest",
                get(
                    move |AxPath(_repo): AxPath<String>, headers: axum::http::HeaderMap| {
                        // Stands in for a stale/expired credential: GitHub 401s
                        // an request carrying a bad bearer while serving the
                        // very same endpoint anonymously. See
                        // `reject_authorized_requests`.
                        let reject = *latest_state.reject_authorized.lock().unwrap();
                        let authorized = headers.contains_key(axum::http::header::AUTHORIZATION);
                        let body = latest_state.latest_body.lock().unwrap().clone();
                        async move {
                            if reject && authorized {
                                return StatusCode::UNAUTHORIZED.into_response();
                            }
                            ([("content-type", "application/json")], body).into_response()
                        }
                    },
                ),
            )
            .route(
                "/assets/{filename}",
                get(move |AxPath(filename): AxPath<String>| {
                    let assets_state = assets_state.clone();
                    async move {
                        let assets = assets_state.assets.lock().unwrap();
                        match assets.get(&filename) {
                            Some(bytes) => (StatusCode::OK, bytes.clone()).into_response(),
                            None => StatusCode::NOT_FOUND.into_response(),
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock GitHub server");
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        Self {
            base_url: format!("http://{addr}"),
            state,
        }
    }

    pub fn download_base(&self) -> String {
        format!("{}/assets", self.base_url)
    }

    /// The mock server's own root — what `DIRA_API_URL` should point at for
    /// a test that exercises `/repos/{repo}/releases/latest` (i.e. anything
    /// that resolves "latest" rather than pinning `--version`).
    pub fn api_base(&self) -> &str {
        &self.base_url
    }

    /// Publish `releases` (tag, asset names), newest first. The first is what
    /// `/releases/latest` answers.
    pub fn set_releases(&self, releases: &[(&str, &[String])]) {
        let body: Vec<_> = releases
            .iter()
            .map(|(tag, assets)| {
                serde_json::json!({
                    "tag_name": tag,
                    "prerelease": false,
                    "draft": false,
                    "assets": assets.iter().enumerate().map(|(id, name)| serde_json::json!({
                        "id": id, "name": name, "browser_download_url": "", "state": "uploaded",
                    })).collect::<Vec<_>>(),
                })
            })
            .collect();
        *self.state.latest_body.lock().unwrap() = body[0].to_string();
        *self.state.list_body.lock().unwrap() = serde_json::Value::from(body).to_string();
    }

    /// Make every authenticated request 401 while anonymous ones keep working.
    pub fn reject_authorized_requests(&self) {
        *self.state.reject_authorized.lock().unwrap() = true;
    }

    pub fn remove_asset(&self, name: &str) {
        self.state.assets.lock().unwrap().remove(name);
    }

    pub fn put_asset(&self, name: &str, bytes: Vec<u8>) {
        self.state
            .assets
            .lock()
            .unwrap()
            .insert(name.to_string(), bytes);
    }
}

/// The targets a cloud bootstrap installs onto.
pub const LINUX: [&str; 2] = ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"];

/// A mock release server with a signed manifest covering both musl targets, at
/// the version this test binary was built with — the same version the cloud wiring
/// pins, so a real run resolves against it deterministically. Each "archive" is just its target's name.
pub async fn mock_release() -> MockGitHub {
    let mock = MockGitHub::start().await;
    let version = env!("CARGO_PKG_VERSION");
    let dir = tempfile::tempdir().unwrap();
    for target in LINUX {
        let name = dira_release::archive_name(version, target);
        std::fs::write(dir.path().join(name), target).unwrap();
    }
    let (manifest, signatures) = signed_manifest(dir.path(), version, &LINUX);
    mock.put_asset(dira_release::MANIFEST_NAME, manifest);
    mock.put_asset(dira_release::SIGNATURES_NAME, signatures);
    mock
}

pub fn sha256(text: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(text))
}

/// A stand-in for `dirad` on `<home>/isolated-never-created.sock`, the socket
/// [`isolate_user_dirs`] names. It answers a ping, says yes to the rest and
/// remembers what it was asked. Call it from a multi-threaded runtime.
#[cfg(unix)]
pub fn fake_daemon(home: &Path) -> Arc<Mutex<Vec<dira_core::protocol::Request>>> {
    use dira_core::protocol::{Request, Response};
    let asked = Arc::new(Mutex::new(Vec::new()));
    let listener =
        std::os::unix::net::UnixListener::bind(home.join("isolated-never-created.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::UnixListener::from_std(listener).unwrap();
    let seen = asked.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let Ok(frame) = dira_ipc::read_frame(&mut stream).await else {
                continue;
            };
            let request: Request = serde_json::from_slice(&frame).unwrap();
            let answer = match request {
                Request::Ping => Response::Pong,
                _ => Response::Ok,
            };
            seen.lock().unwrap().push(request);
            let bytes = serde_json::to_vec(&answer).unwrap();
            let _ = dira_ipc::write_frame(&mut stream, &bytes).await;
        }
    });
    asked
}
