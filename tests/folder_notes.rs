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
    wait_until("the agent's inbox", || {
        f.read(&format!("{pid}/inbox")).is_some()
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
        wait_until(point, || {
            let notes = journal(&f, &id);
            notes.len() == 1
                && if failed {
                    matches!(notes[0].phase, Phase::Unsent { .. })
                        && f.read(&format!("{n}/inbox.unsent")).as_deref() == Some("say again\n")
                } else {
                    matches!(notes[0].phase, Phase::Sent { .. })
                        && f.last_answer(&id).as_deref() == Some("again")
                }
        });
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
