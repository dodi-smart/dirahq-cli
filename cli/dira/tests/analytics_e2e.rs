//! What `dira` tells the daemon to count, with the real binary in a real
//! terminal (DIRASH-0097). The daemon's half is tested in `dirad`.

// `script` gives the terminal, and its options differ on every other system.
#![cfg(target_os = "linux")]

mod common;

use common::{fake_daemon, isolate_user_dirs, output_staged};
use dira_core::protocol::Request;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

const NOTICE: &str = "It is\r\nanonymous";

/// `dira <args>` under `home`, in a terminal or not, as a build that counts.
fn dira(home: &Path, terminal: bool, env: &[(&str, &str)], args: &str) -> String {
    let line = format!("{} {args}", env!("CARGO_BIN_EXE_dira"));
    let mut cmd = if terminal {
        let mut cmd = Command::new("script");
        cmd.args(["-qec", &line, "/dev/null"]);
        cmd
    } else {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &line]);
        cmd
    };
    isolate_user_dirs(&mut cmd, home);
    cmd.env("DIRA_CONFIG_DIR", home.join("cfg"))
        .env("DIRA_TEST_ANALYTICS", "3600");
    for k in [
        "CI",
        "GITHUB_ACTIONS",
        "DIRA_HEADLESS",
        "DIRA_RUNTIME",
        "CLAUDE_CODE_REMOTE",
        "DO_NOT_TRACK",
        "DIRA_TELEMETRY_ENABLED",
    ] {
        cmd.env_remove(k);
    }
    cmd.envs(env.iter().copied());
    let out = output_staged(&mut cmd).unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

type Asked = Arc<Mutex<Vec<Request>>>;

/// What was asked about analytics since the last call: `count:<event>` or `forget`.
fn heard(asked: &Asked) -> Vec<String> {
    asked
        .lock()
        .unwrap()
        .drain(..)
        .filter_map(|r| match r {
            Request::Analytics { event } => {
                Some(format!("count:{}", serde_json::to_string(&event).unwrap()))
            }
            Request::AnalyticsForget => Some("forget".into()),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_counts_only_after_the_notice_was_shown_once() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let asked = fake_daemon(home);

    // Nobody is there to read a notice, so nothing is shown and nothing counts.
    assert!(!dira(home, false, &[], "config path").contains("anonymous"));
    assert!(heard(&asked).is_empty());

    let first = dira(home, true, &[], "config path");
    assert!(first.contains(NOTICE), "{first}");
    assert!(heard(&asked).is_empty(), "the one that told is not counted");

    let second = dira(home, true, &[], "config path");
    assert!(!second.contains("anonymous"), "told once: {second}");
    let got = heard(&asked);
    assert_eq!(got.len(), 1, "{got:?}");
    let event: serde_json::Value =
        serde_json::from_str(got[0].strip_prefix("count:").unwrap()).unwrap();
    assert_eq!(event["command"], "config");
    assert_eq!(event["outcome"], "ok");

    // A failure counts as one, without what was typed or what went wrong.
    dira(home, true, &[], "config set no-such-key hunter2");
    let got = heard(&asked);
    assert!(got[0].contains(r#""outcome":"failed""#), "{got:?}");
    assert!(!got[0].contains("no-such-key") && !got[0].contains("hunter2"));

    // Not a person: no terminal, a hook, and a plan that changes nothing.
    dira(home, false, &[], "config path");
    dira(home, true, &[], "hook claude </dev/null");
    dira(home, true, &[], "onboard --print");
    dira(home, true, &[], "completions bash >/dev/null");
    assert_eq!(heard(&asked), Vec::<String>::new());
}

/// Each way out: before the notice nothing at all happens, and after it nothing
/// is counted and the daemon is told to forget what it holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_opt_out_counts_nothing_and_forgets_the_queue() {
    for (name, env) in [
        ("DO_NOT_TRACK", ("DO_NOT_TRACK", "1")),
        ("the variable", ("DIRA_TELEMETRY_ENABLED", "0")),
        (
            "config, from the environment",
            ("DIRA_ANALYTICS__ENABLED", "false"),
        ),
        ("CI", ("CI", "true")),
        ("a headless run", ("DIRA_HEADLESS", "1")),
        ("a cloud agent", ("CLAUDE_CODE_REMOTE", "true")),
        ("a development build", ("DIRA_TEST_ANALYTICS", "")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let asked = fake_daemon(home);
        let out = dira(home, true, &[env], "config path");
        assert!(!out.contains("anonymous"), "{name}: {out}");
        assert!(heard(&asked).is_empty(), "{name}");
        assert!(!home.join("analytics-told").exists(), "{name}");

        dira(home, true, &[], "config path");
        dira(home, true, &[env], "config path");
        assert_eq!(heard(&asked), ["forget"], "{name}");
    }
}

/// `dira config set` is itself the opt-out: that very command is not counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_it_off_in_the_config_takes_effect_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let asked = fake_daemon(home);
    dira(home, true, &[], "config path");
    dira(home, true, &[], "config set analytics.enabled off");
    assert_eq!(heard(&asked), ["forget"]);
    assert!(dira(home, false, &[], "config get analytics.enabled").contains("off"));
    heard(&asked);
    dira(home, true, &[], "version");
    assert_eq!(heard(&asked), ["forget"]);
}
