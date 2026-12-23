//! `dirad` in front of a dira 0.x store (DIRASH-0080): it stays up, says why it
//! is not capturing, keeps the hooks it is given, leaves the file alone, and
//! starts by itself once the file is gone.

use dira_core::protocol::{ReportScope, Request, Response};
use dira_testkit::store_files;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn endpoint() -> PathBuf {
    let uniq = &ulid::Ulid::generate().to_string()[16..26];
    #[cfg(unix)]
    {
        std::env::temp_dir().join(format!("dr{uniq}.sock"))
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\dirad-rs-{uniq}"))
    }
}

async fn ask(sock: &Path, req: &Request) -> Option<Response> {
    let mut stream = dira_ipc::connect(sock).await.ok()?;
    dira_ipc::write_frame(&mut stream, &serde_json::to_vec(req).unwrap())
        .await
        .ok()?;
    serde_json::from_slice(&dira_ipc::read_frame(&mut stream).await.ok()?).ok()
}

/// Ask until `want` accepts the answer.
async fn wait_for(sock: &Path, req: &Request, want: impl Fn(&Response) -> bool) -> Response {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let got = ask(sock, req).await;
        if got.as_ref().is_some_and(&want) {
            return got.unwrap();
        }
        assert!(Instant::now() < deadline, "gave up; last answer: {got:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn the_daemon_waits_beside_an_old_store_and_starts_when_it_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    // A 0.15.0 daemon that was killed: copied while open, WAL and all.
    let live = dir.path().join("live");
    let data = dir.path().join("data");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _killed = dira_testkit::create_old_store(&live.join("dira.db")).await;
    for name in ["dira.db", "dira.db-wal", "dira.db-shm"] {
        std::fs::copy(live.join(name), data.join(name)).unwrap();
    }
    let db = data.join("dira.db");
    let before = store_files(&db);
    assert_eq!(before.len(), 3);

    let sock = endpoint();
    let mut daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_dirad"))
            .env("DIRA_SOCKET_PATH", &sock)
            .env("DIRA_DB_PATH", &db)
            .env("DIRA_HTTP_PORT", "0")
            .env("DIRA_CONFIG_DIR", dir.path().join("config"))
            .env("DIRA_LOG_DIR", dir.path().join("log"))
            .env("DIRA_CLOUD_URL", "http://127.0.0.1:9")
            .env("DIRA_DISABLE_AUTOUPDATE", "1")
            .env("DIRA_BEARER", "test")
            .env_remove("DIRA_RUNNER_TOKEN")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

    wait_for(&sock, &Request::Ping, |r| matches!(r, Response::Pong)).await;
    let db_text = db.display().to_string();
    match ask(&sock, &Request::DaemonInfo).await {
        Some(Response::DaemonInfo {
            storage_warning: Some(w),
            http_ingress_error: Some(_),
            ..
        }) => assert!(w.contains(&db_text) && w.contains("dira 0.x"), "{w}"),
        other => panic!("{other:?}"),
    }
    let report = Request::Report {
        scope: ReportScope::All,
    };
    match ask(&sock, &report).await {
        Some(Response::Error { message }) => assert!(message.contains(&db_text), "{message}"),
        other => panic!("{other:?}"),
    }
    // Hooks are kept for the new store, whichever shim sent them.
    for prompt in ["one", "two"] {
        let hook = Request::IngestHook {
            harness: "claude".into(),
            payload: serde_json::json!({
                "hook_event_name": "UserPromptSubmit", "session_id": prompt, "cwd": "/w",
            }),
            observed_at: None,
        };
        assert!(matches!(ask(&sock, &hook).await, Some(Response::Ok)));
    }
    // Past one recheck: still the same process, still the same bytes.
    tokio::time::sleep(Duration::from_millis(5_500)).await;
    assert!(daemon.0.try_wait().unwrap().is_none(), "it must not exit");
    assert!(store_files(&db) == before, "the old store changed");

    // The manual step. The daemon notices without being restarted.
    let aside = dir.path().join("aside");
    std::fs::create_dir_all(&aside).unwrap();
    std::fs::rename(&db, aside.join("dira.db")).unwrap();
    // Half done: starting now would put a new store under the old WAL.
    std::fs::rename(data.join("dira.db-wal"), aside.join("dira.db-wal")).unwrap();
    tokio::time::sleep(Duration::from_millis(5_500)).await;
    assert!(!db.exists(), "it started in the middle of the move");
    match ask(&sock, &report).await {
        Some(Response::Error { message }) => assert!(message.contains("-shm"), "{message}"),
        other => panic!("{other:?}"),
    }
    std::fs::rename(data.join("dira.db-shm"), aside.join("dira.db-shm")).unwrap();
    wait_for(
        &sock,
        &report,
        |r| matches!(r, Response::Report(r) if r.session_count == 2),
    )
    .await;
    assert!(
        store_files(&aside.join("dira.db")) == before,
        "the moved store changed"
    );
    assert!(dira_core::Store::check_compatible(&db).is_ok());

    assert!(matches!(
        ask(&sock, &Request::Shutdown).await,
        Some(Response::Ok)
    ));
}
