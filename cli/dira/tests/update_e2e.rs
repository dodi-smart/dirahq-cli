//! End-to-end integration test for `dira update` (production-distribution
//! plan §A3 / task T4).
//!
//! unix-only: this test shells real `#!/bin/sh` fixture scripts (both the
//! "installed" `dira`/`dirad` and the ones packed into the fixture archive)
//! and asserts on `0o755` mode bits — neither the shebang trick nor
//! `PermissionsExt` has a windows equivalent. The windows swap path is
//! covered by `replace.rs`'s unit tests instead (`swap_in`'s
//! `#[cfg(windows)]` rename-around-a-locked-dest logic and
//! `artifact.rs`'s `#[cfg(windows)]` zip-extraction tests).
//!
//! `dira` is a bin-only crate (no `[lib]` target), so this can't call
//! `update::run` directly — it drives the real compiled binary as a
//! subprocess, exactly the way a user would, against a local mock GitHub
//! (an `axum` server — already a dev-dependency for `device.rs`'s mock cloud,
//! see `src/test_support.rs`) and a real `.tar.gz` built at test time with
//! `tar`.
//!
//! # Safety: this test NEVER touches the real daemon or `~/.local/bin`
//!
//! Every invocation below passes `--no-restart` and an explicit
//! `--bin-dir` pointing into a `tempfile::tempdir()`. `--no-restart` means
//! `update::run` returns before it ever calls `daemon::restart` — so even
//! though this machine may have a real launchd-supervised `dirad` running,
//! nothing here can reach it. `DIRA_SOCKET_PATH` is also isolated, purely as
//! defense in depth.
//!
//! The subprocess's HOME is redirected into the same tempdir by
//! [`isolate_user_dirs`], because `--bin-dir` does NOT cover everything
//! `dira update` writes: the update-check cache lives at
//! `project_dirs()?.cache_dir()/update-check.json`, resolved from the real
//! `$HOME` and reachable by no CLI flag. Without that redirect a `--check`
//! run here persisted the mock's fixture tag into the developer's own cache,
//! and every subsequent real `dira` invocation on that machine advertised an
//! upgrade to a version that does not exist. Any new env var that steers a
//! *write* path belongs in `isolate_user_dirs`, not in one test.
//!
//! # Why the subprocess is a *copy* of the test binary, not a symlink or the
//! # original path
//!
//! `update::replace::discover_install` refuses to run when the *running
//! process's own* `current_exe()` resolves under a `target/{release,debug}`
//! ancestor (`Guard::DevBuild` — never overridable, not even by `--force`;
//! see `replace.rs`). `CARGO_BIN_EXE_dira` (what `cargo test` builds) is
//! exactly such a path. So each test copies that binary into the fake
//! install's `bin_dir` first and runs *that* copy — its `current_exe()`
//! then resolves inside the tempdir, matching a real installed `dira`, and
//! the swap logic gets to run for real.

#![cfg(unix)]

mod common;
use common::{
    build_fixture_archive, isolate_user_dirs, lock_staging, output_staged, signed_manifest,
    trust_release_key, MockGitHub, TARGET,
};
use dira_release::{MANIFEST_NAME, SIGNATURES_NAME};

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

// ---------------------------------------------------------------------------
// fixture release
// ---------------------------------------------------------------------------

/// Upload a complete, signed release to the mock. Returns its asset names, for
/// [`MockGitHub::set_releases`].
fn publish(mock: &MockGitHub, workdir: &Path, version: &str) -> Vec<String> {
    let archive = build_fixture_archive(workdir, version, &format!("echo \"dira {version}\""));
    let (manifest, signatures) = signed_manifest(workdir, version, &[TARGET]);
    mock.put_asset(&archive, std::fs::read(workdir.join(&archive)).unwrap());
    mock.put_asset(SIGNATURES_NAME, signatures);
    mock.put_asset(MANIFEST_NAME, manifest);
    vec![archive, SIGNATURES_NAME.into(), MANIFEST_NAME.into()]
}

// ---------------------------------------------------------------------------
// fake install directory
// ---------------------------------------------------------------------------

