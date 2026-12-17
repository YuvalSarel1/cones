//! OpenCode session controls through the real dashboard and shipped reporter.
//!
//! A `cones launch` starts a disposable OpenCode 2 client with the reporter's native API.
//! `ctrl+q` drives the same controls as the CLI. The fixture's log is the artifact: notes,
//! side-question calls, compaction and the interrupt before the host's stop. No model is called.
use crate::dashboard::*;
use serde_json::Value;
use std::{
    fs,
    process::Command,
    time::{Duration, Instant},
};

fn hosted(d: &Dashboard) -> Vec<Value> {
    fs::read_dir(d.path("state/terminals"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .map(|e| serde_json::from_str(&fs::read_to_string(e.path()).unwrap()).unwrap())
        .collect()
}

fn log(d: &Dashboard, pid: u32) -> Vec<Value> {
    fs::read_to_string(d.home().join(format!("reporter-fixture/{pid}.jsonl")))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn launch(d: &mut Dashboard, mode: &str) -> u32 {
    let out = d.cli(
        &[
            "launch",
            "--dir",
            d.project().to_str().unwrap(),
            "--harness",
            "opencode",
            "a task",
        ],
        &[("FAKE_REPORTER", mode)],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let records = hosted(d);
        if let Some(pid) = records.first().and_then(|r| r["session"]["pid"].as_u64())
            && !log(d, pid as u32).is_empty()
        {
            let db = d.home().join(".local/share/opencode/opencode.db");
            fs::create_dir_all(db.parent().unwrap()).unwrap();
            let sql = Command::new("sqlite3")
                .arg(&db)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            use std::io::Write;
            let mut child = sql;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(include_bytes!("../assets/harnesses/fixtures/opencode.sql"))
                .unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Command::new("sqlite3")
                .arg(&db)
                .arg(format!(
                    "UPDATE session SET directory = '{}' WHERE id = 'ses_fixture';",
                    d.project().canonicalize().unwrap().display()
                ))
                .status()
                .unwrap()
                .success()
                .then_some(())
                .expect("the native conversation belongs to the dashboard folder");
            return pid as u32;
        }
        assert!(
            Instant::now() < deadline,
            "the OpenCode fixture did not start"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn select(d: &mut Dashboard, title: &str) {
    // The title is the reporter's, so the row has its native identity once it shows.
    d.wait_text(&format!("└─ {title}"));
    for _ in 0..5 {
        if d.screen()
            .lines()
            .any(|l| l.starts_with("▌ ") && l.contains(title))
        {
            return;
        }
        d.press("down", b"\x1b[B");
    }
    panic!("{title} was not selected:\n{}", d.screen());
}

/// The selected OpenCode receives a note through `ctrl+q`, compacts through the same menu,
/// and stop interrupts before the hosted client exits.
#[test]
fn opencode_dashboard_sends_compacts_and_interrupts_before_stopping() {
    let mut d = Dashboard::new("opencode_controls", &["opencode"]);
    d.install("opencode", "fake_reporter_client.mjs");
    let project = d.project().canonicalize().unwrap();
    d.open_folders(&[project]);
    d.start();
    let pid = launch(&mut d, "opencode2");
    select(&mut d, "fixture");
    d.press("ctrl+q", b"\x11");
    let screen = d.wait_text("session actions");
    // A client no viewer has opened is known by its pid alone, so it has no conversation a
    // side question could fork; notes and compaction go through its host's reporter.
    assert!(
        screen.contains("send a note")
            && !screen.contains("ask a side question")
            && screen.contains("compact the conversation"),
        "{screen}"
    );
    d.capture("session-actions");
    d.press("enter", b"\r");
    d.typed("continue the fixture");
    d.press("enter", b"\r");
    wait_until("the dashboard note", || {
        log(&d, pid).iter().any(|v| {
            v["text"]
                .as_str()
                .is_some_and(|t| t == "continue the fixture")
        })
    });
    d.capture("note-sent");

    d.press("ctrl+q", b"\x11");
    d.press("down", b"\x1b[B");
    d.wait_text("› compact the conversation");
    d.press("enter", b"\r");
    d.wait_text(&format!("compacted opencode-{pid}"));
    let records = log(&d, pid);
    assert!(
        records
            .iter()
            .any(|v| v["compact"]["sessionID"].is_string()),
        "{records:?}"
    );
    assert!(
        records.iter().any(|v| v["compaction"] == "ended"),
        "{records:?}"
    );
    d.capture("compacted");

    d.press("ctrl+x", b"\x18");
    d.press("ctrl+x", b"\x18");
    wait_until("interrupt and host stop", || {
        log(&d, pid)
            .iter()
            .any(|v| v["interrupt"]["sessionID"].is_string())
            && hosted(&d).is_empty()
    });
    let records = log(&d, pid);
    let interrupt = records
        .iter()
        .position(|v| v["interrupt"]["sessionID"].is_string())
        .unwrap();
    assert!(interrupt > 0, "{records:?}");
    assert_ne!(
        unsafe { libc::kill(pid as i32, 0) },
        0,
        "the client remained after its interrupt"
    );
    d.capture("interrupted-and-stopped");
    d.keep("state/launches.jsonl");
    d.keep(&format!("home/reporter-fixture/{pid}.jsonl"));
    d.quit();
}

/// A side question is read-only: its answer opens in the dashboard and the original session
/// is never prompted. A failed native call is reported, not shown as completed.
#[test]
fn opencode_dashboard_btw_is_read_only_and_native_errors_are_visible() {
    let mut d = Dashboard::new("opencode_btw", &["opencode"]);
    d.install("opencode", "fake_reporter_client.mjs");
    let project = d.project().canonicalize().unwrap();
    d.open_folders(&[project]);
    d.start();
    let pid = launch(&mut d, "opencode2");
    d.press("ctrl+h", b"\x08");
    d.wait_text("history · read only");
    for _ in 0..4 {
        if d.screen()
            .lines()
            .any(|l| l.starts_with("▌ ") && l.contains("Named OpenCode"))
        {
            break;
        }
        d.press("down", b"\x1b[B");
    }
    assert!(
        d.screen()
            .lines()
            .any(|l| l.starts_with("▌ ") && l.contains("Named OpenCode")),
        "named native history row not selected:\n{}",
        d.screen()
    );
    d.press("ctrl+q", b"\x11");
    d.press("down", b"\x1b[B");
    d.press("enter", b"\r");
    d.typed("which test is missing?");
    d.press("enter", b"\r");
    d.wait_text("opencode answers 'which test is missing?'");
    d.capture("side-answer");
    let calls = fs::read_to_string(d.home().join("calls.jsonl")).unwrap();
    let calls: Vec<Value> = calls
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let asked = calls
        .iter()
        .find(|c| {
            c["args"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a == "which test is missing?")
        })
        .expect("the side question ran headless");
    let args: Vec<_> = asked["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert_eq!(
        &args[..7],
        [
            "run",
            "--session",
            "ses_fixture",
            "--fork",
            "--agent",
            "plan",
            "--format"
        ]
    );
    assert!(
        calls
            .iter()
            .any(|c| c["args"] == serde_json::json!(["session", "delete", "ses_fork1"])),
        "the fork was deleted: {calls:?}"
    );
    let records = log(&d, pid);
    assert!(
        !records
            .iter()
            .any(|v| v["text"].as_str().is_some_and(|t| t.contains("which test"))),
        "a side question must not become a session prompt: {records:?}"
    );
    // The answer stays on its row: leaving the preview and coming back shows it again.
    d.press("esc", b"\x1b");
    d.press("down", b"\x1b[B");
    d.press("up", b"\x1b[A");
    d.wait_text("opencode answers 'which test is missing?'");
    d.capture("side-answer-kept");
    // A conversation whose folder is gone says why, and no fork runs.
    for _ in 0..4 {
        if d.screen()
            .lines()
            .any(|l| l.starts_with("▌ ") && l.contains("Archived conversation"))
        {
            break;
        }
        d.press("down", b"\x1b[B");
    }
    d.press("ctrl+q", b"\x11");
    d.press("enter", b"\r");
    d.typed("anything?");
    d.press("enter", b"\r");
    let screen = d.wait_text("side question failed");
    assert!(screen.contains("the session folder no"), "{screen}");
    let calls = fs::read_to_string(d.home().join("calls.jsonl")).unwrap();
    assert!(!calls.contains("anything?"), "{calls}");
    d.quit();
}

/// The CLI and dashboard use the same stop operation, including a native failure leaving the
/// client alive. The fixture's response records both cases, not only the happy path.
#[test]
fn opencode_stop_failure_keeps_the_client_and_does_not_remove_history() {
    let mut d = Dashboard::new("opencode_stop_refusal", &["opencode"]);
    d.install("opencode", "fake_reporter_client.mjs");
    let project = d.project().canonicalize().unwrap();
    d.open_folders(&[project]);
    d.start();
    let pid = launch(&mut d, "interrupt-refuses");
    let id = hosted(&d)[0]["session"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let out = d.cli(&["stop", "--force", &id], &[]);
    assert!(
        !out.status.success(),
        "a failed interrupt was reported as stopped"
    );
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("interrupt refused"), "{error}");
    assert_eq!(
        unsafe { libc::kill(pid as i32, 0) },
        0,
        "the failed stop killed the client"
    );
    assert_eq!(hosted(&d).len(), 1);
    // The dashboard's confirmed stop is the same operation and fails the same way.
    select(&mut d, "fixture");
    d.press("ctrl+x", b"\x18");
    d.press("ctrl+x", b"\x18");
    d.wait_text("opencode refused the interrupt");
    assert_eq!(
        unsafe { libc::kill(pid as i32, 0) },
        0,
        "the dashboard's failed stop killed the client"
    );
    assert_eq!(hosted(&d).len(), 1);
    d.capture("interrupt-refused");
    d.quit();
}
