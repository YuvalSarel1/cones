//! The folder's note ledger against a real peer socket, including abrupt service death.
use crate::folder_common::{Folder, stderr, wait_until};
use cones::folder::{Note, Phase, notes};
#[cfg(debug_assertions)]
use std::os::unix::process::ExitStatusExt;
use std::{
    fs,
    io::Write,
    process::Stdio,
    time::{Duration, Instant},
};

fn ready(f: &Folder) -> (String, String) {
    let id = f.launch("say ready");
    wait_until("the agent's first answer", || {
        f.last_answer(&id).as_deref() == Some("ready")
    });
    let pid = fs::read_to_string(f.home().join("fixture-daemons"))
        .unwrap()
        .trim()
        .to_string();
    // A crash test can kill the publisher between creating the inbox and
    // committing its number. Start at a completed publication.
    wait_until("the agent's published inbox", || {
        cones::folder::files::load(&f.state()).unwrap().number(&id) == Some(pid.parse().unwrap())
            && f.read(&format!("{pid}/inbox")).is_some()
    });
    (id, pid)
}

fn append(f: &Folder, number: &str, text: &str) {
    fs::OpenOptions::new()
        .append(true)
        .open(f.agents().join(number).join("inbox"))
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

fn journal(f: &Folder, id: &str) -> Vec<Note> {
    notes(&f.state(), id).unwrap()
}

fn received(f: &Folder, id: &str) -> Vec<String> {
    f.received()
        .into_iter()
        .filter(|r| r.session == id && r.via == "socket")
        .map(|r| {
            r.text
                .split_once(">\n")
                .unwrap()
                .1
                .strip_suffix("\n</cross-session-message>")
                .unwrap()
                .to_owned()
        })
        .collect()
}

fn trouble(f: &Folder, number: &str, want: &str) {
    wait_until("the undelivered text and its warning", || {
        f.read(&format!("{number}/inbox.unsent")).as_deref() == Some(want)
            && f.read(&format!("{number}/status")).is_some_and(|s| {
                s.lines().any(|line| {
                    line.starts_with("trouble ") && line.contains("may not have arrived")
                })
            })
    });
}

fn peer_key(f: &Folder) -> std::path::PathBuf {
    fs::read_dir(f.claude().join("sessions"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "key"))
        .unwrap()
}

#[test]
fn a_refused_send_reports_failure_and_keeps_the_text() {
    let f = Folder::serving();
    let (id, n) = ready(&f);
    fs::remove_file(peer_key(&f)).unwrap();
    let out = f.cones(&["folder", "send", &n, "say refused"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(!stderr(&out).is_empty());
    assert!(out.stdout.is_empty());
    let records = journal(&f, &id);
    assert_eq!(records.len(), 1);
    assert!(matches!(records[0].phase, Phase::Unsent { .. }));
    assert_eq!(records[0].text, "say refused");
    assert!(received(&f, &id).is_empty());
}

// No polling race with the rename or socket write. Only a debug build honors
// the fault point, and only the child process given the variable is killed.
#[cfg(debug_assertions)]
fn kill_at(f: &Folder, point: &str) {
    let mut child = f
        .command(&["folder", "serve"])
        .env("CONES_TEST_KILL_NOTE", point)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert_eq!(status.signal(), Some(libc::SIGKILL), "{point}: {status}");
            break;
        }
        if start.elapsed() > Duration::from_secs(30) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("service did not reach {point}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
#[cfg(debug_assertions)]
fn notes_through_crashes() {
    for point in [
        "before-rename",
        "queued",
        "delivering",
        "after-call",
        "sent",
        "retry",
        "unsent",
    ] {
        let mut f = Folder::serving();
        let (id, n) = ready(&f);
        f.stop_serve();
        let key = peer_key(&f);
        let blocked = matches!(point, "retry" | "unsent");
        if blocked {
            fs::rename(&key, key.with_extension("saved")).unwrap();
        }
        append(&f, &n, "say again\n");
        kill_at(&f, point);
        if blocked {
            fs::rename(key.with_extension("saved"), key).unwrap();
        }
        let before = journal(&f, &id);
        match point {
            "before-rename" => assert!(before.is_empty()),
            "queued" | "retry" => assert_eq!(before[0].phase, Phase::Queued),
            "delivering" | "after-call" => {
                assert!(matches!(before[0].phase, Phase::Delivering { .. }))
            }
            "sent" => assert!(matches!(before[0].phase, Phase::Sent { .. })),
            _ => assert!(matches!(before[0].phase, Phase::Unsent { .. })),
        }
        if point == "after-call" {
            wait_until("the receipt before recovery", || {
                f.last_answer(&id).as_deref() == Some("again")
            });
        }
        f.start_serve();
        let failed = matches!(point, "delivering" | "unsent");
        let start = Instant::now();
        loop {
            let notes = journal(&f, &id);
            if notes.len() == 1
                && if failed {
                    matches!(notes[0].phase, Phase::Unsent { .. })
                        && f.read(&format!("{n}/inbox.unsent")).as_deref() == Some("say again\n")
                } else {
                    matches!(notes[0].phase, Phase::Sent { .. })
                        && f.last_answer(&id).as_deref() == Some("again")
                }
            {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{point}: {notes:?}, unsent {:?}, status {:?}, stderr {:?}",
                f.read(&format!("{n}/inbox.unsent")),
                f.read(&format!("{n}/status")),
                fs::read_to_string(f.home().join("serve.err"))
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        f.stop_serve();
        append(&f, &n, "say barrier\n");
        f.start_serve();
        wait_until("delivery after another restart", || {
            f.last_answer(&id).as_deref() == Some("barrier")
        });
        let got = received(&f, &id);
        let expected = if failed {
            vec!["say barrier"]
        } else {
            vec!["say again", "say barrier"]
        };
        assert_eq!(
            got.iter().map(|s| s.trim_end()).collect::<Vec<_>>(),
            expected,
            "{point}"
        );
        assert_eq!(journal(&f, &id).len(), 2, "{point}");
    }
}

#[test]
fn unclear_delivery() {
    let mut f = Folder::serving();
    let (id, n) = ready(&f);
    // The peer cannot drain a frame larger than its socket buffer.
    let pid = n.parse().unwrap();
    let text = format!("say {}\n", "u".repeat(800_000));
    unsafe { assert_eq!(libc::kill(pid, libc::SIGSTOP), 0) };
    append(&f, &n, &text);
    wait_until("the in-flight frame", || {
        journal(&f, &id)
            .iter()
            .any(|r| matches!(r.phase, Phase::Delivering { .. }))
    });
    f.stop_serve();
    unsafe { assert_eq!(libc::kill(pid, libc::SIGCONT), 0) };
    f.start_serve();
    trouble(&f, &n, &text);
    append(&f, &n, "say next\n");
    wait_until("the next answer", || {
        f.last_answer(&id).as_deref() == Some("next")
    });
    assert_eq!(
        received(&f, &id)
            .iter()
            .map(|s| s.trim_end())
            .collect::<Vec<_>>(),
        ["say next"]
    );
    assert_eq!(journal(&f, &id).len(), 2);
}

#[test]
#[cfg(debug_assertions)]
fn two_unclear_deliveries() {
    let mut f = Folder::serving();
    let (id, n) = ready(&f);
    // Old matching text, even the same note, cannot prove a new delivery.
    append(&f, &n, "say same\n");
    wait_until("the first answer", || {
        f.last_answer(&id).as_deref() == Some("same")
    });
    for count in 1..=2 {
        f.stop_serve();
        append(&f, &n, "say same\n");
        kill_at(&f, "delivering");
        f.start_serve();
        trouble(&f, &n, &"say same\n".repeat(count));
        let records = journal(&f, &id);
        assert_eq!(records.len(), count + 1);
        assert!(matches!(records[0].phase, Phase::Sent { .. }));
        assert!(
            records[1..]
                .iter()
                .all(|r| matches!(r.phase, Phase::Unsent { .. }))
        );
    }
    assert_eq!(received(&f, &id).len(), 1);
}

#[test]
fn notes_while_down() {
    let mut f = Folder::serving();
    let (id, n) = ready(&f);
    f.stop_serve();
    // A dead command leaves a queue even with the service down. Whichever
    // sender wins the lock next must finish that note first.
    #[cfg(debug_assertions)]
    {
        let out = f
            .command(&["folder", "send", &n, "say pending"])
            .env("CONES_TEST_KILL_NOTE", "queued")
            .output()
            .unwrap();
        assert_eq!(out.status.signal(), Some(libc::SIGKILL), "{}", stderr(&out));
        assert_eq!(journal(&f, &id)[0].phase, Phase::Queued);
    }
    std::thread::scope(|scope| {
        let (f, n) = (&f, &n);
        for i in 0..16 {
            scope.spawn(move || append(f, n, &format!("say offline {i}\n")));
        }
    });
    f.start_serve();
    let senders: Vec<_> = (0..8)
        .map(|i| {
            f.command(&["folder", "send", &n, &format!("say direct {i}")])
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut sender in senders {
        assert!(sender.wait().unwrap().success());
    }
    let mut want: Vec<_> = (0..16)
        .map(|i| format!("say offline {i}"))
        .chain((0..8).map(|i| format!("say direct {i}")))
        .collect();
    #[cfg(debug_assertions)]
    want.push("say pending".into());
    wait_until("the concurrent senders and the inbox", || {
        let records = journal(&f, &id);
        records
            .iter()
            .all(|r| matches!(r.phase, Phase::Sent { .. }))
            && received(&f, &id)
                .iter()
                .map(|s| s.lines().count())
                .sum::<usize>()
                >= want.len()
    });
    let got = received(&f, &id);
    #[cfg(debug_assertions)]
    assert_eq!(got[0], "say pending");
    let mut lines: Vec<_> = got.iter().flat_map(|s| s.lines()).collect();
    lines.sort_unstable();
    want.sort_unstable();
    assert_eq!(lines, want);
    let records = journal(&f, &id);
    assert_eq!(records.len(), got.len());
    for (i, (record, text)) in records.iter().zip(got).enumerate() {
        assert_eq!(record.id, i as u64 + 1);
        assert_eq!(record.to, id);
        assert_eq!(record.text, text);
        assert!(matches!(record.phase, Phase::Sent { .. }));
    }
}

#[test]
fn notes_for_a_finished_agent() {
    let f = Folder::serving();
    let (id, n) = ready(&f);
    let out = f.cones(&["folder", "stop", &n]);
    assert!(out.status.success(), "{}", stderr(&out));
    let done = format!("done/{n}");
    wait_until("the finished inbox", || {
        f.read(&format!("{done}/inbox")).is_some()
    });
    append(&f, &done, "say awake\n");
    // This includes reopening a native process on a loaded runner.
    let start = Instant::now();
    while f.last_answer(&id).as_deref() != Some("awake") {
        assert!(
            start.elapsed() < Duration::from_secs(45),
            "no reply after wake, notes {:?}, received {:?}, status {:?}",
            journal(&f, &id),
            f.received(),
            f.read(&format!("{done}/status"))
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let got = received(&f, &id);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].trim_end(), "say awake");
    assert_eq!(journal(&f, &id).len(), 1);
    assert_eq!(
        cones::fleet::sessions(&f.claude())
            .unwrap()
            .iter()
            .filter(|r| r.session_id == id && r.pid.is_some())
            .count(),
        1
    );
}

#[test]
fn a_note_that_is_never_read() {
    let mut f = Folder::serving();
    let (id, n) = ready(&f);
    let out = f.cones(&["folder", "send", &n, "wait 60"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let path = cones::fleet::sessions(&f.claude())
        .unwrap()
        .into_iter()
        .find(|r| r.session_id == id)
        .unwrap()
        .transcript_path
        .unwrap();
    wait_until("one note read", || {
        fs::read_to_string(&path).unwrap().contains("wait 60")
    });
    for _ in 0..2 {
        let out = f.cones(&["folder", "send", &n, "say unread"]);
        assert!(out.status.success(), "{}", stderr(&out));
    }
    wait_until("both notes at the socket", || received(&f, &id).len() == 3);
    f.stop_serve();
    unsafe { assert_eq!(libc::kill(n.parse().unwrap(), libc::SIGKILL), 0) };
    f.start_serve();
    trouble(&f, &format!("done/{n}"), "say unread\nsay unread\n");
    let records = journal(&f, &id);
    assert_eq!(records.len(), 3);
    assert!(matches!(records[0].phase, Phase::Sent { .. }));
    assert!(
        records[1..]
            .iter()
            .all(|r| matches!(r.phase, Phase::Unsent { .. }))
    );
    assert!(!fs::read_to_string(path).unwrap().contains("say unread"));
}

#[cfg(debug_assertions)]
#[test]
fn replay_after_stop_does_not_wake_the_agent() {
    let mut f = Folder::serving();
    let (id, n) = ready(&f);
    f.stop_serve();
    append(&f, &n, "say once\n");
    kill_at(&f, "sent");
    wait_until("the first delivery", || {
        f.last_answer(&id).as_deref() == Some("once")
    });
    assert!(f.cones(&["folder", "stop", &n]).status.success());
    f.start_serve();
    wait_until("retirement of the saved pickup", || {
        fs::read_dir(f.state().join("folder/taken"))
            .unwrap()
            .next()
            .is_none()
    });
    assert_eq!(journal(&f, &id).len(), 1);
    assert_eq!(received(&f, &id), ["say once"]);
    assert_eq!(
        fs::read_to_string(f.home().join("fixture-daemons"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert!(f.read(&format!("done/{n}/inbox")).is_some());
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_draft_launch_is_not_repeated() {
    let mut f = Folder::serving();
    fs::create_dir(f.agents().join("review")).unwrap();
    wait_until("draft", || f.read("review/inbox").is_some());
    f.stop_serve();
    append(&f, "review", "say once\n");
    kill_at(&f, "draft-started");
    f.start_serve();
    wait_until("ambiguous launch", || {
        f.read("review/status")
            .is_some_and(|s| s.contains("may have started"))
            && f.read("review/inbox.unsent").as_deref() == Some("say once\n")
    });
    assert_eq!(f.received().len(), 1);
    assert_eq!(f.received()[0].text, "say once");
    // What comes after stays in the inbox, not hidden in a launch nobody can settle.
    append(&f, "review", "say twice\n");
    fs::create_dir(f.agents().join("other")).unwrap();
    wait_until("a pass after it", || f.read("other/status").is_some());
    assert_eq!(f.read("review/inbox").as_deref(), Some("say twice\n"));
    assert_eq!(f.read("review/inbox.unsent").as_deref(), Some("say once\n"));
    assert_eq!(f.received().len(), 1);
}

#[test]
fn a_launched_draft_keeps_a_status_put_in_place_of_its_own() {
    let mut f = Folder::serving();
    let dir = f.agents().join("review");
    fs::create_dir(&dir).unwrap();
    wait_until("draft", || f.read("review/status").is_some());
    f.stop_serve();
    fs::remove_file(dir.join("status")).unwrap();
    fs::write(dir.join("status"), "mine").unwrap();
    fs::write(dir.join("folder"), f.work.to_str().unwrap()).unwrap();
    append(&f, "review", "say hi\n");
    f.start_serve();
    wait_until("the launch and its settings retired", || {
        f.received().len() == 1 && !dir.join("folder").exists()
    });
    assert_eq!(f.read("review/status").as_deref(), Some("mine"));
}

#[cfg(debug_assertions)]
#[test]
fn uninstall_retires_a_queued_pickup() {
    let mut f = Folder::serving();
    let (id, n) = ready(&f);
    f.stop_serve();
    append(&f, &n, "say queued\n");
    kill_at(&f, "queued");
    assert_eq!(
        journal(&f, &id).last().map(|n| n.phase.clone()),
        Some(Phase::Queued)
    );
    let launchctl = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/fake_launchctl.py"
    );
    let out = f
        .command(&["folder", "uninstall"])
        .env("CONES_TEST_LAUNCHCTL", launchctl)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    f.start_serve();
    wait_until("its text unsent again", || {
        f.read(&format!("{n}/inbox.unsent")).as_deref() == Some("say queued\n")
    });
    assert!(received(&f, &id).is_empty(), "{:?}", received(&f, &id));
    let orphans = fs::read_dir(f.state().join("folder/orphans")).unwrap();
    let kept: String = orphans
        .map(|e| fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    assert!(kept.contains("say queued"), "{kept:?}");
}

#[test]
fn late_draft_append_stays_with_the_first_session() {
    let mut f = Folder::serving();
    let dir = f.agents().join("review");
    fs::create_dir(&dir).unwrap();
    wait_until("draft", || f.read("review/inbox").is_some());
    fs::write(dir.join("folder"), f.work.to_str().unwrap()).unwrap();
    let mut held = fs::OpenOptions::new()
        .append(true)
        .open(dir.join("inbox"))
        .unwrap();
    writeln!(held, "say first").unwrap();
    let started = Instant::now();
    while !dir.is_symlink() {
        assert!(
            started.elapsed() < Duration::from_secs(45),
            "draft failed to launch: {:?}, {:?}, {:?}",
            f.read("review/status"),
            f.received(),
            fs::read_to_string(f.home().join("serve.err"))
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let id = f.received()[0].session.clone();
    let n = fs::read_link(&dir).unwrap();
    wait_until("the named agent's number", || {
        cones::folder::files::load(&f.state()).unwrap().number(&id)
            == Some(n.to_str().unwrap().parse().unwrap())
    });
    f.stop_serve();
    assert!(
        f.cones(&["folder", "stop", n.to_str().unwrap()])
            .status
            .success()
    );
    writeln!(held, "say late").unwrap();
    drop(held);
    f.start_serve();
    let started = Instant::now();
    while f.received().len() < 2 {
        assert!(
            started.elapsed() < Duration::from_secs(45),
            "late append failed: {:?}, {:?}, {:?}, {:?}",
            journal(&f, &id),
            f.read("review/status"),
            fs::read_to_string(f.home().join("serve.err")),
            fs::read_dir(f.state().join("folder/taken"))
                .unwrap()
                .flatten()
                .map(|e| e.file_name())
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(received(&f, &id), ["say late"]);
    assert_eq!(f.received().len(), 2);
}

#[test]
fn opencode_report_without_transcript_uses_the_native_database() {
    use fs2::FileExt;
    use serde_json::{Value, json};
    let mut f = Folder::serving();
    f.stop_serve();
    let jobs = f.home().join("jobs.yaml");
    fs::write(
        &jobs,
        fs::read_to_string(&jobs)
            .unwrap()
            .replace("opencode_enabled: false", "opencode_enabled: true"),
    )
    .unwrap();
    let hosts = f.state().join("terminals");
    let inbox = hosts.join("notes");
    fs::create_dir_all(&inbox).unwrap();
    let id = uuid::Uuid::new_v4();
    let lock = fs::File::create(hosts.join(format!("{id}.lock"))).unwrap();
    lock.lock_exclusive().unwrap();
    fs::write(hosts.join(format!("{id}.json")), json!({
        "id":id.to_string(), "socket":hosts.join("unused"), "what":"opencode", "notes":inbox,
        "session":{"harness":"opencode","session_id":"ses_test","pid":99999,"cwd":f.work,"state":"idle"}
    }).to_string()).unwrap();
    let data = f.home().join("data");
    fs::create_dir_all(data.join("opencode")).unwrap();
    let db = data.join("opencode/opencode.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        r#"CREATE TABLE session(id, directory);
        CREATE TABLE message(id, session_id, time_created, data);
        CREATE TABLE part(id, message_id, session_id, data);
        INSERT INTO message VALUES(1,'ses_test',1,'{"role":"user"}');
        INSERT INTO part VALUES(1,1,'ses_test','{"type":"text","text":"same"}');"#,
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session VALUES('ses_test',?)",
        [f.work.to_str().unwrap()],
    )
    .unwrap();
    let child = f
        .command(&["folder", "send", "ses_test", "same"])
        .env("XDG_DATA_HOME", &data)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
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
    assert_eq!(body, json!({"session":"ses_test", "text":"same"}));
    fs::remove_file(&file).unwrap();
    conn.execute_batch(
        r#"INSERT INTO message VALUES(2,'ses_test',2,'{"role":"user"}');
        INSERT INTO part VALUES(2,2,'ses_test','{"type":"text","text":"same"}');"#,
    )
    .unwrap();
    fs::write(file.with_extension("tmp"), "{}").unwrap();
    fs::rename(file.with_extension("tmp"), file.with_extension("done")).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let agents = cones::folder::files::load(&f.state()).unwrap();
    let (session, _) = agents.find("99999").unwrap();
    let record = f.state().join("folder/notes").join(session).join("1.json");
    let read = || serde_json::from_slice::<Value>(&fs::read(&record).unwrap()).unwrap();
    assert_eq!(read()["phase"]["Sent"]["offset"], 1);
    assert_eq!(read()["source"]["path"], json!(db));
    let mut service = f.command(&["folder", "serve"]);
    service.env("XDG_DATA_HOME", data);
    f.start_service(service);
    wait_until("the second message as receipt", || {
        read()["read_through"] == 2
    });
    assert_eq!(journal(&f, session)[0].phase, Phase::Sent { offset: 1 });
}

#[cfg(debug_assertions)]
#[test]
fn incomplete_scan_keeps_a_writer_linked() {
    let mut f = Folder::serving();
    let (id, n) = ready(&f);
    f.stop_serve();
    let mut held = fs::OpenOptions::new()
        .append(true)
        .open(f.agents().join(&n).join("inbox"))
        .unwrap();
    writeln!(held, "say held").unwrap();
    let mut service = f.command(&["folder", "serve"]);
    service.env(
        "CONES_TEST_UNREADABLE_WRITER",
        std::process::id().to_string(),
    );
    f.start_service(service);
    wait_until("first pickup", || {
        f.last_answer(&id).as_deref() == Some("held")
    });
    append(&f, &n, "say barrier\n");
    wait_until("another pass", || {
        f.last_answer(&id).as_deref() == Some("barrier")
    });
    writeln!(held, "say late").unwrap();
    drop(held);
    wait_until("late append", || {
        f.last_answer(&id).as_deref() == Some("late")
    });
    assert_eq!(received(&f, &id), ["say held", "say barrier", "say late"]);
}

/// `result` tells the reader to run `wait` while an inbox note runs. That `wait` gives the
/// running turn's answer, not the caller's earlier one, which was there before the note.
#[test]
fn wait_after_an_inbox_note_waits_for_it() {
    let f = Folder::serving();
    let (id, n) = ready(&f);
    let out = f.cones(&["folder", "send", &n, "say ping"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let out = f.cones(&["folder", "wait", &n]);
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ping");
    append(&f, &n, "wait 1\nsay second\n");
    wait_until("the inbox note delivered", || {
        journal(&f, &id)
            .iter()
            .any(|r| r.text.contains("say second") && matches!(r.phase, Phase::Sent { .. }))
    });
    let out = f.cones(&["folder", "wait", "-t", "30", &n]);
    assert_eq!(
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).trim()
        ),
        (Some(0), "second"),
        "{}",
        stderr(&out)
    );
}

/// Claude that bypasses prompts without `crossSessionInbound: accept` holds a note for its user's
/// approval: mail and the ledger say held until the approved note arrives, then delivered.
#[test]
fn a_held_note_is_held_until_its_user_approves_it() {
    let mut f = Folder::new();
    let jobs = f.home().join("jobs.yaml");
    let config = fs::read_to_string(&jobs).unwrap().replace(
        "defaults:\n",
        "defaults:\n  claude_skip_permissions: true\n",
    );
    fs::write(&jobs, config).unwrap();
    fs::write(f.claude().join("settings.json"), "{}").unwrap();
    f.start_serve();
    let (id, n) = ready(&f);
    let calls = fs::read_to_string(f.home().join("claude-calls.jsonl")).unwrap();
    assert!(calls.contains("--dangerously-skip-permissions"), "{calls}");
    let out = f.cones(&["folder", "send", &n, "say held"]);
    assert!(out.status.success(), "{}", stderr(&out));
    wait_until("mail says the note is held", || {
        f.read(&format!("{n}/mail")).is_some_and(|m| {
            m.contains(", held: the agent waits for you to approve it\nsay held\n")
        })
    });
    assert!(
        f.read(&format!("{n}/status"))
            .unwrap()
            .starts_with("needs you: approve message from another session"),
    );
    let out = f.cones(&["folder", "wait", &n]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let notes = journal(&f, &id);
    assert_eq!(notes.len(), 1);
    assert!(notes[0].held && matches!(notes[0].phase, Phase::Sent { .. }));

    fs::write(f.home().join("fake-approve"), "").unwrap();
    wait_until("the approved note's answer", || {
        f.last_answer(&id).as_deref() == Some("held")
    });
    wait_until("mail says delivered", || {
        f.read(&format!("{n}/mail"))
            .is_some_and(|m| m.contains(", delivered\nsay held\n") && !m.contains("held:"))
    });
    let notes = journal(&f, &id);
    assert!(!notes[0].held && matches!(notes[0].phase, Phase::Sent { .. }));
    assert_eq!(f.read(&format!("{n}/inbox.unsent")), None);
}
