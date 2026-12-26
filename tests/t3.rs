//! A real SQLite projection and a recording T3 CLI, isolated under a disposable HOME.
use crate::dashboard::Dashboard;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

fn fixture(home: &Path, project: &Path) -> Connection {
    let dir = home.join(".t3/userdata");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("server-runtime.json"),
        json!({"version":1,"pid":std::process::id()}).to_string(),
    )
    .unwrap();
    let db = Connection::open(dir.join("statev2.sqlite")).unwrap();
    db.execute_batch(r#"
    CREATE TABLE projection_projects(project_id,workspace_root,deleted_at,archived_at);
    CREATE TABLE orchestration_v2_projection_threads(thread_id,title,project_id,created_at,updated_at,active_provider_thread_id,payload_json,archived_at,deleted_at);
    CREATE TABLE orchestration_v2_projection_provider_threads(provider_thread_id,driver,provider,status,payload_json,thread_id);
    CREATE TABLE orchestration_v2_projection_runs(run_id,thread_id,ordinal,status);
    CREATE TABLE orchestration_v2_projection_runtime_requests(thread_id,status);
    CREATE TABLE orchestration_v2_projection_messages(thread_id,created_at,payload_json);
    INSERT INTO orchestration_v2_projection_runtime_requests VALUES('thread-b','pending');
    INSERT INTO orchestration_v2_projection_runs VALUES('old','thread-a',1,'failed');
    "#).unwrap();
    db.execute(
        "INSERT INTO projection_projects VALUES(1,?,NULL,NULL)",
        [project.to_str().unwrap()],
    )
    .unwrap();
    for (key, driver, run) in [
        ("a", "claudeAgent", "running"),
        ("b", "codex", "running"),
        ("c", "acpRegistry", "completed"),
        ("d", "codex", "failed"),
    ] {
        let id = format!("thread-{key}");
        let at = "2026-01-02T00:00:00Z";
        db.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES(?,?,1,?,?,?, ?,NULL,NULL)",
            rusqlite::params![
                id,
                format!("Trial {key}"),
                at,
                at,
                key,
                json!({"modelSelection":{"model":format!("model-{key}")}}).to_string()
            ],
        )
        .unwrap();
        db.execute("INSERT INTO orchestration_v2_projection_provider_threads VALUES(?,?,'acpRegistry_grok','idle',?,'thread-'||?1)",[key,driver,&json!({"nativeThreadRef":{"nativeId":format!("native-{key}")}}).to_string()]).unwrap();
        db.execute(
            "INSERT INTO orchestration_v2_projection_runs VALUES(?,?,2,?)",
            [key, &id, run],
        )
        .unwrap();
        for (i, role) in ["user", "assistant"].iter().enumerate() {
            db.execute(
                "INSERT INTO orchestration_v2_projection_messages VALUES(?,?,?)",
                rusqlite::params![
                    id,
                    i as i64,
                    json!({"role":role,"text":format!("{role} reply {key}"),"createdAt":at})
                        .to_string()
                ],
            )
            .unwrap();
        }
    }
    let cli = home.join(".local/bin/t3");
    fs::write(&cli,r#"#!/bin/sh
set -eu
test "$#" = 6 && test "$1 $2 $3" = "thread send --base-dir" && test "$4" = "$HOME/.t3" && test "$6" = "-" || exit 12
cat > "$HOME/$5.sent"
test ! -e "$HOME/fail" || { echo private-diagnostic >&2; exit 1; }
"#).unwrap();
    fs::set_permissions(cli, fs::Permissions::from_mode(0o755)).unwrap();
    db
}

