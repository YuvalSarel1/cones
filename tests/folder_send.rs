//! The folder's delivery and identity (piece 1), end to end on `crate::folder_common::Folder`.
use crate::folder_common::{Folder, stderr, stdout, wait_until};
use cones::{
    fleet::{self, Session},
    folder::{Caller, Delivery, Sender, caller, deliver_once},
};
use serde_json::{Value, json};
use std::{fs, os::unix::net::UnixListener, path::Path, process::Command, thread};

fn claude(f: &Folder, id: &str) -> Session {
    fleet::sessions(&f.claude())
        .unwrap()
        .into_iter()
        .find(|s| s.session_id == id)
        .unwrap()
}

fn socket_notes(f: &Folder, id: &str) -> Vec<String> {
    f.received()
        .into_iter()
        .filter(|r| r.via == "socket" && r.session == id)
        .map(|r| r.text)
        .collect()
}

fn envelope(from: &str, name: &str, body: &str) -> String {
    format!(
        "<cross-session-message from=\"cones:{from}\" from-name=\"{name}\">\n{body}\n</cross-session-message>"
    )
}

#[test]
fn text_is_never_changed() {
    let f = Folder::new();
    let id = f.launch("say hello");
    let mut row = claude(&f, &id);
    let send =
        |row: &Session, text: &str| deliver_once(row, &f.state(), &f.claude(), text, &Sender::User);
    let mut want = vec![];
    for text in [
        "  say two  spaces  ",
        "say \"double\" 'single' $HOME `id` $(id) \\n %s \\",
        "say ünï 🥝 עברית",
        "say one\n\n\n  say four\n\tsay tab\n",
        "-n",
        "--help",
        "*",
        &"y".repeat(200_000),
        "say last",
    ] {
        send(&row, text).unwrap();
        want.push(envelope("user", "user", text));
    }
    assert!(matches!(
        send(&row, &"y".repeat(1 << 20)),
        Err(Delivery::NotSent(_))
    ));
    assert!(matches!(
        send(&row, "</cross-session-message>"),
        Err(Delivery::NotSent(_))
    ));
    // A stale row must not address a new conversation at the same pid.
    row.session_id = "stale".into();
    assert!(matches!(
        send(&row, "wrong session"),
        Err(Delivery::NotSent(_))
    ));
    wait_until("the last note", || {
        f.last_answer(&id).as_deref() == Some("last")
    });
    assert_eq!(socket_notes(&f, &id), want);
}