/// Populate `bin_dir` with a "currently installed" `dira` + `dirad`: `dira`
/// is a **copy of the real compiled test binary** (see the module docs on
/// why this matters for `discover_install`'s `DevBuild` guard), and `dirad`
/// is an inert placeholder. Returns their original byte content, for
/// byte-identical assertions after a failed update.
fn seed_install(bin_dir: &Path) -> (Vec<u8>, Vec<u8>) {
    std::fs::create_dir_all(bin_dir).unwrap();
    let dira_src = std::fs::read(env!("CARGO_BIN_EXE_dira")).unwrap();
    let dirad_src =
        b"#!/bin/sh\necho \"dirad (placeholder, never executed by this test)\"\n".to_vec();

    // Held across BOTH writes so no other test thread can fork while a write fd
    // to a staged executable is open. See `EXEC_STAGING`.
    let _staging = lock_staging();
    for (name, bytes) in [("dira", &dira_src), ("dirad", &dirad_src)] {
        let path = bin_dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    (dira_src, dirad_src)
}

fn run_update(bin_dir: &Path, mock: &MockGitHub, extra_args: &[&str]) -> Output {
    let mut cmd = Command::new(bin_dir.join("dira"));
    cmd.arg("update")
        .arg("--bin-dir")
        .arg(bin_dir)
        .arg("--no-restart")
        // `--no-restart` already means the D2 plugin-refresh arm (inside
        // `daemon::restart`'s `Ok(())` branch) can never run here, but
        // `--no-zavet` is added anyway on the same D-0021 principle as the
        // rest of this helper: a test that execs the real binary isolates
        // every user dir it touches, rather than relying on one guard
        // (`--no-restart`) to also cover a second, unrelated one. Without
        // this, a dev machine with a real `claude` on PATH would be one
        // refactor away from this test suite shelling out to it for real.
        .arg("--no-zavet")
        .args(extra_args)
        .env("DIRA_API_URL", mock.api_base())
        .env("DIRA_DOWNLOAD_URL", mock.download_base())
        // The mock's `/repos/{repo}/releases/latest` route captures a single
        // path segment; the real default (`dodi-smart/dirahq-cli`) is two.
        .env("DIRA_REPO", "test-repo")
        .env("DIRA_TARGET", TARGET)
        .env_remove("CI")
        .env_remove("DIRA_DISABLE_AUTOUPDATE")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN");
    trust_release_key(&mut cmd);
    // `bin_dir` is `<tempdir>/bin`, so its parent is the per-test tempdir.
    isolate_user_dirs(
        &mut cmd,
        bin_dir.parent().expect("bin_dir has a tempdir parent"),
    );
    output_staged(&mut cmd).expect("spawn the copied dira binary")
}

fn mode_of(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn successful_update_replaces_both_binaries_mode_0755_and_cleans_up_backups() {
    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = tmp.path().join("bin");
    seed_install(&bin_dir);

    let mock = MockGitHub::start().await;
    publish(&mock, tmp.path(), "9.9.9");

    let out = run_update(&bin_dir, &mock, &["--version", "9.9.9", "--allow-major"]);
    assert!(
        out.status.success(),
        "update failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let dira_out = std::fs::read_to_string(bin_dir.join("dira")).unwrap();
    assert!(
        dira_out.contains("9.9.9"),
        "swapped-in dira was: {dira_out}"
    );
    let dirad_out = std::fs::read_to_string(bin_dir.join("dirad")).unwrap();
    assert!(
        dirad_out.contains("9.9.9"),
        "swapped-in dirad was: {dirad_out}"
    );

    assert_eq!(mode_of(&bin_dir.join("dira")), 0o755);
    assert_eq!(mode_of(&bin_dir.join("dirad")), 0o755);

    assert!(
        !bin_dir.join(".dira.bak").exists(),
        "backup must be cleaned up on success"
    );
    assert!(
        !bin_dir.join(".dirad.bak").exists(),
        "backup must be cleaned up on success"
    );
}

/// `--no-zavet` (baked into every `run_update` call — see its comment) must
/// actually suppress the post-update zavet plugin refresh: a successful
/// update's stdout must carry no `zavet plugin:` line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn successful_update_with_no_zavet_prints_no_plugin_refresh_line() {
    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = tmp.path().join("bin");
    seed_install(&bin_dir);

    let mock = MockGitHub::start().await;
    publish(&mock, tmp.path(), "9.9.8");

    let out = run_update(&bin_dir, &mock, &["--version", "9.9.8", "--allow-major"]);
    assert!(
        out.status.success(),
        "update failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("zavet plugin:"),
        "--no-zavet must suppress the plugin refresh line: stdout={stdout:?}"
    );
}

/// A stale `GITHUB_TOKEN` in the environment must not break `dira update`.
///
/// Real-world report: an expired token exported in the user's shell — common,
/// and nothing to do with dira — turned every release lookup into a hard 401
/// against a repo that needs no credentials at all. A token only lifts GitHub's
/// anonymous rate limit here, so a rejected one is dropped and resolution
/// continues anonymously. Same fix as `install.sh` / `install.ps1`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_token_falls_back_to_anonymous_resolution() {
    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = tmp.path().join("bin");
    seed_install(&bin_dir);

    let mock = MockGitHub::start().await;
    let assets = publish(&mock, tmp.path(), "42.0.0");
    mock.set_releases(&[("v42.0.0", &assets)]);
    mock.reject_authorized_requests();

    let mut cmd = Command::new(bin_dir.join("dira"));
    cmd.arg("update")
        .arg("--bin-dir")
        .arg(&bin_dir)
        .arg("--no-restart")
        .arg("--check")
        .env("DIRA_API_URL", mock.api_base())
        .env("DIRA_DOWNLOAD_URL", mock.download_base())
        .env("DIRA_REPO", "test-repo")
        .env("DIRA_TARGET", TARGET)
        // The whole point: a credential the server rejects.
        .env("GITHUB_TOKEN", "ghp_expiredAndNoLongerValid")
        .env_remove("GH_TOKEN")
        .stdin(std::process::Stdio::null());
    trust_release_key(&mut cmd);
    isolate_user_dirs(
        &mut cmd,
        bin_dir.parent().expect("bin_dir has a tempdir parent"),
    );
    let out = output_staged(&mut cmd).expect("spawn the copied dira binary");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "a rejected token must not fail the check: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains("42.0.0"),
        "must still resolve the release anonymously: stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stderr.contains("rejected by GitHub (401)"),
        "must say why the token was ignored: stderr={stderr:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_resolves_against_the_latest_endpoint_and_mutates_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = tmp.path().join("bin");
    let (orig_dira, orig_dirad) = seed_install(&bin_dir);

    let mock = MockGitHub::start().await;
    let assets = publish(&mock, tmp.path(), "42.0.0");
    mock.set_releases(&[("v42.0.0", &assets)]);

    let out = run_update(&bin_dir, &mock, &["--check"]);
    assert!(
        out.status.success(),
        "--check must exit 0: stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("42.0.0"),
        "expected the resolved version in stdout, got stdout={stdout:?} stderr={stderr:?}"
    );

    assert_eq!(
        std::fs::read(bin_dir.join("dira")).unwrap(),
        orig_dira,
        "--check must not touch dira"
    );
    assert_eq!(
        std::fs::read(bin_dir.join("dirad")).unwrap(),
        orig_dirad,
        "--check must not touch dirad"
    );
    assert!(!bin_dir.join(".dira.bak").exists());
    assert!(!bin_dir.join(".dirad.bak").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_exits_zero_even_when_the_asset_host_is_unreachable() {
    // Point at a port nothing is listening on -- simulates "offline". `--check`
    // must still exit 0 (script-friendly), per plan §A3 item 6.
    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = tmp.path().join("bin");
    seed_install(&bin_dir);

    let mut cmd = Command::new(bin_dir.join("dira"));
    cmd.arg("update")
        .arg("--bin-dir")
        .arg(&bin_dir)
        .arg("--no-restart")
        .arg("--check")
        .env("DIRA_API_URL", "http://127.0.0.1:1") // nothing listens on port 1
        .env("DIRA_TARGET", TARGET)
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .stdin(std::process::Stdio::null());
    trust_release_key(&mut cmd);
    isolate_user_dirs(
        &mut cmd,
        bin_dir.parent().expect("bin_dir has a tempdir parent"),
    );
    let out = output_staged(&mut cmd).expect("spawn the copied dira binary");

    assert!(
        out.status.success(),
        "--check must exit 0 even offline: stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Every way a release can be wrong is refused before a binary is touched, by a
/// hand-run update and by `--auto` alike.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_release_is_refused_and_leaves_the_install_alone() {
    type Spoil = fn(&MockGitHub, &Path);
    let cases: [(&str, Spoil, &str); 6] = [
        (
            "tampered archive",
            |m, _| m.put_asset(&dira_release::archive_name("9.9.9", TARGET), b"evil".into()),
            "checksum mismatch",
        ),
        (
            "tampered manifest",
            |m, dir| {
                let (manifest, _) = signed_manifest(dir, "9.9.9", &[TARGET]);
                let text = String::from_utf8(manifest).unwrap();
                m.put_asset(MANIFEST_NAME, text.replace("sha256", "sha256 ").into())
            },
            "not valid",
        ),
        (
            "signed by someone else",
            |m, dir| {
                let manifest = dira_release::sign::build_manifest(dir, "9.9.9", &[TARGET]).unwrap();
                let other = dira_release::sign::SecretKey::generate();
                let sig = dira_release::sign::sign_manifest(&manifest, &[&other]);
                m.put_asset(SIGNATURES_NAME, sig)
            },
            "not signed by a key this dira trusts",
        ),
        (
            "unsigned",
            |m, _| m.remove_asset(SIGNATURES_NAME),
            "could not get the signed manifest",
        ),
        (
            "still uploading",
            |m, _| m.remove_asset(MANIFEST_NAME),
            "could not get the signed manifest",
        ),
        (
            "an older release's files under a newer tag",
            |m, dir| {
                build_fixture_archive(dir, "0.0.1", "echo \"dira 0.0.1\"");
                let (manifest, signatures) = signed_manifest(dir, "0.0.1", &[TARGET]);
                m.put_asset(MANIFEST_NAME, manifest);
                m.put_asset(SIGNATURES_NAME, signatures);
            },
            "is for 0.0.1, not 9.9.9",
        ),
    ];

    for (what, spoil, expected) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        let (orig_dira, orig_dirad) = seed_install(&bin_dir);
        let mock = MockGitHub::start().await;
        publish(&mock, tmp.path(), "9.9.9");
        spoil(&mock, tmp.path());

        let args = ["--version", "9.9.9", "--allow-major"];
        let out = run_update(&bin_dir, &mock, &args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{what} must be refused");
        assert!(stderr.contains(expected), "{what}: {stderr}");
        assert_eq!(std::fs::read(bin_dir.join("dira")).unwrap(), orig_dira);
        assert_eq!(std::fs::read(bin_dir.join("dirad")).unwrap(), orig_dirad);
        assert!(!bin_dir.join(".dira-update").exists(), "{what}: no swap");
    }
}

/// `MAJOR.MINOR.PATCH` of this build, bumped so it is newer in the same major.
fn next_minor() -> String {
    let v = semver::Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
    format!("{}.{}.0", v.major, v.minor + 1)
}

fn next_major() -> String {
    let v = semver::Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
    format!("{}.0.0", v.major + 1)
}

/// #271: the newest release is public but still building. Nothing offers it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_without_its_binaries_is_never_offered() {
    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = tmp.path().join("bin");
    let (orig_dira, _) = seed_install(&bin_dir);
    let mock = MockGitHub::start().await;
    let building = format!("v{}", next_minor());
    let half = [dira_release::archive_name(&next_minor(), TARGET)];
    mock.set_releases(&[(&building, &half)]);

    let out = run_update(&bin_dir, &mock, &["--check", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["update_available"], false, "{v}");
    assert!(v["error"].is_null(), "{v}");

    let out = run_update(&bin_dir, &mock, &["--auto"]);
    assert!(out.status.success(), "background mode just waits");
    let out = run_update(&bin_dir, &mock, &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no complete signed release"));
    assert_eq!(std::fs::read(bin_dir.join("dira")).unwrap(), orig_dira);
}

/// With a new major out, `--auto` installs the newest release of the installed
/// major, a hand-run update refuses without a terminal, and `--allow-major` is
/// the way to say yes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_major_is_never_installed_without_a_yes() {
    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = tmp.path().join("bin");
    let (orig_dira, _) = seed_install(&bin_dir);
    let mock = MockGitHub::start().await;
    let major = publish(&mock, tmp.path(), &next_major());
    let (major_tag, minor_tag) = (format!("v{}", next_major()), format!("v{}", next_minor()));
    let only_major: &[(&str, &[String])] = &[(&major_tag, &major)];
    mock.set_releases(only_major);

    let out = run_update(&bin_dir, &mock, &["--auto"]);
    assert!(out.status.success());
    let out = run_update(&bin_dir, &mock, &["--auto", "--allow-major"]);
    assert!(out.status.success());
    let out = run_update(&bin_dir, &mock, &[]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("different major version"), "{stderr}");
    assert!(stderr.contains("--allow-major"), "{stderr}");
    assert_eq!(std::fs::read(bin_dir.join("dira")).unwrap(), orig_dira);

    let out = run_update(&bin_dir, &mock, &["--allow-major"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dira = std::fs::read_to_string(bin_dir.join("dira")).unwrap();
    assert!(dira.contains(&next_major()));

    // The same channel with a release inside the installed major as well.
    seed_install(&bin_dir);
    let minor = publish(&mock, tmp.path(), &next_minor());
    mock.set_releases(&[(&major_tag, &major), (&minor_tag, &minor)]);
    let out = run_update(&bin_dir, &mock, &["--auto"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dira = std::fs::read_to_string(bin_dir.join("dira")).unwrap();
    assert!(dira.contains(&next_minor()), "{dira}");
}

/// A build the release workflow did not make never replaces an install, however
/// it is run: copied out of its build directory, from a custom target directory,
/// with `--force`, in the background or as a rollback.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_development_build_never_replaces_an_install() {
    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = tmp.path().join("bin");
    let (orig_dira, orig_dirad) = seed_install(&bin_dir);
    let mock = MockGitHub::start().await;
    publish(&mock, tmp.path(), "9.9.9");

    for args in [
        &["--version", "9.9.9", "--force", "--allow-major"][..],
        &["--auto"],
        &["--rollback"],
    ] {
        let mut cmd = Command::new(bin_dir.join("dira"));
        cmd.arg("update")
            .arg("--bin-dir")
            .arg(&bin_dir)
            .arg("--no-restart")
            .args(args)
            .env("DIRA_DOWNLOAD_URL", mock.download_base())
            .env("DIRA_TARGET", TARGET)
            .env_remove("CI")
            .env_remove("DIRA_DISABLE_AUTOUPDATE")
            // What the other tests set to stand in for an installed binary.
            .env_remove("DIRA_TEST_RELEASE_KEYS");
        isolate_user_dirs(&mut cmd, tmp.path());
        let out = output_staged(&mut cmd).unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}");
        assert!(stderr.contains("development build"), "{args:?}: {stderr}");
        assert_eq!(std::fs::read(bin_dir.join("dira")).unwrap(), orig_dira);
        assert_eq!(std::fs::read(bin_dir.join("dirad")).unwrap(), orig_dirad);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn version_pin_downgrades_without_resistance() {
    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = tmp.path().join("bin");
    seed_install(&bin_dir);

    let mock = MockGitHub::start().await;
    // "Currently installed" is the real dev build (reports its own dev
    // version via --version); the requested pin is numerically far lower,
    // and there must be no guard rejecting that -- `dira update --version`
    // is documented to allow downgrades.
    publish(&mock, tmp.path(), "0.0.1");

    let out = run_update(&bin_dir, &mock, &["--version", "0.0.1"]);
    assert!(
        out.status.success(),
        "downgrade must succeed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let dira_out = std::fs::read_to_string(bin_dir.join("dira")).unwrap();
    assert!(
        dira_out.contains("0.0.1"),
        "expected the downgraded version, got: {dira_out}"
    );
}

/// The regression this exists to prevent (#101): a D-0004 dev-install
/// refusal is deterministic and permanent-by-design -- no amount of retrying
/// `dira update` fixes it -- so it must never bump the passive notice's
/// consecutive-failure counter. Before the fix, a `just install` contributor
/// who ran an ordinary (unpinned) `dira update` against their dev build got
/// the refusal *and* a bumped counter, and two such runs alone escalated the
/// notice to "N recent update attempts failed" for a condition that was
/// never going away on its own.
///
/// Triggers `Guard::DevBuild` (not the PATH-symlink `DevSymlink` guard,
/// which is simpler to stage): running the copied test binary itself out of
/// a `target/debug` ancestor trips it unconditionally, regardless of
/// `--bin-dir` -- see `replace::discover_install`. The run is deliberately
/// *not* `--version`-pinned (unlike every other test in this file), because
/// a pinned run is excluded from the counter for an unrelated reason
/// (`update::run`'s `pinned` check) and would not exercise the `Refusal`
/// marker this test is actually pinning down.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dev_build_refusal_does_not_bump_the_update_failure_counter() {
    let tmp = tempfile::tempdir().unwrap();

    let dev_dir = tmp.path().join("target").join("debug");
    std::fs::create_dir_all(&dev_dir).unwrap();
    let dira_copy = dev_dir.join("dira");
    {
        // Held across the write so no other test thread can fork while a
        // write fd to this staged executable is open (D-0021).
        let _staging = lock_staging();
        std::fs::copy(env!("CARGO_BIN_EXE_dira"), &dira_copy).unwrap();
        std::fs::set_permissions(&dira_copy, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();

    let mock = MockGitHub::start().await;
    // Ahead of any plausible running dev version, so the (unrelated)
    // downgrade guard never intervenes before the DevBuild guard is reached.
    mock.set_releases(&[("v999.0.0", &[])]);

    let home = tmp.path().join("home");
    let mut cmd = Command::new(&dira_copy);
    cmd.arg("update")
        .arg("--bin-dir")
        .arg(&bin_dir)
        .arg("--no-restart")
        .env("DIRA_API_URL", mock.api_base())
        .env("DIRA_DOWNLOAD_URL", mock.download_base())
        .env("DIRA_REPO", "test-repo")
        .env("DIRA_TARGET", TARGET)
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN");
    trust_release_key(&mut cmd);
    isolate_user_dirs(&mut cmd, &home);
    let out = output_staged(&mut cmd).expect("spawn the target/debug copy");

    assert!(
        !out.status.success(),
        "a DevBuild install must refuse: stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("development build"),
        "expected the DevBuild refusal text, got: {stderr}"
    );

    // With the Refusal marker recognised, `update::run` never calls
    // `record_update_failure`, so the update-check cache is never written at
    // all along this path (nothing else in an unpinned, non---check run
    // touches it). Before the fix this file would exist with
    // `update_failures: 1`.
    assert!(
        find_cache_file(&home).is_none(),
        "a deterministic refusal must not create or bump the update-check cache"
    );
}

/// Recursively find `update-check.json` under `home` -- the update-check
/// cache resolves via `project_dirs()` (platform-specific: e.g.
/// `Library/Caches/sh.dirahq.dira-v1` on macOS, `$XDG_CACHE_HOME/dira-v1` on
/// Linux), so this walks rather than hard-coding one shape.
fn find_cache_file(home: &Path) -> Option<std::path::PathBuf> {
    let entries = std::fs::read_dir(home).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_cache_file(&path) {
                return Some(found);
            }
        } else if path.file_name().is_some_and(|n| n == "update-check.json") {
            return Some(path);
        }
    }
    None
}