fn run(d: &Dashboard, args: &[&str]) -> String {
    let out = d.cli(args, &[]);
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn one_owner_per_thread_and_native_alias() {
    let d = Dashboard::new("t3-cli", &["claude", "codex", "grok"]);
    let db = fixture(&d.home(), &d.project());
    let registry = d.home().join(".claude/sessions");
    fs::create_dir_all(&registry).unwrap();
    let mut worker = std::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = worker.id();
    fs::write(registry.join(format!("{pid}.json")),json!({"sessionId":"native-a","pid":pid,"kind":"interactive","cwd":d.project(),"status":"busy"}).to_string()).unwrap();
    let list = || {
        run(&d, &["ls", "--json", "--dir", "."])
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    assert!(run(&d, &["ls", "--dir", "."]).contains("[T3] Trial a (model-a)"));
    db.execute_batch(r#"INSERT INTO orchestration_v2_projection_provider_threads VALUES('prior','codex','codex','idle','{"nativeThreadRef":{"nativeId":"before-handoff"}}','thread-a')"#).unwrap();
    let rows = list();
    assert_eq!(rows.len(), 4, "{rows:?}");
    for (key, harness, status) in [
        ("a", "claude", "active"),
        ("b", "codex", "blocked"),
        ("c", "grok", "idle"),
        ("d", "codex", "failed"),
    ] {
        let id = format!("thread-{key}");
        let row = rows.iter().find(|r| r["id"] == id).unwrap();
        let s = &row["session"];
        assert_eq!(row["status"], status);
        assert_eq!(s["kind"], "t3");
        assert_eq!(s["harness"], harness);
        assert_eq!(s["title"], format!("Trial {key}"));
        assert_eq!(s["model"], format!("model-{key}"));
        assert_eq!(s["cwd"], json!(d.project()));
        assert_eq!(s["native_id"], format!("native-{key}"));
        assert!(s["pid"].is_null());
        let show: Value = serde_json::from_str(&run(&d, &["show", &id, "--json"])).unwrap();
        for (i, role) in ["user", "assistant"].iter().enumerate() {
            assert_eq!(show["messages"][i]["role"], *role);
            assert_eq!(show["messages"][i]["text"], format!("{role} reply {key}"));
        }
        run(&d, &["send", &id, "a note\nline two"]);
        assert!(
            fs::read_to_string(d.home().join(format!("{id}.sent")))
                .unwrap()
                .contains("a note\nline two")
        );
    }
    assert!(run(&d, &["show", "native-c", "--tail", "1"]).contains("assistant reply c"));
    assert_eq!(run(&d, &["wait", "thread-b"]), "thread-b\tblocked\n");
    for args in [
        vec!["stop", "thread-a"],
        vec!["stop", "--force", "native-a"],
        vec!["rm", "thread-c"],
        vec!["resume", "before-handoff"],
        vec!["rename", "thread-a", "new"],
        vec!["compact", "thread-b"],
        vec!["resume", "thread-c"],
        vec!["fork", "thread-a"],
        vec!["btw", "thread-a", "why"],
    ] {
        let out = d.cli(&args, &[]);
        assert!(
            !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("T3 Code"),
            "{args:?}: {out:?}"
        );
    }
    fs::write(d.home().join("fail"), "").unwrap();
    let out = d.cli(&["send", "thread-a", "hello"], &[]);
    assert!(
        !out.status.success()
            && !String::from_utf8_lossy(&out.stderr).contains("private-diagnostic")
    );
    db.execute_batch(r#"UPDATE orchestration_v2_projection_threads SET archived_at='now' WHERE thread_id='thread-a';
    UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$.settledAt','now') WHERE thread_id='thread-c';
    UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$.snoozedUntil','2099-01-01') WHERE thread_id='thread-d';"#).unwrap();
    let left = list();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0]["id"], "thread-b");
    let runtime = d.home().join(".t3/userdata/server-runtime.json");
    let original = fs::read(&runtime).unwrap();
    fs::write(&runtime, r#"{"version":1,"pid":0}"#).unwrap();
    assert_eq!(list()[0]["id"], "native-a");
    fs::write(&runtime, original).unwrap();
    db.execute_batch("DROP TABLE orchestration_v2_projection_runs")
        .unwrap();
    assert_eq!(list()[0]["id"], "native-a");
    fs::remove_file(registry.join(format!("{pid}.json"))).unwrap();
    assert!(worker.wait().unwrap().success());
}

#[test]
fn dashboard_watches_t3_without_joining_a_native_client() {
    let mut d = Dashboard::new("t3-dashboard", &["grok"]);
    fixture(&d.home(), &d.project());
    d.start();
    d.wait_text("[T3] Trial c");
    d.select_down("Trial c");
    d.burst("watch", b"\r");
    d.wait_text("assistant reply c");
    d.quit();
}

#[cfg(target_os = "macos")]
#[test]
fn folder_lists_pidless_claude() {
    let mut f = crate::folder_common::Folder::new();
    fixture(f.home(), &f.work);
    f.start_serve();
    f.pass();
    let ps = f.read("ps").unwrap();
    let line = ps.lines().find(|l| l.contains("[T3] Trial a")).unwrap();
    assert!(
        line.contains("working")
            && line.contains("claude")
            && line.contains("model-a")
            && line.contains(f.work.to_str().unwrap()),
        "{ps}"
    );
    assert!(!ps.contains("Trial b"));
    let n = line.split_whitespace().next().unwrap();
    assert!(
        f.read(&format!("{n}/log"))
            .unwrap()
            .contains("cones show thread-a")
    );
    let sent = f.cones(&["folder", "send", n, "from folder"]);
    assert!(sent.status.success(), "{sent:?}");
    assert!(
        fs::read_to_string(f.home().join("thread-a.sent"))
            .unwrap()
            .contains("from folder")
    );
}

#[test]
fn custom_home_worktree_and_disabled_provider() {
    let d = Dashboard::new("t3-home", &["codex"]);
    let db = fixture(&d.home(), &d.project());
    db.execute("UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$.worktreePath',?) WHERE thread_id='thread-b'",[d.path("elsewhere").to_str().unwrap()]).unwrap();
    drop(db);
    fs::rename(d.home().join(".t3"), d.path("alternate")).unwrap();
    assert!(run(&d, &["ls", "--json"]).is_empty());
    let alt = d.path("alternate");
    let out = d.cli(&["ls", "--json"], &[("T3CODE_HOME", alt.to_str().unwrap())]);
    assert!(out.status.success(), "{out:?}");
    let rows: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r["session"]["harness"] == "codex"));
    assert!(
        rows.iter()
            .any(|r| r["id"] == "thread-b" && r["session"]["cwd"] == json!(d.path("elsewhere")))
    );
}