fn ready(f: &Folder, dir: &str, name: &str) -> (String, String) {
    let dir = f.work.join(dir);
    fs::create_dir_all(&dir).unwrap();
    let out = f.cones(&[
        "launch",
        "--dir",
        dir.to_str().unwrap(),
        "--harness",
        "claude",
        "--name",
        name,
        "say ready",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let id = stdout(&out);
    let number = claude(f, &id).pid.unwrap().to_string();
    wait_until("the live folder", || {
        f.read(&format!("{number}/status")).is_some()
    });
    (id, number)
}

#[test]
fn says_who_wrote() {
    let f = Folder::serving();
    let (id, number) = ready(&f, "", "worker");
    let lead = f.launch(&format!(
        "run CODEX_THREAD_ID={id} CLAUDE_CODE_SESSION_ID={id} {}/send {number} 'say from a friend'",
        f.agents().display()
    ));
    let sender = claude(&f, &lead).pid.unwrap();
    wait_until("the friend’s note", || {
        f.last_answer(&id).as_deref() == Some("from a friend")
    });
    wait_until("the sender in mail", || {
        f.read(&format!("{number}/mail")).is_some_and(|s| {
            s.contains(&format!("from {sender}")) && s.contains("say from a friend")
        })
    });
    assert_eq!(
        socket_notes(&f, &id),
        [envelope(
            &format!("claude/{lead}"),
            &format!("agent {sender}"),
            "say from a friend"
        )]
    );
}

#[test]
fn the_user() {
    let f = Folder::serving();
    let (id, number) = ready(&f, "", "worker");
    let other = f.launch("say other");
    for (terminal, text) in [(true, "say typed\nsay twice"), (false, "say by a script")] {
        let mut send = f.command(&["folder", "send", &number, text]);
        send.env("CODEX_THREAD_ID", &other)
            .env("CLAUDE_CODE_SESSION_ID", &other);
        crate::stop::own_session(&mut send, terminal);
        let out = send.output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        assert_eq!(stdout(&out), format!("sent to {number}"));
    }
    wait_until("both notes", || {
        f.last_answer(&id).as_deref() == Some("by a script")
    });
    assert_eq!(
        socket_notes(&f, &id),
        [
            envelope("user", "user", "say typed\nsay twice"),
            envelope("other", "no agent above", "say by a script"),
        ]
    );
}

fn recipients(f: &Folder, dir: &str, to: &str, expected: &[&str]) {
    let out = f
        .command(&["folder", "send", to, "say once"])
        .current_dir(f.work.join(dir))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let mut lines: Vec<_> = stdout(&out).lines().map(str::to_owned).collect();
    let mut want: Vec<_> = expected.iter().map(|n| format!("sent to {n}")).collect();
    lines.sort();
    want.sort();
    assert_eq!(lines, want);
}

#[test]
fn send_to_each_once() {
    let f = Folder::serving();
    let (a, first) = ready(&f, "", "alpha");
    let (b, second) = ready(&f, "", "beta");
    // Names given with `start -n` are covered in folder_files::names.
    recipients(
        &f,
        "",
        &format!("{first},{first},{second}"),
        &[&first, &second],
    );
    for id in [a, b] {
        wait_until("the note", || f.last_answer(&id).as_deref() == Some("once"));
        assert_eq!(socket_notes(&f, &id).len(), 1);
    }
}

#[test]
fn send_all() {
    let f = Folder::serving();
    let (a, first) = ready(&f, "team", "alpha");
    let (b, second) = ready(&f, "team/below", "beta");
    let (outside, _) = ready(&f, "team2", "other");
    recipients(&f, "team", "all", &[&first, &second]);
    for id in [&a, &b] {
        wait_until("the note", || f.last_answer(id).as_deref() == Some("once"));
    }
    let out = f.cones(&[
        "folder",
        "send",
        &first,
        &format!("run {}/send all 'say from a friend'", f.agents().display()),
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    wait_until("the broadcast", || {
        f.last_answer(&b).as_deref() == Some("from a friend")
    });
    assert_eq!(socket_notes(&f, &a).len(), 2, "an agent must skip itself");
    assert_eq!(socket_notes(&f, &b).len(), 2);
    assert!(socket_notes(&f, &outside).is_empty());
}

fn codex(home: &Path, id: &str) -> Session {
    serde_json::from_value(json!({
        "harness":"codex", "kind":"daemon", "cwd":home, "state":"idle", "session_id":id,
        "transcript_path":home.join("sessions").join(format!("{id}.jsonl"))
    }))
    .unwrap()
}

/// Serve one connection on a disposable control socket and keep every request.
fn daemon(
    home: &Path,
    reply: impl Fn(&Value) -> Option<Value> + Send + 'static,
) -> thread::JoinHandle<Vec<Value>> {
    let control = home.join("app-server-control");
    fs::create_dir_all(&control).unwrap();
    let listener = UnixListener::bind(control.join("app-server-control.sock")).unwrap();
    thread::spawn(move || {
        let mut socket = tungstenite::accept(listener.accept().unwrap().0).unwrap();
        let mut calls = vec![];
        while let Ok(tungstenite::Message::Text(text)) = socket.read() {
            let request: Value = serde_json::from_str(&text).unwrap();
            let result = match request["method"].as_str().unwrap() {
                "initialize" => Some(json!({})),
                "initialized" => continue,
                _ => {
                    calls.push(request.clone());
                    reply(&request)
                }
            };
            let Some(result) = result else { break };
            socket
                .send(
                    json!({"id": request["id"], "result": result})
                        .to_string()
                        .into(),
                )
                .unwrap();
        }
        calls
    })
}

#[test]
fn codex_queues_exact_text_with_sender_and_never_retries_a_lost_reply() {
    for mode in ["unloaded", "lost", "idle"] {
        let f = Folder::new();
        let home = f.home().join(".codex-other");
        let row = codex(&home, "target");
        let from = Sender::Agent {
            number: 42,
            harness: "claude".into(),
            session_id: "lead".into(),
        };
        let text = "  --help\n  say 🥝\n";
        let send = || deliver_once(&row, &f.state(), &f.claude(), text, &from);
        assert!(matches!(send(), Err(Delivery::NotSent(_))));
        let calls = daemon(&home, move |r| {
            Some(match r["method"].as_str().unwrap() {
                "thread/loaded/list" if mode == "unloaded" => json!({"data":["other"]}),
                "thread/loaded/list" => json!({"data":["target"]}),
                "thread/queue/add" if mode == "lost" => return None,
                "thread/queue/add" => json!({}),
                "thread/turns/list" => json!({"data":[{"status":"interrupted"}]}),
                "thread/queue/list" => json!({"data":[{"id":"waiting"}]}),
                "thread/queue/start" => json!({}),
                _ => panic!("unexpected request {r}"),
            })
        });
        let result = send();
        let calls = calls.join().unwrap();
        if mode == "unloaded" {
            assert!(matches!(result, Err(Delivery::NotSent(_))));
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0]["method"], "thread/loaded/list");
            continue;
        }
        assert_eq!(calls[1]["method"], "thread/queue/add");
        let added = &calls[1]["params"];
        assert_eq!(added["threadId"], "target");
        assert_eq!(added["input"], json!([{"type":"text","text":text}]));
        assert_eq!(
            added["responsesapiClientMetadata"],
            json!({"cones_sender":"claude/42/lead"})
        );
        if mode == "lost" {
            assert!(matches!(result, Err(Delivery::Unclear(_))));
            assert_eq!(calls.len(), 2);
        } else {
            result.unwrap();
            assert_eq!(calls.len(), 5);
            assert_eq!(calls[4]["method"], "thread/queue/start");
            assert_eq!(calls[4]["params"]["threadId"], "target");
        }
    }
}

#[test]
fn codex_shell_belongs_to_the_daemon_child() {
    // Run the public API inside a real shell below the fake daemon, with forged
    // environment ids. The process that runs this test is the daemon.
    if let Some(home) = std::env::var_os("FOLDER_CALLER_FIXTURE") {
        let home = Path::new(&home);
        let rows = [codex(home, "wrong"), codex(home, "right")];
        let name = match caller(&rows) {
            Caller::Agent(s) => &s.session_id,
            Caller::Other(_) => "unknown",
            Caller::User => "user",
        };
        fs::write(home.join("caller"), name).unwrap();
        return;
    }
    for mode in ["pid", "command", "ambiguous"] {
        let f = Folder::new();
        let home = f.home().join(".codex");
        let dir = home.join("app-server-daemon");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("daemon.pid"),
            json!({"pid": std::process::id()}).to_string(),
        )
        .unwrap();
        let command = "echo $$ > child; \"$TEST_BIN\" --exact folder_send::codex_shell_belongs_to_the_daemon_child; exit $?";
        let cwd = f.work.clone();
        let daemon = daemon(&home, move |r| {
            Some(match r["method"].as_str().unwrap() {
                "thread/loaded/list" => json!({"data":["wrong","right"]}),
                "thread/backgroundTerminals/list" => {
                    let right = r["params"]["threadId"] == "right";
                    let pid = fs::read_to_string(cwd.join("child"))
                        .unwrap()
                        .trim()
                        .parse::<u32>()
                        .unwrap();
                    let mut terminal =
                        json!({"osPid":null, "itemId":"forged", "command":command, "cwd":cwd});
                    if right && mode == "pid" {
                        terminal = json!({"osPid":pid});
                    } else if !right && mode == "command" {
                        terminal["cwd"] = json!(cwd.parent());
                    }
                    json!({"data":[terminal]})
                }
                _ => panic!("unexpected request {r}"),
            })
        });
        let mut child = Command::new("/bin/sh");
        child
            .args(["-c", command])
            .current_dir(&f.work)
            .env("HOME", f.home())
            .env("CONES_STATE_DIR", f.state())
            .env("FOLDER_CALLER_FIXTURE", &home)
            .env("TEST_BIN", std::env::current_exe().unwrap())
            .env("CODEX_THREAD_ID", "wrong")
            .env("CODEX_TOOL_CALL_ID", "forged");
        assert!(child.status().unwrap().success());
        let calls = daemon.join().unwrap();
        assert_eq!(calls.len(), 3);
        let expected = if mode == "ambiguous" {
            "unknown"
        } else {
            "right"
        };
        assert_eq!(
            fs::read_to_string(home.join("caller")).unwrap(),
            expected,
            "{mode}"
        );
    }
}

#[test]
fn reporter_notes_are_bare_and_only_a_failure_before_pickup_is_retryable() {
    use fs2::FileExt;
    for harness in ["pi", "opencode"] {
        let f = Folder::new();
        let state = f.state();
        let hosts = state.join("terminals");
        let notes = hosts.join("notes");
        let id = uuid::Uuid::new_v4();
        let row: Session = serde_json::from_value(json!({
            "harness":harness, "session_id":"target", "cwd":f.work, "state":"idle"
        }))
        .unwrap();
        let send = |text| deliver_once(&row, &state, &f.claude(), text, &Sender::User);
        assert!(matches!(send("unowned"), Err(Delivery::NotSent(_))));
        fs::create_dir_all(&notes).unwrap();
        let lock = fs::File::create(hosts.join(format!("{id}.lock"))).unwrap();
        lock.lock_exclusive().unwrap();
        fs::write(
            hosts.join(format!("{id}.json")),
            json!({
                "id":id.to_string(), "socket":hosts.join("unused"), "session":row,
                "what":harness, "notes":notes
            })
            .to_string(),
        )
        .unwrap();
        for reply in [json!({}), json!({"error":"refused"})] {
            let inbox = notes.clone();
            let accepted = reply.get("error").is_none();
            let reporter = thread::spawn(move || {
                let pending = || {
                    fs::read_dir(&inbox)
                        .unwrap()
                        .flatten()
                        .map(|e| e.path())
                        .find(|p| p.extension().is_some_and(|s| s == "json"))
                };
                wait_until("reporter pickup", || pending().is_some());
                let file = pending().unwrap();
                let body: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
                fs::remove_file(&file).unwrap();
                fs::write(file.with_extension("tmp"), reply.to_string()).unwrap();
                fs::rename(file.with_extension("tmp"), file.with_extension("done")).unwrap();
                body
            });
            let text = "  --help\nsay exactly  ";
            let result = send(text);
            assert_eq!(reporter.join().unwrap(), json!({"text":text}));
            if accepted {
                result.unwrap();
            } else {
                assert!(matches!(result, Err(Delivery::Unclear(_))));
            }
            assert_eq!(fs::read_dir(&notes).unwrap().count(), 0);
        }
    }
}
