//! A real SQLite projection and a recording T3 CLI, isolated under a disposable HOME.
use crate::dashboard::Dashboard;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

pub(crate) fn fixture(home: &Path, project: &Path) -> Connection {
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
test "$#" = 7 && test "$1 $2 $3" = "thread send --base-dir" && test "$4" = "$HOME/.t3" && test "$5" = "--json" && test "$7" = "-" || exit 12
cat > "$HOME/$6.sent"
test ! -e "$HOME/fail" || { echo private-diagnostic >&2; exit 1; }
printf '{"threadId":"%s","runId":"queued"}' "$6"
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

pub(crate) fn streaming(db: &Connection) {
    db.execute_batch(r#"
    CREATE TABLE orchestration_v2_projection_turn_items(thread_id TEXT,run_id TEXT,ordinal INTEGER,type TEXT,status TEXT,payload_json TEXT);
    CREATE INDEX item_order ON orchestration_v2_projection_turn_items(thread_id,ordinal);
    INSERT INTO orchestration_v2_projection_turn_items VALUES
    ('thread-c','c',1,'user_message','completed','{"text":"first prompt"}'),
    ('thread-c','c',2,'command_execution','running','{"input":"echo visible"}'),
    ('thread-a','a',1,'user_message','completed','{"text":"earlier note"}'),
    ('thread-a','a',2,'dynamic_tool','running','{"toolName":"Read","input":{"path":"README.md"}}');
    UPDATE orchestration_v2_projection_runs SET status='running' WHERE run_id='c';
    "#).unwrap();
}

#[test]
fn dashboard_watches_t3_without_joining_a_native_client() {
    let mut d = Dashboard::new("t3-dashboard", &["grok"]);
    let db = fixture(&d.home(), &d.project());
    streaming(&db);
    d.start();
    d.wait_text("[T3] Trial c");
    d.select_down("Trial c");
    d.burst("watch", b"\r");
    d.wait_text("echo visible");
    d.wait_text("running");
    db.execute_batch(r#"UPDATE orchestration_v2_projection_turn_items SET status='completed' WHERE thread_id='thread-c';
    INSERT INTO orchestration_v2_projection_turn_items VALUES
    ('thread-c','c',3,'reasoning','completed','{"text":"hidden"}'),
    ('thread-c','c',4,'assistant_message','running','{"text":"partial reply"}');"#).unwrap();
    d.wait_text("partial reply");
    d.wait_text("completed");
    db.execute_batch(r#"UPDATE orchestration_v2_projection_turn_items SET status='completed',payload_json='{"text":"partial reply finished"}' WHERE ordinal=4;"#).unwrap();
    d.wait_text("partial reply finished");
    let show = run(&d, &["show", "thread-c", "--json"]);
    let doc: Value = serde_json::from_str(&show).unwrap();
    let messages = doc["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["text"], "first prompt");
    assert_eq!(
        messages[1]["tools"][0],
        json!({"name":"command [completed]","input":"echo visible"})
    );
    assert_eq!(messages[2]["text"], "partial reply finished");
    d.quit();
}

#[cfg(target_os = "macos")]
#[test]
fn folder_lists_pidless_claude() {
    let mut f = crate::folder_common::Folder::new();
    let db = fixture(f.home(), &f.work);
    streaming(&db);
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
    use std::os::unix::fs::MetadataExt;
    let log = f.agents().join(n).join("log");
    let ino = log.metadata().unwrap().ino();
    let before = fs::read_to_string(&log).unwrap();
    assert!(before.contains("Read [running]") && before.contains("README.md"));
    assert!(
        f.read(&format!("{n}/result"))
            .unwrap()
            .starts_with("working")
    );
    let sent = f.cones(&["folder", "send", n, "from folder"]);
    assert!(sent.status.success(), "{sent:?}");
    assert!(
        fs::read_to_string(f.home().join("thread-a.sent"))
            .unwrap()
            .contains("from folder")
    );
    db.execute_batch(r#"UPDATE orchestration_v2_projection_turn_items SET status='completed' WHERE thread_id='thread-a';
    UPDATE orchestration_v2_projection_runs SET status='completed' WHERE run_id='a';
    INSERT INTO orchestration_v2_projection_runs VALUES('queued','thread-a',3,'queued');
    INSERT INTO orchestration_v2_projection_turn_items VALUES
    ('thread-a','a',3,'assistant_message','completed','{"text":"older answer"}'),
    ('thread-a','queued',4,'assistant_message','running','{"text":"note ans"}');"#).unwrap();
    f.pass();
    let partial = fs::read_to_string(&log).unwrap();
    assert!(partial.ends_with("note ans"), "{partial}");
    assert!(
        f.read(&format!("{n}/result"))
            .unwrap()
            .starts_with("working")
    );
    let waiting = f.home().join("waiting");
    let waiter = f
        .command(&["folder", "wait", "-t", "10", n])
        .env("CONES_TEST_WAITING", &waiting)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    crate::folder_common::wait_until("wait selected the queued note", || waiting.exists());
    db.execute_batch(r#"UPDATE orchestration_v2_projection_runs SET status='completed' WHERE run_id='queued';
    INSERT INTO orchestration_v2_projection_runs VALUES('later','thread-a',4,'completed');
    UPDATE orchestration_v2_projection_turn_items SET status='completed',payload_json='{"text":"note answer"}' WHERE run_id='queued';
    INSERT INTO orchestration_v2_projection_turn_items VALUES
    ('thread-a','later',5,'assistant_message','completed','{"text":"newer answer"}');"#).unwrap();
    f.pass();
    let after = fs::read_to_string(&log).unwrap();
    assert_eq!(log.metadata().unwrap().ino(), ino);
    assert!(
        partial.starts_with(&before)
            && after.starts_with(&partial)
            && after.matches("note answer").count() == 1
            && after.contains("Read [completed]")
            && after.ends_with("newer answer\n"),
        "{after}"
    );
    assert_eq!(f.read(&format!("{n}/result")).unwrap(), "newer answer\n");
    let wait = waiter.wait_with_output().unwrap();
    assert!(wait.status.success(), "{wait:?}");
    assert_eq!(
        String::from_utf8(wait.stdout).unwrap().trim(),
        "note answer"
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

#[test]
fn caller_and_native_ids_follow_the_listed_thread() {
    let d = Dashboard::new("t3-caller", &["claude", "codex", "grok"]);
    d.install("claude", "fake_claude_fleet.py");
    let db = fixture(&d.home(), &d.project());
    let daemon = d.home().join(".codex/app-server-daemon");
    fs::create_dir_all(&daemon).unwrap();
    fs::write(
        daemon.join("app-server.pid"),
        json!({"pid":std::process::id()}).to_string(),
    )
    .unwrap();
    let cli = d.home().join(".local/bin/codex");
    fs::write(
        &cli,
        r#"#!/bin/sh
echo '{"socketPath":"/tmp/fixture.sock","cliVersion":"0.162.1"}'
"#,
    )
    .unwrap();
    fs::set_permissions(cli, fs::Permissions::from_mode(0o755)).unwrap();
    let claude = [("CLAUDE_CODE_SESSION_ID", "native-a")];
    let codex = [("CODEX_THREAD_ID", "native-b")];
    let as_agent = |args: &[&str], env: &[(&str, &str)]| {
        let out = d.cli(args, env);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    for (env, id, child) in [
        (&claude, "thread-a", "codex"),
        (&codex, "thread-b", "claude"),
    ] {
        let launch = as_agent(
            &[
                "launch",
                "--dir",
                ".",
                "--harness",
                child,
                "--parent",
                "self",
                "--print-command",
                "hi",
            ],
            env,
        );
        assert!(launch.contains(child) && launch.contains("hi"), "{launch}");
        assert!(as_agent(&["coordinator", "tick"], env).starts_with(&format!("self={id} ")));
    }
    as_agent(&["adopt", "native-b"], &claude);
    let row = |id: &str| {
        run(&d, &["ls", "--json"])
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .find(|r| r["id"] == id)
            .unwrap()["session"]
            .clone()
    };
    assert_eq!(row("thread-b")["launched_by"], "thread-a");
    // A placement saved by an older cones still applies when the T3 row takes over.
    let mut places = cones::places::Places::load(&d.path("state"));
    places.set(
        "native-b",
        cones::places::Place::parse("# earlier").unwrap(),
        |_| None,
    );
    places.save(&d.path("state")).unwrap();
    assert_eq!(run(&d, &["place", "thread-b"]).trim(), "# earlier");
    run(&d, &["place", "native-b", "set", "# review"]);
    assert_eq!(run(&d, &["place", "thread-b"]).trim(), "# review");
    assert_eq!(run(&d, &["wait", "native-b"]), "native-b\tblocked\n");
    as_agent(&["send", "native-c", "hello"], &codex);
    let sent = || fs::read_to_string(d.home().join("thread-c.sent")).unwrap();
    assert!(
        sent().contains("codex session thread-b") && sent().contains("cones send thread-b "),
        "{}",
        sent()
    );
    assert!(as_agent(&["coordinator", "claim"], &claude).contains("session=thread-a"));
    assert_eq!(row("thread-a")["coordinator"], true);
    assert!(!d.cli(&["comms", "mail"], &codex).status.success());
    assert!(!d.cli(&["coordinator", "claim"], &codex).status.success());
    as_agent(&["comms", "mail"], &claude);
    as_agent(&["comms", "send", "native-c", "check"], &claude);
    assert!(
        sent().contains("[coordinator, not the owner]") && sent().contains("send thread-a "),
        "{}",
        sent()
    );
    assert!(
        as_agent(
            &["comms", "wait", "--id", "native-b", "--timeout", "5"],
            &claude
        )
        .contains("thread-b\tblocked")
    );
    as_agent(&["coordinator", "claim", "--release"], &claude);
    db.execute_batch(r#"
        INSERT INTO orchestration_v2_projection_provider_threads VALUES
        ('replacement','claudeAgent','claudeAgent','idle','{"nativeThreadRef":{"nativeId":"changed"}}','thread-b');
        UPDATE orchestration_v2_projection_threads SET active_provider_thread_id='replacement' WHERE thread_id='thread-b'
    "#).unwrap();
    run(&d, &["send", "native-b", "after handoff"]);
    assert!(
        fs::read_to_string(d.home().join("thread-b.sent"))
            .unwrap()
            .contains("after handoff")
    );
    assert_eq!(run(&d, &["wait", "native-b"]), "native-b\tblocked\n");
    assert!(as_agent(&["coordinator", "tick"], &codex).starts_with("self=- "));
    assert_eq!(row("thread-b")["launched_by"], "thread-a");
    assert_eq!(row("thread-b")["harness"], "claude");
    assert_eq!(run(&d, &["place", "changed"]).trim(), "# review");
    run(&d, &["adopt", "changed", "--remove"]);
    assert!(row("thread-b")["launched_by"].is_null());
}

#[cfg(target_os = "macos")]
#[test]
fn folder_sender_is_the_worker_or_unique_app_server_thread() {
    use cones::folder::{Sender, notes};
    let mut f = crate::folder_common::Folder::new();
    fixture(f.home(), &f.work);
    let jobs = f.home().join("jobs.yaml");
    fs::write(
        &jobs,
        fs::read_to_string(&jobs)
            .unwrap()
            .replace("codex_enabled: false", "codex_enabled: true"),
    )
    .unwrap();
    let registry = f.claude().join("sessions");
    fs::create_dir_all(&registry).unwrap();
    let pid = std::process::id();
    let file = registry.join(format!("{pid}.json"));
    fs::write(
        &file,
        json!({"sessionId":"native-a","pid":pid,"kind":"interactive","cwd":f.work,"status":"busy"})
            .to_string(),
    )
    .unwrap();
    f.start_serve();
    let out = f
        .command(&["folder", "send", "native-b", "hello"])
        .env("CODEX_THREAD_ID", "native-b")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let posted = notes(&f.state(), "thread-b").unwrap();
    assert!(
        matches!(&posted[0].from, Sender::Agent{session_id,harness,..} if session_id=="thread-a"&&harness=="claude"),
        "{posted:?}"
    );
    fs::remove_file(file).unwrap();
    let locks = f.home().join(".codex/thread-writer-locks");
    fs::create_dir_all(&locks).unwrap();
    for name in ["native-b", "native-d"] {
        fs::write(locks.join(format!("{name}.lock")), "").unwrap();
    }
    // The test process is the fixture's T3 server. Its child holds Codex writer
    // locks open while the command runs beneath it.
    let send = |extra: &str| {
        std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                r#"exec 3<"$HOME/.codex/thread-writer-locks/native-b.lock"
{extra}
"$HOME/agents/send" native-a hello
exit $?"#
            ))
            .current_dir(&f.work)
            .env("HOME", f.home())
            .env("CLAUDE_CONFIG_DIR", f.claude())
            .env("CODEX_HOME", f.home().join(".codex"))
            .env("CODEX_THREAD_ID", "native-d")
            .output()
            .unwrap()
    };
    let out = send("");
    assert!(out.status.success(), "{out:?}");
    let posted = notes(&f.state(), "thread-a").unwrap();
    assert!(
        matches!(&posted[0].from, Sender::Agent{session_id,harness,..} if session_id=="thread-b"&&harness=="codex"),
        "{posted:?}"
    );
    let out = send(r#"exec 4<"$HOME/.codex/thread-writer-locks/native-d.lock""#);
    assert!(
        !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("cannot identify"),
        "{out:?}"
    );
    assert_eq!(notes(&f.state(), "thread-a").unwrap().len(), 1);
}

#[test]
fn long_t3_watch_reads_a_page_and_caches_until_wal_changes() {
    use cones::transcript::{Reader, Source, Target};
    use std::time::{Duration, Instant};
    let d = Dashboard::new("t3-long", &["codex"]);
    let db = fixture(&d.home(), &d.project());
    streaming(&db);
    db.execute_batch(r#"
    PRAGMA journal_mode=WAL;
    WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<10000)
    INSERT INTO orchestration_v2_projection_turn_items
    SELECT 'thread-b','b',i,'assistant_message','completed',json_object('text',printf('%01024d',i)) FROM seq;
    "#).unwrap();
    let target = Target {
        key: "thread-b".into(),
        harness: "codex".into(),
        source: Source::T3 {
            database: d.home().join(".t3/userdata/statev2.sqlite"),
            session_id: "thread-b".into(),
        },
    };
    let mut reader = Reader::new().unwrap();
    let mut read = |cursor| {
        assert!(reader.request_page(target.clone(), cursor).unwrap());
        let start = Instant::now();
        loop {
            if let Some(r) = reader.poll() {
                break r.unwrap();
            }
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::yield_now();
        }
    };
    let first = read(None);
    let page = first.result.unwrap();
    assert_eq!(page.messages.len(), 40);
    assert!(page.messages.last().unwrap().text.ends_with("10000"));
    assert!(page.earlier && page.bytes_read < 45000 && page.bytes_read > 40000);
    let mut elapsed = 0.;
    for _ in 0..100 {
        let cached = read(None);
        assert!(cached.cache_hit && cached.bytes_read == 0);
        elapsed += cached.elapsed_ms;
    }
    eprintln!(
        "T3 10000 items: {} bytes in {:.3}ms, 100 unchanged polls: 0 payload bytes in {:.3}ms",
        page.bytes_read, first.elapsed_ms, elapsed
    );
    let older = read(Some(page.older.clone().unwrap())).result.unwrap();
    assert!(older.messages.last().unwrap().text.ends_with("9960"));
    db.execute_batch(r#"INSERT INTO orchestration_v2_projection_turn_items VALUES ('thread-b','b',10001,'command_execution','running','{"input":"echo fresh"}')"#).unwrap();
    let changed = read(None);
    assert!(!changed.cache_hit && changed.bytes_read < 45000);
    let doc = changed.result.unwrap();
    let tool = &doc.messages.last().unwrap().tools[0];
    assert_eq!(tool.name, "command [running]");
    assert_eq!(tool.input, "echo fresh");
}
