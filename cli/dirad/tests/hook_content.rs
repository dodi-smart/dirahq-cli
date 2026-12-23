//! Nothing Claude Code says in a hook reaches this disk (D-0001, DIRASH-0083).
//!
//! The failure, subagent and compaction hooks carry error text, the agent's last
//! message, tool input and a summary of the whole conversation. Each goes
//! through the real ingress here with a sentinel in every such field, and then
//! every byte the daemon wrote is searched for it.

use dira_core::model::EventKind;
use dira_core::protocol::{Request, Response};
use dira_core::{Config, Store};
use serde_json::json;
use std::path::Path;
use std::time::Duration;

const SENTINEL: &str = "SENTINEL-content-7f3a";

fn hooks() -> Vec<serde_json::Value> {
    let common = |event: &str| {
        json!({
            "hook_event_name": event, "session_id": "s", "cwd": "/w",
            "transcript_path": "/nonexistent/s.jsonl", "permission_mode": "default",
            "prompt_id": "5b0f6a1e-0000-4000-8000-000000000000",
        })
    };
    let with = |event: &str, extra: serde_json::Value| {
        let mut p = common(event);
        p.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        p
    };
    let input = json!({
        "command": format!("cd /w/{SENTINEL} && echo {SENTINEL}"),
        "file_path": format!("/w/{SENTINEL}.rs"),
        "old_string": SENTINEL, "new_string": SENTINEL, "prompt": SENTINEL,
    });
    vec![
        with("UserPromptSubmit", json!({ "prompt": SENTINEL })),
        with(
            "PreToolUse",
            json!({ "tool_name": "Edit", "tool_input": input, "tool_use_id": "toolu_1" }),
        ),
        with(
            "PostToolUseFailure",
            json!({ "tool_name": "Edit", "tool_input": input, "tool_use_id": "toolu_1",
                    "error": SENTINEL, "is_interrupt": false, "duration_ms": 12,
                    "tool_response": SENTINEL }),
        ),
        with(
            "SubagentStart",
            json!({ "agent_id": "a1", "agent_type": SENTINEL, "prompt": SENTINEL }),
        ),
        with(
            "SubagentStop",
            json!({ "agent_id": "a1", "agent_type": SENTINEL, "stop_hook_active": false,
                    "last_assistant_message": SENTINEL }),
        ),
        with(
            "PostCompact",
            json!({ "trigger": "manual", "compact_summary": SENTINEL,
                    "custom_instructions": SENTINEL }),
        ),
        with(
            "SessionStart",
            json!({ "source": "compact", "session_title": SENTINEL }),
        ),
        with(
            "StopFailure",
            json!({ "error": "server_error", "error_details": SENTINEL,
                    "last_assistant_message": SENTINEL }),
        ),
    ]
}

/// Every file under `dir`, read whole.
fn all_bytes(dir: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        if entry.path().is_dir() {
            out.extend(all_bytes(&entry.path()));
        } else {
            out.extend(std::fs::read(entry.path()).unwrap());
        }
    }
    out
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

#[tokio::test]
async fn no_hook_content_reaches_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        db_path: dir.path().join("dira.db"),
        coalesce_seconds: 0,
        ..Config::default()
    };
    let store = Store::open(&config.db_path).await.unwrap();
    let (state, rx, _sync_rx, _knowledge_rx) = dirad::build_state(store, config).await.unwrap();
    let writer = tokio::spawn(dirad::writer::writer_with(rx, state.clone(), |_, _, _| {}));

    for payload in hooks() {
        let answer = dirad::control::dispatch(
            &state,
            Request::IngestHook {
                harness: "claude".into(),
                payload,
                observed_at: None,
            },
        )
        .await;
        assert!(matches!(answer, Response::Ok), "{answer:?}");
    }

    let mut events = Vec::new();
    for _ in 0..200 {
        events = state.store.events_since(None).await.unwrap();
        if events.len() == 7 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // They were recorded, so a clean disk below is not an empty one. The
    // finished compaction is a count and no event.
    let kinds: Vec<EventKind> = events.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        [
            EventKind::UserPrompt,
            EventKind::PreTool,
            EventKind::PostTool,
            EventKind::SubagentStart,
            EventKind::Stop,
            EventKind::SessionStart,
            EventKind::Stop,
        ]
    );
    let facts = state.store.session_facts("s").await.unwrap().unwrap();
    assert_eq!(facts.compactions, 1, "announced twice, counted once");
    assert_eq!((facts.files_touched, facts.lines_added), (1, 1));

    let disk = all_bytes(dir.path());
    assert!(contains(&disk, "subagent_start"), "the search finds rows");
    assert!(!contains(&disk, SENTINEL), "hook content reached the store");
    writer.abort();
}

/// The spool is the other place a hook can rest (DIRASH-0049).
#[test]
fn no_content_of_the_new_hooks_reaches_the_spool() {
    let dir = tempfile::tempdir().unwrap();
    for payload in hooks() {
        let event = payload["hook_event_name"].as_str().unwrap().to_string();
        // A `PreToolUse` record holds the directory the call named, by design.
        if event == "PreToolUse" {
            continue;
        }
        let (norm, _) = dira_sources::normalize_for("claude", payload).unwrap();
        let record =
            dira_sources::spool::Record::new("claude", "2026-12-23T10:00:00Z".into(), norm);
        dira_sources::spool::write(dir.path(), &record).unwrap();
        assert!(!contains(&all_bytes(dir.path()), SENTINEL), "{event}");
    }
}
