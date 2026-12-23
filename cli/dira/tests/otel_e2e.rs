//! `dira otel` through the real binary, with no daemon running: what it writes,
//! where, and that `off` puts it back (DIRASH-0091).

mod common;

use common::{isolate_user_dirs, output_staged, output_with_stdin};
use std::path::{Path, PathBuf};
use std::process::Command;

fn dira(home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dira"));
    isolate_user_dirs(&mut cmd, home);
    // The developer's own telemetry setup is not part of the test.
    for (k, _) in std::env::vars_os() {
        let name = k.to_string_lossy();
        if name.starts_with("OTEL_") || name == "CLAUDE_CODE_ENABLE_TELEMETRY" {
            cmd.env_remove(&k);
        }
    }
    cmd.env("DIRA_CONFIG_DIR", home.join("cfg"))
        // Windows finds the profile without `HOME`.
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("DIRA_HTTP_PORT", "18999")
        .env("DIRA_BEARER", "test-bearer")
        .env(
            "DIRA_DEVICE_SECRET",
            "ERERERERERERERERERERERERERERERERERERERERERE=",
        )
        .args(args);
    cmd
}

fn run(home: &Path, args: &[&str]) -> String {
    let out = output_staged(&mut dira(home, args)).unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{args:?}: {text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    text
}

fn settings(home: &Path) -> PathBuf {
    home.join(".claude/settings.json")
}

fn write_settings(home: &Path, text: &str) {
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::write(settings(home), text).unwrap();
}

/// Everything under `home`, for "nothing changed".
fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        if e.path().is_dir() {
            out.extend(snapshot(&e.path()));
        } else {
            out.push((e.path(), std::fs::read(e.path()).unwrap()));
        }
    }
    out.sort();
    out
}

/// A collector in use, a style no formatter would pick, and keys dira must
/// leave alone.
const IN_USE: &str = r#"{
    "permissions": { "deny": ["Read(./.env)"] },
    "env": {
        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT": "https://logs.example.com/v1/logs",
        "CLAUDE_CODE_ENABLE_TELEMETRY": "1",
        "OTEL_LOGS_EXPORTER": "otlp",
        "OTEL_EXPORTER_OTLP_HEADERS": "x-key=hunter2-secret"
    },
    "model": "opus"
}
"#;

#[test]
fn on_then_off_leaves_the_settings_byte_for_byte() {
    for before in [IN_USE, "{\n  \"model\": \"opus\"\n}\n"] {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        write_settings(home, before);
        run(home, &["otel", "on"]);
        let during = std::fs::read_to_string(settings(home)).unwrap();
        assert!(
            during.contains("http://127.0.0.1:18999/v1/logs"),
            "{during}"
        );
        assert!(during.contains("otel headers"), "{during}");
        assert!(
            !during.contains("test-bearer"),
            "the bearer is not in the file"
        );
        // Twice is the same as once.
        run(home, &["otel", "on"]);
        assert_eq!(std::fs::read_to_string(settings(home)).unwrap(), during);
        run(home, &["otel", "off"]);
        assert_eq!(std::fs::read_to_string(settings(home)).unwrap(), before);
    }
}

#[test]
fn off_removes_a_settings_file_that_on_created() {
    let home = tempfile::tempdir().unwrap();
    run(home.path(), &["otel", "on"]);
    assert!(settings(home.path()).exists());
    run(home.path(), &["otel", "off"]);
    assert!(!settings(home.path()).exists());
    assert!(!home.path().join("cfg/otel-setup.json").exists());
}

#[test]
fn an_endpoint_in_use_becomes_a_reduced_target_without_its_secret_in_the_config() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    write_settings(home, IN_USE);
    let said = run(home, &["otel", "on"]);
    assert!(
        said.contains("logs.example.com") && !said.contains("hunter2"),
        "{said}"
    );
    let config = std::fs::read_to_string(home.join("cfg/config.toml")).unwrap();
    assert!(config.contains("[otel.targets.existing-logs]"), "{config}");
    assert!(
        config.contains("logs = \"https://logs.example.com/v1/logs\""),
        "{config}"
    );
    assert!(config.contains("original = false"), "{config}");
    let record = std::fs::read_to_string(home.join("cfg/otel-setup.json")).unwrap();
    let shown = run(home, &["config", "get"]);
    for text in [&config, &record, &shown] {
        assert!(!text.contains("hunter2"), "{text}");
    }
    run(home, &["otel", "off"]);
    let config = std::fs::read_to_string(home.join("cfg/config.toml")).unwrap();
    assert!(!config.contains("existing-logs"), "{config}");
    assert!(config.contains("enabled = false"), "{config}");
}

