//! Folder numbers and names belong to conversations, across launches, exits and client switches.
use crate::folder_common::{Folder, stderr, stdout, wait_until};
use cones::folder::files;
use serde_json::json;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Stdio,
    time::{Duration, Instant, SystemTime},
};

// A draft crosses the launcher handshake and roster discovery, each with
// its own deadline. Assert the actual handoff even on a loaded runner.
fn draft_step(f: &Folder, what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "{what}: ps {:?}, launches {:?}, calls {:?}",
            f.read("ps"),
            fs::read_to_string(f.state().join("launches.jsonl")),
            fs::read_to_string(f.home().join("claude-calls.jsonl"))
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn start(f: &Folder, name: &str, text: &str) -> String {
    let out = f.script("start", &["-n", name, f.work.to_str().unwrap(), text]);
    assert!(out.status.success(), "{}", stderr(&out));
    stdout(&out)
}

// Hold the launcher at a known point without holding the session itself.
fn gate(f: &Folder) {
    let bin = f.home().join(".local/bin");
    fs::rename(bin.join("claude"), bin.join("peer")).unwrap();
    fs::write(
        bin.join("claude"),
        r#"#!/bin/sh
case "$*" in
  *"say gated"*)
    result=$("$HOME/.local/bin/peer" "$@") || exit 1
    touch "$HOME/entered"
    while test -d "$HOME" && ! test -f "$HOME/release"; do sleep .05; done
    echo "$result" ;;
  *) exec "$HOME/.local/bin/peer" "$@" ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(bin.join("claude"), fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn reserve_before_printing_and_transfer_a_name_once() {
    let mut f = Folder::serving();
    f.stop_serve();
    gate(&f);
    let first = start(&f, "review", "say old");
    let old = f.received()[0].session.clone();
    assert!(f.script("stop", &[&first]).status.success());
    let child = f
        .command(&[
            "folder",
            "start",
            "-n",
            "review",
            f.work.to_str().unwrap(),
            "say gated",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until("launch before its reply", || {
        f.home().join("entered").exists()
    });
    let current = f.received()[1].session.clone();
    let pid = cones::fleet::sessions(&f.claude())
        .unwrap()
        .into_iter()
        .find(|s| s.session_id == current)
        .unwrap()
        .pid
        .unwrap();
    // Reproduce a recycled PID while publication is down.
    files::update(&f.state(), |map| {
        map.agents.get_mut(&old).unwrap().number = Some(pid);
        Ok(())
    })
    .unwrap();
    let rival = f.script(
        "start",
        &["-n", "review", f.work.to_str().unwrap(), "say rival"],
    );
    fs::write(f.home().join("release"), "").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let number = stdout(&out);
    assert_ne!(number, pid.to_string());
    assert!(stderr(&rival).contains("taken"), "{rival:?}");
    assert_eq!(f.received().len(), 2);
    let map = files::load(&f.state()).unwrap();
    assert_eq!(map.find(&number).unwrap().0, current);
    assert_eq!(map.agents[&old].name, None);
    assert!(
        f.script("send", &[&pid.to_string(), "say awake"])
            .status
            .success()
    );
    let sent = f.script("send", &["review", "say new"]);
    assert_eq!(
        stdout(&sent),
        format!("sent to {number}"),
        "{}",
        stderr(&sent)
    );
    wait_until("the new owner alone", || {
        f.last_answer(&current).as_deref() == Some("new")
    });
    wait_until("old conversation woken by its own number", || {
        f.last_answer(&old).as_deref() == Some("awake")
    });
    let fork = f.script("fork", &["-n", "copy", &number]);
    assert!(fork.status.success(), "{}", stderr(&fork));
    let map = files::load(&f.state()).unwrap();
    let copy = map.find("copy").unwrap();
    assert_eq!(map.find(&stdout(&fork)).unwrap().0, copy.0);
    assert_ne!(copy.0, current);
}

#[test]
fn retired_numbers_never_name_another_conversation() {
    let f = Folder::new();
    let row = |id: &str| {
        serde_json::from_value(json!({
            "session_id":id, "harness":"codex", "cwd":f.work, "state":"idle"
        }))
        .unwrap()
    };
    files::publish(&f.agents(), &f.state(), &[row("old")]).unwrap();
    files::update(&f.state(), |map| {
        map.agents.get_mut("old").unwrap().ended = Some(SystemTime::UNIX_EPOCH);
        Ok(())
    })
    .unwrap();
    files::publish(&f.agents(), &f.state(), &[]).unwrap();
    assert!(!f.agents().join("100000").exists());
    files::publish(&f.agents(), &f.state(), &[row("new")]).unwrap();
    let map = files::load(&f.state()).unwrap();
    assert_eq!(map.number("new"), Some(100001));
    assert!(map.find("100000").is_none());
    files::publish(&f.agents(), &f.state(), &[row("old")]).unwrap();
    assert_eq!(files::load(&f.state()).unwrap().number("old"), Some(100000));
}

#[test]
fn a_stalled_draft_does_not_hold_up_other_inboxes() {
    let f = Folder::serving();
    let n = start(&f, "ready", "say ready");
    let id = f.received()[0].session.clone();
    gate(&f);
    let draft = f.agents().join("draft");
    fs::create_dir(&draft).unwrap();
    wait_until("draft inbox", || draft.join("inbox").is_file());
    fs::write(draft.join("inbox"), "say gated").unwrap();
    draft_step(&f, "draft launcher", || f.home().join("entered").exists());
    wait_until("unrelated inbox", || {
        f.read(&format!("{n}/inbox")).is_some()
    });
    fs::write(f.agents().join(&n).join("inbox"), "say other").unwrap();
    wait_until("delivery while the launcher is blocked", || {
        f.last_answer(&id).as_deref() == Some("other")
    });
    assert!(!draft.is_symlink());
    assert!(!draft.join("inbox.unsent").exists());
    fs::write(f.home().join("release"), "").unwrap();
    draft_step(&f, "draft completion", || draft.is_symlink());
    assert_eq!(
        f.received()
            .iter()
            .filter(|r| r.text == "say gated")
            .count(),
        1
    );
}

#[test]
fn bare_wait_does_not_follow_a_reused_pid() {
    let f = Folder::serving();
    let parent = f.launch("say parent");
    let other = f.launch("say unrelated");
    let pid = cones::fleet::sessions(&f.claude())
        .unwrap()
        .into_iter()
        .find(|s| s.session_id == other)
        .unwrap()
        .pid;
    cones::relations::record(
        &f.state(),
        cones::relations::Link {
            kind: cones::relations::Kind::Launch,
            harness: "claude".into(),
            parent: parent.clone(),
            child: "dead-child".into(),
            child_pid: pid,
            ..Default::default()
        },
    )
    .unwrap();
    let out = f.script(
        "send",
        &[
            &parent,
            &format!("run {}/wait; echo exit-$?", f.agents().display()),
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    wait_until("bare wait", || {
        f.last_answer(&parent).is_some_and(|s| s.contains("exit-"))
    });
    assert_eq!(f.last_answer(&parent).unwrap().trim(), "gone\nexit-1");
}

fn enable(f: &Folder, harness: &str) {
    let jobs = f.home().join("jobs.yaml");
    let config = fs::read_to_string(&jobs).unwrap().replace(
        &format!("{harness}_enabled: false"),
        &format!("{harness}_enabled: true"),
    );
    fs::write(jobs, config).unwrap();
}

#[test]
fn a_codex_draft_gets_a_number_and_retires_its_prompt() {
    let mut f = Folder::new();
    enable(&f, "codex");
    let home = f.home().join(".codex");
    fs::create_dir(&home).unwrap();
    std::os::unix::fs::symlink(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_harness.py"),
        f.home().join(".local/bin/codex"),
    )
    .unwrap();
    f.start_serve();
    let draft = f.agents().join("review");
    fs::create_dir(&draft).unwrap();
    fs::write(draft.join("tool"), "codex").unwrap();
    wait_until("Codex draft settings", || {
        f.read("review/status")
            .is_some_and(|s| s.contains("tool    codex"))
    });
    fs::write(draft.join("inbox"), "check this").unwrap();
    wait_until("draft prompt taken", || {
        f.read("review/inbox").as_deref() == Some("")
    });
    let threads = home.join("fixture-threads");
    draft_step(&f, "the fake daemon's thread", || {
        fs::read_to_string(&threads).is_ok_and(|s| s.ends_with('\n'))
    });
    let id = fs::read_to_string(&threads).unwrap();
    assert_eq!(id.lines().count(), 1);
    draft_step(&f, "thread numbered and named", || {
        files::load(&f.state())
            .unwrap()
            .find("review")
            .is_some_and(|(sid, a)| sid == id.trim() && a.number.is_some())
    });
    wait_until("draft replaced by its link", || draft.is_symlink());
    let number = fs::read_link(&draft)
        .unwrap()
        .to_str()
        .unwrap()
        .parse::<u32>()
        .unwrap();
    assert!(number >= 100_000);
    assert_eq!(
        files::load(&f.state()).unwrap().number(id.trim()),
        Some(number)
    );
    wait_until("draft prompt retired", || {
        fs::read_dir(f.state().join("folder/taken"))
            .unwrap()
            .next()
            .is_none()
    });
    assert_eq!(fs::read_to_string(threads).unwrap(), id);
}

#[test]
fn codex_only_wakes_on_explicit_send_and_reports_what_stopped() {
    let mut f = Folder::serving();
    f.stop_serve();
    enable(&f, "codex");
    let home = f.home().join(".codex");
    let day = home.join("sessions/2026/10/12");
    fs::create_dir_all(&day).unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let path = day.join(format!("rollout-2026-10-12T10-00-00-{id}.jsonl"));
    let at = "2026-10-12T10:00:00Z";
    let meta = json!({"type":"session_meta","timestamp":at,"payload":{"id":id,"session_id":id,"timestamp":at,"cwd":f.work,"source":"vscode","originator":"codex-tui"}});
    let end =
        json!({"type":"event_msg","timestamp":at,"payload":{"type":"task_complete","turn_id":"t"}});
    fs::write(&path, format!("{meta}\n{end}\n")).unwrap();
    fs::write(
        f.state().join("codex-threads.json"),
        json!([{"id":id,"rollout":path,"started":at,"cwd":f.work}]).to_string(),
    )
    .unwrap();
    let calls = crate::stop::codex_daemon_in(&home, &[]);
    let stop = f.script("stop", &[&id]);
    assert!(stdout(&stop).contains("nothing was stopped"), "{stop:?}");
    let all = f.script("send", &["all", "never"]);
    assert!(!all.status.success());
    assert!(!calls.lock().unwrap().iter().any(|r| matches!(
        r["method"].as_str(),
        Some("thread/resume" | "thread/queue/add")
    )));
    let map = files::load(&f.state()).unwrap();
    let n = map.number(&id).unwrap().to_string();
    let out = f.script("send", &[&n, "wake"]);
    assert_eq!(stdout(&out), format!("sent to {n}"), "{}", stderr(&out));
    let requests = calls.lock().unwrap().clone();
    let params = |method: &str| {
        requests
            .iter()
            .filter(|r| r["method"] == method)
            .map(|r| r["params"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(params("thread/resume"), [json!({"threadId":id})]);
    let queued = params("thread/queue/add");
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0]["threadId"], id);
    assert_eq!(queued[0]["input"][0]["text"], "wake");
    let stopped = f.script("stop", &[&n]);
    assert!(
        stdout(&stopped).contains("the note queued behind the turn now runs"),
        "{stopped:?}"
    );

    // The test process is now the daemon. Its direct child has no matching terminal.
    let daemon = home.join("app-server-daemon");
    fs::create_dir_all(&daemon).unwrap();
    fs::write(
        daemon.join("daemon.pid"),
        json!({"pid":std::process::id()}).to_string(),
    )
    .unwrap();
    for args in [
        &["folder", "send", "all", "no"][..],
        &["folder", "wait", "-t", "1", &n],
    ] {
        let out = f.cones(args);
        assert_eq!(out.status.code(), Some(1));
        assert!(stderr(&out).contains("identify the Codex"), "{out:?}");
    }
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r["method"] == "thread/queue/add")
            .count(),
        1
    );
}

#[test]
fn a_held_inbox_stays_with_the_original_conversation() {
    use fs2::FileExt;
    use std::io::Write;
    for tool in ["pi", "opencode"] {
        let mut f = Folder::new();
        enable(&f, tool);
        let hosts = f.state().join("terminals");
        let notes = hosts.join("notes");
        fs::create_dir_all(&notes).unwrap();
        let host = uuid::Uuid::new_v4();
        let lock = fs::File::create(hosts.join(format!("{host}.lock"))).unwrap();
        lock.lock_exclusive().unwrap();
        let pid = std::process::id();
        let work = f.work.clone();
        let show = |id: &str| {
            let session =
                json!({"harness":tool,"session_id":id,"cwd":work,"pid":pid,"state":"idle"});
            let record = json!({"id":host.to_string(),"socket":hosts.join("unused"),"session":session,"what":tool,"notes":notes});
            fs::write(hosts.join("host.tmp"), record.to_string()).unwrap();
            fs::rename(hosts.join("host.tmp"), hosts.join(format!("{host}.json"))).unwrap();
        };
        show("ses_original");
        f.start_serve();
        let dir = f.agents().join(pid.to_string());
        wait_until("original inbox", || dir.join("inbox").exists());
        let mut held = fs::OpenOptions::new()
            .append(true)
            .open(dir.join("inbox"))
            .unwrap();
        writeln!(held, "original only").unwrap();
        wait_until("taken", || {
            fs::metadata(dir.join("inbox")).is_ok_and(|m| m.len() == 0)
        });
        show("ses_replacement");
        drop(held);
        wait_until("original moved to done", || {
            f.agents().join(format!("done/{pid}/status")).exists()
        });
        wait_until("the replacement has its own number", || {
            f.read("ps").is_some_and(|ps| {
                ps.lines().any(|line| {
                    let mut fields = line.split_whitespace();
                    fields
                        .next()
                        .and_then(|n| n.parse::<u32>().ok())
                        .is_some_and(|n| n >= 100000)
                        && fields.nth(1) == Some(tool)
                })
            })
        });
        wait_until("pickup after the switch", || {
            fs::read_dir(f.state().join("folder/taken"))
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().contains(".0-"))
        });
        assert_eq!(fs::read_dir(&notes).unwrap().count(), 0);
        if tool == "opencode" {
            // The reporter has no transcript path. The receipt comes from OpenCode's database.
            f.stop_serve();
            let data = f.home().join(".local/share/opencode");
            fs::create_dir_all(&data).unwrap();
            let db = rusqlite::Connection::open(data.join("opencode.db")).unwrap();
            db.execute_batch(
                "CREATE TABLE session(id, directory);
                CREATE TABLE message(id, session_id, time_created, data);
                CREATE TABLE part(id, message_id, session_id, data);",
            )
            .unwrap();
            db.execute(
                "INSERT INTO session VALUES('ses_original',?)",
                [work.to_str().unwrap()],
            )
            .unwrap();
        }
        show("ses_original");
        if tool == "opencode" {
            f.start_serve();
        }
        let pending = || {
            fs::read_dir(&notes)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .find(|p| p.extension().is_some_and(|e| e == "json"))
        };
        wait_until("delivery to the original conversation", || {
            pending().is_some()
        });
        let request = pending().unwrap();
        let body: serde_json::Value = serde_json::from_slice(&fs::read(&request).unwrap()).unwrap();
        assert_eq!(
            body,
            json!({"session":"ses_original", "text":"original only"})
        );
        fs::remove_file(&request).unwrap();
        fs::write(request.with_extension("done"), "{}").unwrap();
        wait_until("original range retired", || {
            fs::read_dir(f.state().join("folder/taken"))
                .unwrap()
                .next()
                .is_none()
        });
    }
}

// A crash can leave the newly placed folder beside the previous map.
#[test]
fn a_number_survives_an_interrupted_first_publication() {
    let mut f = Folder::serving();
    f.stop_serve();
    let id = f.launch("say ready");
    let rows = cones::fleet::sessions(&f.claude()).unwrap();
    let pid = rows
        .iter()
        .find(|r| r.session_id == id)
        .unwrap()
        .pid
        .unwrap();
    let number = pid.to_string();
    let map = f.state().join("folder/agents.json");
    let before = fs::read(&map).ok();
    files::publish(&f.agents(), &f.state(), &rows).unwrap();
    assert!(f.agents().join(&number).join("inbox").exists());
    match before {
        Some(old) => fs::write(map, old).unwrap(),
        None => fs::remove_file(map).unwrap(),
    }
    let sent = f.script("send", &[&number, "say still here"]);
    assert_eq!(
        stdout(&sent),
        format!("sent to {number}"),
        "{}",
        stderr(&sent)
    );
    assert_eq!(files::load(&f.state()).unwrap().number(&id), Some(pid));
    assert_eq!(
        cones::folder::notes(&f.state(), &id).unwrap()[0].text,
        "say still here"
    );
}
