//! `dira` in front of a dira 0.x store with no daemon running (DIRASH-0080):
//! every command that needs the store says what is wrong and what to do, and
//! none of them touches the file.

mod common;
use common::isolate_user_dirs;
use dira_testkit::store_files;
use std::path::Path;
use std::process::{Command, Output};

fn dira(home: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dira"));
    cmd.args(args).current_dir(home);
    isolate_user_dirs(&mut cmd, home);
    cmd.env("DIRA_NO_UPDATE_CHECK", "1")
        .env_remove("DIRA_RUNNER_TOKEN");
    common::output_staged(&mut cmd).expect("run dira")
}

#[tokio::test]
async fn an_old_store_is_named_by_dira_and_doctor_without_a_daemon() {
    let home = tempfile::tempdir().unwrap();
    let db = home.path().join("isolated.db");
    let _killed = dira_testkit::create_old_store(&db).await;
    let before = store_files(&db);
    assert_eq!(before.len(), 3, "the store, its WAL and its index");

    for args in [
        &["status"][..],
        &["report", "--all"],
        &["sessions"],
        &["start", "--project", "acme/api"],
        &["device", "status"],
        &["nuke", "--yes"],
        &["daemon", "start"],
        &["daemon", "status"],
    ] {
        let out = dira(home.path(), args);
        let said = [out.stdout.as_slice(), out.stderr.as_slice()].concat();
        let said = String::from_utf8_lossy(&said);
        assert!(!out.status.success(), "{args:?}: {said}");
        assert!(said.contains("created by dira 0.x"), "{args:?}: {said}");
        assert!(said.contains(&db.display().to_string()), "{args:?}: {said}");
        assert!(!said.contains("dira update"), "{args:?}: {said}");
    }

    let out = dira(
        home.path(),
        &["doctor", "--json", "--check", "store.writable"],
    );
    assert_eq!(out.status.code(), Some(2), "a failed check");
    let report = String::from_utf8_lossy(&out.stdout);
    assert!(report.contains("created by dira 0.x"), "{report}");
    assert!(report.contains("dira daemon restart"), "{report}");

    assert!(store_files(&db) == before, "the store changed");
}