#[test]
fn print_and_a_refusal_change_nothing() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    write_settings(home, IN_USE);
    let before = snapshot(home);
    let shown = run(home, &["otel", "on", "--print"]);
    assert!(
        shown.contains("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT"),
        "{shown}"
    );
    assert!(!shown.contains("hunter2"), "{shown}");
    assert_eq!(snapshot(home), before);

    for broken in [
        "{ \"token\": \"hunter2\", ",
        "{ \"otelHeadersHelper\": \"/opt/mine.sh\" }",
    ] {
        write_settings(home, broken);
        let before = snapshot(home);
        let out = output_staged(&mut dira(home, &["otel", "on"])).unwrap();
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("hunter2"));
        assert_eq!(snapshot(home), before);
    }

    let mut named = dira(home, &["otel", "on"]);
    named.env("DIRA_INSTANCE", "dev");
    assert!(!output_staged(&mut named).unwrap().status.success());
}

#[test]
fn headers_prints_the_bearer_as_claude_code_wants_it() {
    let home = tempfile::tempdir().unwrap();
    let out = run(home.path(), &["otel", "headers"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        v,
        serde_json::json!({ "Authorization": "Bearer test-bearer" })
    );

    // With no store there is no bearer, and none is made up.
    let mut cmd = dira(home.path(), &["otel", "headers"]);
    cmd.env_remove("DIRA_BEARER");
    let out = output_staged(&mut cmd).unwrap();
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(!home.path().join("isolated.db").exists());
}

#[test]
fn a_target_is_added_and_removed_and_its_header_stays_out_of_sight() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let args = [
        "otel",
        "target",
        "add",
        "signoz",
        "--endpoint",
        "https://ingest.example.com/",
        "--headers-stdin",
        "--dira-signals",
    ];
    let out = output_with_stdin(&mut dira(home, &args), b"X-Key: hunter2\n").unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{said}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!said.contains("hunter2"), "{said}");
    let config = std::fs::read_to_string(home.join("cfg/config.toml")).unwrap();
    assert!(config.contains("headers = [\"x-key\"]"), "{config}");
    assert!(
        config.contains("https://ingest.example.com/v1/metrics"),
        "{config}"
    );
    assert!(
        !config.contains("traces") && !config.contains("hunter2"),
        "{config}"
    );
    run(home, &["otel", "target", "remove", "signoz"]);
    let config = std::fs::read_to_string(home.join("cfg/config.toml")).unwrap();
    assert!(!config.contains("signoz"), "{config}");

    for bad in [
        &["--endpoint", "http://127.0.0.1:18999"][..],
        &["--endpoint", "https://u:hunter2@example.com"],
        &["--endpoint", "https://example.com", "--signals", "traces"],
        &["--endpoint", "https://example.com", "--signals", "spans"],
    ] {
        let args = [&["otel", "target", "add", "x"], bad].concat();
        let out = output_staged(&mut dira(home, &args)).unwrap();
        assert!(!out.status.success(), "{bad:?}");
        assert!(!String::from_utf8_lossy(&out.stderr).contains("hunter2"));
    }
}

/// Correcting a key must not lose what waited for it. Removing a target does
/// forget how far it got.
#[tokio::test]
async fn a_target_added_again_goes_on_from_where_it_was() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let add = [
        "otel",
        "target",
        "add",
        "c",
        "--endpoint",
        "http://localhost:4318",
    ];
    run(home, &add);
    let store = dira_core::Store::open(&home.join("isolated.db"))
        .await
        .unwrap();
    let key = format!("{}logs", dira_core::otel::config::cursor_prefix("c"));
    store.meta_set(&key, "7").await.unwrap();
    run(home, &add);
    assert_eq!(store.meta_get(&key).await.unwrap().as_deref(), Some("7"));
    run(home, &["otel", "target", "remove", "c"]);
    assert_eq!(store.meta_get(&key).await.unwrap(), None);
}
