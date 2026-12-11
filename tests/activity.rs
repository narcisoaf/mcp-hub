//! The activity record on its own: its files, in the format other programs read.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::activity::{self as format, check_history, check_now};
use mcp_hub::activity::Activity;
use serde_json::{Value, json};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mcp-hub-activity-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn read_now(dir: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(dir.join("now.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// `now.json` once it says what `until` wants, within 6 seconds (it is written at most every 2).
async fn now_when(dir: &Path, until: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..60 {
        if let Some(now) = read_now(dir).filter(|now| until(now)) {
            return now;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("now.json never got there: {:?}", read_now(dir));
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// The copy of ARC's examples parses into the types the tests check the hub's files against.
#[test]
fn the_examples_fit() {
    let ex = format::examples();
    for now in ex["now"].as_array().unwrap() {
        check_now(now);
    }
    for line in ex["history"].as_array().unwrap() {
        check_history(line);
    }
}

#[tokio::test]
async fn calls_in_flight_and_finished() {
    // The hub's unit runs it with this umask: the files must still be readable by others.
    #[cfg(unix)]
    unsafe {
        libc::umask(0o077);
    }
    let dir = temp_dir("calls");
    let activity = Activity::open(&dir);
    activity.watch(&[]);
    let first = check_now(&read_now(&dir).expect("written at once"));
    assert_eq!(
        (first.writer.as_str(), first.state.as_str()),
        ("mcp-hub", "running")
    );
    assert_eq!(first.detail, "0 servers, 0 tools");
    assert_eq!(first.controls, ["restart"]);

    let call = activity.call(
        "edith",
        "search",
        Some("claude-code/2.1 (cli)"),
        Some("a1b2c3d4"),
    );
    let now = now_when(&dir, |now| {
        now["current"].as_array().is_some_and(|c| !c.is_empty())
    })
    .await;
    check_now(&now);
    let item = &now["current"][0];
    assert_eq!(item["kind"], "call");
    assert_eq!(item["title"], "edith__search");
    assert_eq!(item["by"], "agent:claude-code");
    assert_eq!(now["extra"]["sessionsActive"], 1);
    assert_eq!(now["extra"]["callsInFlight"], 1);
    let id = item["id"].as_str().unwrap().to_owned();

    let fields = json!({"server": "edith", "tool": "search", "session": "a1b2c3d4", "ms": 812,
                        "outcome": "ok", "text": 1840, "structured": 0, "cut": null});
    call.end(&fields, false);
    // An error, and one the agent went away from.
    let failed = activity.call("legion", "click", Some("codex/1"), None);
    failed.end(
        &json!({"ms": 3, "outcome": "rpc_error", "error": "code -32602"}),
        false,
    );
    let tool_error = activity.call("legion", "type", None, None);
    tool_error.end(&json!({"ms": 5, "outcome": "tool_error"}), false);
    let asked = activity.call("t3code", "start", None, None);
    asked.end(&json!({"ms": 9, "outcome": "input_required"}), false);
    drop(activity.call("edith", "crawl", Some("claude-code/2.1"), None));
    let cancelled = activity.call("edith", "read", None, None);
    cancelled.end(
        &json!({"ms": 50, "outcome": "failed", "error": "cancelled by the client"}),
        true,
    );

    let lines = format::history(&dir);
    let outcomes: Vec<_> = lines
        .iter()
        .map(|l| l["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(
        outcomes,
        ["ok", "error", "error", "ok", "cancelled", "cancelled"]
    );
    let ok = &lines[0];
    assert_eq!(ok["id"], id.as_str());
    assert_eq!(ok["kind"], "call");
    assert_eq!(ok["by"], "agent:claude-code");
    assert_eq!(ok["parent"], Value::Null);
    assert_eq!(ok["error"], Value::Null);
    assert_eq!(
        ok["extra"],
        json!({"server": "edith", "tool": "search", "client": "claude-code/2.1 (cli)",
               "hubOutcome": "ok", "ms": 812, "text": 1840, "structured": 0})
    );
    assert_eq!(lines[1]["error"], "code -32602");
    assert_eq!(lines[2]["error"], "tool_error");
    assert_eq!(lines[2]["by"], "agent:unknown");
    assert_eq!(lines[4]["error"], "cancelled by the client");
    // Never the session.
    let text = std::fs::read_to_string(dir.join("history.jsonl")).unwrap();
    assert!(
        !text.contains("a1b2c3d4") && !text.contains("session"),
        "{text}"
    );

    let now = now_when(&dir, |now| now["extra"]["callsLastHour"] == 6).await;
    let now_typed = check_now(&now);
    assert!(now_typed.current.is_empty());
    let last = now_typed.last.unwrap();
    assert_eq!(
        (last.outcome.as_str(), last.summary.as_deref()),
        ("cancelled", Some("edith__read, 50 ms"))
    );
    assert!(
        !std::fs::read_to_string(dir.join("now.json"))
            .unwrap()
            .contains("a1b2c3d4")
    );
    #[cfg(unix)]
    {
        assert_eq!(mode(&dir.join("now.json")), 0o644);
        assert_eq!(mode(&dir.join("history.jsonl")), 0o644);
    }
    // No temporary file left behind.
    let names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");

    // A session that says it is done no longer counts.
    activity.session_ended("a1b2c3d4");
    now_when(&dir, |now| now["extra"]["sessionsActive"] == 0).await;

    // The hub stops: off, nothing in flight, nothing wrong.
    activity.stop();
    let off = check_now(&read_now(&dir).unwrap());
    assert_eq!(
        (off.state.as_str(), off.detail.as_str()),
        ("off", "stopped")
    );
    assert!(off.controls.is_empty() && off.problems.is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn server_events() {
    let dir = temp_dir("servers");
    let activity = Activity::open(&dir);
    activity.event(
        "connect",
        &json!({"server": "edith", "pid": 42, "ms": 300, "protocol": "2025-11-25"}),
    );
    activity.event("tools", &json!({"server": "edith", "tools": 5}));
    activity.event(
        "stop",
        &json!({"server": "edith", "why": "exited", "upSeconds": 60}),
    );
    activity.event(
        "fail",
        &json!({"server": "gone", "error": "nothing listens on 127.0.0.1:9", "retrySeconds": 5}),
    );
    activity.event(
        "connect",
        &json!({"server": "legion", "agent": "123.456.abcdef", "ms": 10}),
    );
    activity.event("call", &json!({"server": "x"}));
    let lines = format::history(&dir);
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert!(
        lines
            .iter()
            .all(|l| l["kind"] == "server" && l["by"] == "hub")
    );
    let outcomes: Vec<_> = lines
        .iter()
        .map(|l| l["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["ok", "stopped", "failed", "ok"]);
    assert_eq!(
        lines[0]["extra"],
        json!({"server": "edith", "event": "connect", "ms": 300, "pid": 42, "protocol": "2025-11-25"})
    );
    assert_eq!(lines[1]["extra"]["why"], "exited");
    assert_eq!(lines[2]["error"], "nothing listens on 127.0.0.1:9");
    assert_eq!(lines[3]["extra"]["forAgent"], true);
    let text = std::fs::read_to_string(dir.join("history.jsonl")).unwrap();
    assert!(!text.contains("abcdef"), "{text}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The hub never makes the folder, and runs on without it.
#[tokio::test]
async fn no_folder_no_files() {
    let dir = std::env::temp_dir().join(format!("mcp-hub-activity-none-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let activity = Activity::open(&dir);
    activity.watch(&[]);
    activity
        .call("a", "b", None, None)
        .end(&json!({"outcome": "ok"}), false);
    activity.stop();
    assert!(!dir.exists());
    Activity::off()
        .call("a", "b", None, None)
        .end(&json!({}), false);
}
