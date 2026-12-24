//! `dira login` through the real binary: what a script reads, what a person
//! sees, and Ctrl-C (DIRASH-0098). The protocol is tested in `src/login.rs`.

#![cfg(unix)]

mod common;

use common::{isolate_user_dirs, lock_staging, output_staged};
use dira_contract::routes;
use dira_testkit::{MockCloud, MockResp, GENERATION};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};

const SECRET: &str = "device-code-secret";

async fn cloud(states: &[&str]) -> MockCloud {
    let cloud = MockCloud::start(&[
        routes::LOGIN_START,
        routes::LOGIN_POLL,
        routes::LOGIN_FINISH,
    ])
    .await;
    cloud.push(
        routes::LOGIN_START,
        MockResp::ok(format!(
            r#"{{"deviceCode":"{SECRET}","userCode":"WDJB-MJHT","verificationUri":"{0}/device",
                "verificationUriComplete":"{0}/device?code=WDJB-MJHT","expiresIn":60,"interval":1}}"#,
            cloud.base_url()
        )),
    );
    for s in states {
        cloud.push(
            routes::LOGIN_POLL,
            MockResp::ok(format!(r#"{{"status":"{s}","challenge":"c"}}"#)),
        );
    }
    cloud.push(
        routes::LOGIN_FINISH,
        MockResp::ok(format!(
            r#"{{"deviceId":"D1","generation":"{GENERATION}"}}"#
        )),
    );
    cloud
}

/// `dira login` with a browser that only writes down what it was given.
fn login(home: &Path, cloud: &str, args: &[&str]) -> Command {
    let browser = home.join("browser.sh");
    let script = format!(
        "#!/bin/sh\necho \"$@\" >> '{}'\n",
        home.join("opened").display()
    );
    std::fs::write(&browser, script).unwrap();
    std::fs::set_permissions(
        &browser,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dira"));
    cmd.arg("login").args(args);
    isolate_user_dirs(&mut cmd, home);
    cmd.env("DIRA_CLOUD_URL", cloud)
        .env("BROWSER", &browser)
        .env_remove("SSH_CONNECTION")
        .env_remove("SSH_TTY");
    cmd
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_reads_one_object_a_line_and_never_the_secret() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let cloud = cloud(&["pending", "approved"]).await;
    let run = |args: &[&str]| {
        let out = output_staged(&mut login(home, cloud.base_url(), args)).unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(!text.contains(SECRET), "{text}");
        assert!(!String::from_utf8_lossy(&out.stderr).contains(SECRET));
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        (out.status.code(), lines)
    };
    let (code, lines) = run(&["--json"]);
    assert_eq!(code, Some(0));
    assert_eq!(lines[0]["status"], "waiting");
    assert_eq!(lines[0]["user_code"], "WDJB-MJHT");
    assert_eq!(lines[0]["browser_opened"], true);
    assert_eq!(lines[1]["status"], "linked");
    assert_eq!(lines[1]["device_id"], "D1");
    assert_eq!(lines[1]["fingerprint"], lines[0]["fingerprint"]);

    let (code, lines) = run(&["--json"]);
    assert_eq!((code, lines.len()), (Some(0), 1));
    assert_eq!(lines[0]["status"], "already_linked");

    // The browser got the page, once, as one argument.
    let opened = std::fs::read_to_string(home.join("opened")).unwrap();
    let page = format!("{}/device?code=WDJB-MJHT\n", cloud.base_url());
    assert_eq!(opened, page);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denied_login_exits_1_and_says_which_error_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let cloud = cloud(&["denied"]).await;
    let mut cmd = login(dir.path(), cloud.base_url(), &["--json", "--no-browser"]);
    let out = output_staged(&mut cmd).unwrap();
    assert_eq!(out.status.code(), Some(1));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let last: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    assert_eq!(
        (&last["status"], &last["error"]),
        (&"failed".into(), &"denied".into())
    );
    assert!(!dir.path().join("opened").exists(), "--no-browser");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_ends_the_wait_with_130() {
    let dir = tempfile::tempdir().unwrap();
    let cloud = cloud(&["pending"; 50]).await;
    let mut cmd = login(dir.path(), cloud.base_url(), &["--no-browser"]);
    let mut child = {
        let _staging = lock_staging();
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    // The page and the code are there for a person without a browser.
    let shown: Vec<String> = lines.by_ref().take(5).map(Result::unwrap).collect();
    assert!(shown.iter().any(|l| l.contains("/device?code=WDJB-MJHT")));
    assert!(shown.iter().any(|l| l.contains("code  WDJB-MJHT")));
    // SAFETY: a signal to the child this test started and has not waited for.
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    assert_eq!(child.wait().unwrap().code(), Some(130));
    let store = dira_core::Store::open(&dir.path().join("isolated.db"))
        .await
        .unwrap();
    assert_eq!(dira_core::identity::device_id(&store).await.unwrap(), None);
}
