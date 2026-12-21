//! The folder's files and inbox (piece 4), end to end on `crate::folder_common::Folder`: the
//! fake Claude's received log, the files under `~/agents` and `STATE_DIR/folder/agents.json`.
#![cfg(target_os = "macos")]
use crate::folder_common::{Folder, stderr, stdout, wait_until};
use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const WORDS: &[&str] = &["starting", "working", "idle", "gone", "draft"];

/// The folder number of `session`, from the folder's own record.
fn number(f: &Folder, session: &str) -> String {
    let mut found = None;
    wait_until("its number", || {
        let text = fs::read_to_string(f.state().join("folder/agents.json")).unwrap_or_default();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        found = v["agents"][session]["number"].as_u64();
        found.is_some() && f.read(&format!("{}/inbox", found.unwrap())).is_some()
    });
    found.unwrap().to_string()
}

/// A fake Claude that answered `prompt`, and its number once its folder is there.
fn ready(f: &Folder, prompt: &str) -> (String, String) {
    let id = f.launch(prompt);
    let n = number(f, &id);
    wait_until("its first answer in result", || {
        f.read(&format!("{n}/status"))
            .is_some_and(|s| s.starts_with("idle"))
    });
    (id, n)
}

fn append(f: &Folder, n: &str, text: &str) {
    fs::OpenOptions::new()
        .append(true)
        .open(f.agents().join(n).join("inbox"))
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

/// How often each line starting with `prefix` reached `session`, over every message it took.
fn lines(f: &Folder, session: &str, prefix: &str) -> HashMap<String, usize> {
    let mut seen = HashMap::new();
    for r in f.received().into_iter().filter(|r| r.session == session) {
        for line in r.text.lines().filter(|l| l.starts_with(prefix)) {
            *seen.entry(line.to_owned()).or_default() += 1;
        }
    }
    seen
}

#[test]
fn files_never_wait() {
    let f = Folder::serving();
    let (id, n) = ready(&f, "say ready");
    append(&f, &n, &format!("say {}END\n", "a".repeat(60000)));
    wait_until("the first answer", || {
        f.read(&format!("{n}/result"))
            .is_some_and(|r| r.contains("END"))
    });
    let hint = format!(
        "working: to wait for the answer run: {}/wait {n}\n",
        f.agents().canonicalize().unwrap().display()
    );
    let changer = {
        let inbox = f.agents().join(&n).join("inbox");
        std::thread::spawn(move || {
            for c in "bcdef".chars() {
                let note = format!("wait 1\nsay {}END\n", c.to_string().repeat(60000));
                fs::OpenOptions::new()
                    .append(true)
                    .open(&inbox)
                    .unwrap()
                    .write_all(note.as_bytes())
                    .unwrap();
                std::thread::sleep(Duration::from_millis(2500));
            }
        })
    };
    let (mut reads, mut seen) = (0, std::collections::HashSet::new());
    while !changer.is_finished() {
        for file in ["ps", "help", "status", "result", "mail", "log", "inbox"] {
            let path = match file {
                "ps" | "help" => file.to_owned(),
                _ => format!("{n}/{file}"),
            };
            let began = Instant::now();
            let text = f
                .read(&path)
                .unwrap_or_else(|| panic!("{path} was missing"));
            assert!(began.elapsed() < Duration::from_secs(1), "{path} waited");
            match file {
                "status" => {
                    let first = text.lines().next().unwrap_or_default().to_owned();
                    assert!(WORDS.contains(&first.as_str()), "half a status: {text:?}");
                    assert!(text.lines().any(|l| l.starts_with("updated ")), "{text:?}");
                    seen.insert(first);
                }
                "result" => {
                    let body = text.trim_end_matches('\n');
                    let whole = text == hint
                        || (body.len() == 60003
                            && body.ends_with("END")
                            && body[..60000]
                                .chars()
                                .all(|c| c == body.as_bytes()[0] as char));
                    assert!(
                        whole,
                        "half a result: {} bytes, {:?}",
                        text.len(),
                        &text[..40.min(text.len())]
                    );
                }
                "ps" => assert!(
                    text.lines()
                        .last()
                        .is_some_and(|l| l.starts_with("written ")),
                    "half a ps: {text:?}"
                ),
                _ => {}
            }
            reads += 1;
        }
    }
    assert!(reads > 200, "{reads} reads");
    assert!(
        seen.contains("working") && seen.contains("idle"),
        "{seen:?}"
    );
    assert_eq!(lines(&f, &id, "say f").len(), 1);
}

#[test]
fn result_says_how_to_wait() {
    let f = Folder::serving();
    let (_, n) = ready(&f, "say before");
    append(&f, &n, "wait 2\nsay after\n");
    let wait = f.agents().canonicalize().unwrap().join("wait");
    let hint = format!(
        "working: to wait for the answer run: {} {n}\n",
        wait.display()
    );
    wait_until("the hint in result", || {
        f.read(&format!("{n}/result")).as_deref() == Some(hint.as_str())
    });
    assert!(
        f.read(&format!("{n}/status"))
            .unwrap()
            .starts_with("working")
    );
    // The hint works from any folder. Needs piece 5's `wait` script.
    let out = Command::new(&wait)
        .arg(&n)
        .current_dir("/")
        .env("HOME", f.home())
        .output()
        .unwrap();
    assert_eq!(stdout(&out), "after", "{}", stderr(&out));
}

#[test]
fn log_grows_in_place() {
    let f = Folder::serving();
    let (_, n) = ready(&f, "say one");
    wait_until("the log", || {
        f.read(&format!("{n}/log"))
            .is_some_and(|l| l.contains("one"))
    });
    let file = f.agents().join(&n).join("log");
    let inode = fs::metadata(&file).unwrap().ino();
    let before = f.read(&format!("{n}/log")).unwrap();
    let mut tail = Command::new("tail")
        .arg("-f")
        .arg(&file)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = tail.stdout.take().unwrap();
    append(&f, &n, "say from-the-tail\n");
    let got = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let reader = {
        let got = got.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(k) = out.read(&mut buf) {
                if k == 0 {
                    break;
                }
                got.lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buf[..k]));
            }
        })
    };
    wait_until("tail -f to show the answer", || {
        got.lock().unwrap().contains("\nfrom-the-tail")
    });
    let _ = tail.kill();
    let _ = tail.wait();
    let _ = reader.join();
    let after = f.read(&format!("{n}/log")).unwrap();
    assert!(after.starts_with(&before), "it was not only added to");
    assert_eq!(fs::metadata(&file).unwrap().ino(), inode);
}

#[test]
fn log_is_capped() {
    let f = Folder::serving();
    let (_, n) = ready(&f, "say one");
    let file = f.agents().join(&n).join("log");
    wait_until("the log", || {
        fs::read_to_string(&file).is_ok_and(|l| l.contains("one"))
    });
    let inode = fs::metadata(&file).unwrap().ino();
    let mut size = 0;
    let mut cut = false;
    for i in 0..20 {
        append(&f, &n, &format!("long 20000\nsay end-{i}.\n"));
        let end = format!("end-{i}.");
        wait_until("the end of the log", || {
            fs::read_to_string(&file)
                .is_ok_and(|l| l[l.len().saturating_sub(3000)..].contains(&end))
        });
        let now = fs::metadata(&file).unwrap().len();
        if now < size {
            cut = true;
            break;
        }
        size = now;
    }
    assert!(cut, "the log has {} KB and nothing was cut", size >> 10);
    let text = fs::read_to_string(&file).unwrap();
    let first = text.lines().next().unwrap();
    let path = first
        .split_whitespace()
        .find(|w| w.ends_with(".jsonl)"))
        .map(|w| w.trim_end_matches(')'))
        .unwrap_or_else(|| panic!("the first line does not say where the transcript is: {first}"));
    assert!(Path::new(path).exists(), "{path}");
    assert_eq!(
        fs::metadata(&file).unwrap().ino(),
        inode,
        "replaced, so tail -f would stop"
    );
    append(&f, &n, "say after-the-cut\n");
    wait_until("it to go on growing", || {
        fs::read_to_string(&file).is_ok_and(|l| l[l.len() - 300..].contains("after-the-cut"))
    });
}

#[test]
fn notes_by_echo() {
    let f = Folder::serving();
    let (id, n) = ready(&f, "say ready");
    let script = format!(
        "for i in $(seq 50); do (for j in $(seq 20); do echo \"say n-$i-$j.\" >> {n}/inbox; done) & done; wait"
    );
    let out = Command::new("bash")
        .args(["-c", &script])
        .current_dir(f.agents())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    wait_until("every note", || lines(&f, &id, "say n-").len() == 1000);
    let got = lines(&f, &id, "say n-");
    assert!(got.values().all(|c| *c == 1), "a note twice");
    wait_until("an empty inbox", || {
        f.read(&format!("{n}/inbox")).as_deref() == Some("")
    });
    // A long one, which takes many writes, is still one note.
    let long = format!("say {}", "y".repeat(300000));
    let out = Command::new("bash")
        .args([
            "-c",
            &format!("python3 -c \"print('say ' + 'y' * 300000)\" >> {n}/inbox"),
        ])
        .current_dir(f.agents())
        .output()
        .unwrap();
    assert!(out.status.success());
    wait_until("the long note, whole", || {
        lines(&f, &id, "say y") == HashMap::from([(long.clone(), 1)])
    });
}

#[test]
fn notes_are_quick() {
    // Also with a zombie around, as there often is: a process that ended and that nobody reaped.
    let f = Folder::serving();
    let (id, n) = ready(&f, "say ready");
    let mut zombie = None;
    for round in 0..2 {
        std::thread::sleep(Duration::from_millis(500));
        for i in 0..3 {
            let note = format!("say quick-{i}-{round}");
            let began = Instant::now();
            append(&f, &n, &format!("{note}\n"));
            wait_until("the note", || lines(&f, &id, &note).contains_key(&note));
            assert!(
                began.elapsed() < Duration::from_secs(2),
                "{note} took {:?}",
                began.elapsed()
            );
        }
        zombie = Some(Command::new("/usr/bin/true").spawn().unwrap());
    }
    drop(zombie);
}

#[test]
fn a_writer_who_holds_on() {
    let mut f = Folder::serving();
    let (id, n) = ready(&f, "say ready");
    let mut held = fs::OpenOptions::new()
        .append(true)
        .open(f.agents().join(&n).join("inbox"))
        .unwrap();
    let write = |f: &Folder, held: &mut fs::File, what: &str| {
        let note = format!("say hold-{what}.");
        held.write_all(format!("{note}\n").as_bytes()).unwrap();
        wait_until(&note, || lines(f, &id, &note).contains_key(&note));
    };
    write(&f, &mut held, "at first");
    write(&f, &mut held, "after the pickup");
    f.stop_serve();
    held.write_all(b"say hold-meanwhile.\n").unwrap();
    f.start_serve();
    write(&f, &mut held, "after a restart");
    let out = f.cones(&["stop", &id]);
    assert!(out.status.success(), "{}", stderr(&out));
    // Woken by the note it is sent: piece 2 and 5, after integration.
    write(&f, &mut held, "after it was stopped");
    drop(held);
    let got = lines(&f, &id, "say hold-");
    assert_eq!(got.len(), 5, "{got:?}");
    assert!(got.values().all(|c| *c == 1), "{got:?}");
}

#[test]
fn a_number_already_taken() {
    let mut f = Folder::new();
    let id = f.launch("say ready");
    // Its pid, before the service has seen it.
    let pid = fs::read_dir(f.claude().join("sessions"))
        .unwrap()
        .flatten()
        .find_map(|e| {
            let v: serde_json::Value = serde_json::from_slice(&fs::read(e.path()).ok()?).ok()?;
            (v["sessionId"] == id.as_str()).then(|| v["pid"].as_u64())?
        })
        .unwrap()
        .to_string();
    let mine = f.agents().join(&pid);
    fs::create_dir_all(&mine).unwrap();
    fs::write(f.agents().join(".cones-folder"), "").unwrap();
    let files = [
        ("log", "my log\n"),
        ("inbox", "say mine\n"),
        ("status", "my status\n"),
    ];
    for (name, text) in files {
        fs::write(mine.join(name), text).unwrap();
    }
    f.start_serve();
    let n = number(&f, &id);
    assert_ne!(n, pid, "it took the number of somebody else's folder");
    std::thread::sleep(Duration::from_secs(2));
    for (name, text) in files {
        assert_eq!(fs::read_to_string(mine.join(name)).unwrap(), text, "{name}");
    }
    assert_eq!(fs::read_dir(&mine).unwrap().count(), 3);
    assert!(
        lines(&f, &id, "say mine").is_empty(),
        "it was sent to the agent"
    );
}

#[test]
fn planted_symlinks() {
    let f = Folder::serving();
    let (id, n) = ready(&f, "say first");
    let victims = f.home().join("victims");
    fs::create_dir(&victims).unwrap();
    let names = ["status", "result", "mail", "log", "inbox", "ps", "help"];
    for name in names {
        fs::write(victims.join(name), "say stolen\n").unwrap();
        let at = match name {
            "ps" | "help" => f.agents().join(name),
            _ => f.agents().join(&n).join(name),
        };
        let link = f.home().join("link");
        std::os::unix::fs::symlink(victims.join(name), &link).unwrap();
        fs::rename(&link, at).unwrap();
    }
    for i in 0..3 {
        let out = f.cones(&["send", &id, &format!("x\nsay change {i}")]);
        assert!(out.status.success(), "{}", stderr(&out));
        wait_until("its answer", || {
            f.last_answer(&id).as_deref() == Some(&format!("change {i}"))
        });
        std::thread::sleep(Duration::from_millis(600));
    }
    let changed: Vec<_> = names
        .iter()
        .filter(|n| fs::read_to_string(victims.join(n)).unwrap() != "say stolen\n")
        .collect();
    assert!(changed.is_empty(), "written through the link: {changed:?}");
    assert!(
        lines(&f, &id, "say stolen").is_empty(),
        "another file was read as a note"
    );
    wait_until("its own files to be back", || {
        f.read(&format!("{n}/log"))
            .is_some_and(|l| l.contains("change 2"))
            && f.read(&format!("{n}/result")).as_deref() == Some("change 2\n")
    });
    // The same for a whole folder.
    fs::rename(f.agents().join(&n), f.home().join("away")).unwrap();
    std::os::unix::fs::symlink(&victims, f.agents().join(&n)).unwrap();
    let out = f.cones(&["send", &id, "x\nsay again"]);
    assert!(out.status.success(), "{}", stderr(&out));
    wait_until("its answer", || {
        f.last_answer(&id).as_deref() == Some("again")
    });
    std::thread::sleep(Duration::from_secs(1));
    for name in names {
        assert_eq!(
            fs::read_to_string(victims.join(name)).unwrap(),
            "say stolen\n",
            "{name}"
        );
    }
    assert_eq!(fs::read_dir(&victims).unwrap().count(), names.len());
}

#[test]
fn not_its_own_folder() {
    let f = Folder::new();
    let real = f.home().join("real");
    fs::create_dir(&real).unwrap();
    for linked in [false, true] {
        let _ = fs::remove_dir_all(f.agents());
        let _ = fs::remove_file(f.agents());
        match linked {
            false => fs::create_dir(f.agents()).unwrap(),
            true => std::os::unix::fs::symlink(&real, f.agents()).unwrap(),
        }
        fs::write(f.agents().join("thesis.txt"), "mine").unwrap();
        let mut serve = f
            .command(&["folder", "serve"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let began = Instant::now();
        let code = loop {
            if let Some(code) = serve.try_wait().unwrap() {
                break code;
            }
            if began.elapsed() > Duration::from_secs(8) {
                let _ = serve.kill();
                panic!("it took over a folder that was not its own");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut err = String::new();
        serve
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        assert!(!code.success());
        assert!(err.contains("agents"), "it says which folder: {err}");
        let left: Vec<_> = fs::read_dir(f.agents())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left, ["thesis.txt"]);
        assert_eq!(
            fs::read_to_string(f.agents().join("thesis.txt")).unwrap(),
            "mine"
        );
    }
}

#[test]
fn names() {
    // `start -n`, `fork -n` and their refusals are piece 5's; the links are this piece's.
    let f = Folder::serving();
    let start = |name: &str, text: &str| {
        f.cones(&[
            "folder",
            "start",
            "-n",
            name,
            f.work.to_str().unwrap(),
            text,
        ])
    };
    let out = start("review", "say first");
    assert!(out.status.success(), "{}", stderr(&out));
    let n = stdout(&out);
    wait_until("the name", || {
        fs::read_link(f.agents().join("review")).is_ok_and(|l| l == Path::new(&n))
    });
    assert!(!start("review", "say no").status.success());
    fs::create_dir(f.agents().join("plan")).unwrap();
    wait_until("the draft", || {
        f.read("plan/status")
            .is_some_and(|s| s.starts_with("draft"))
    });
    assert!(!start("plan", "say no").status.success());
    for bad in ["../out", "a/b", "ps", "done", "all", "123", "."] {
        assert!(!start(bad, "say no").status.success(), "{bad}");
    }
    assert!(f.cones(&["folder", "stop", &n]).status.success());
    let out = start("review", "say second");
    assert!(out.status.success(), "{}", stderr(&out));
    let k = stdout(&out);
    wait_until("the name to lead to the new one", || {
        fs::read_link(f.agents().join("review")).is_ok_and(|l| l == Path::new(&k))
    });
}

#[test]
fn drafts() {
    let f = Folder::serving();
    let hand = f.work.join("hand");
    fs::create_dir(&hand).unwrap();
    wait_until("the folder", || f.read("help").is_some());
    let review = f.agents().join("review");
    fs::create_dir(&review).unwrap();
    wait_until("a draft", || {
        f.read("review/status")
            .is_some_and(|s| s.starts_with("draft\n"))
    });
    fs::write(review.join("tool"), "nonsense\n").unwrap();
    wait_until("what is wrong in status", || {
        f.read("review/status")
            .is_some_and(|s| s.contains("nonsense"))
    });
    fs::write(review.join("allow"), "write /tmp\n").unwrap();
    wait_until("rules refused", || {
        f.read("review/status")
            .is_some_and(|s| s.contains("allow: restricted agents"))
    });
    fs::remove_file(review.join("allow")).unwrap();
    fs::write(review.join("tool"), "claude\n").unwrap();
    fs::write(review.join("folder"), format!("{}\n", hand.display())).unwrap();
    append(&f, "review", "say reviewed\n");
    // Started by the service from here on: piece 5, after integration.
    wait_until("it to start", || fs::read_link(&review).is_ok());
    let n = fs::read_link(&review).unwrap();
    wait_until("its folder", || {
        f.read(&format!("{}/status", n.display()))
            .is_some_and(|s| s.contains(&format!("folder  {}", hand.display())))
    });
    fs::create_dir(f.agents().join("other")).unwrap();
    wait_until("a draft", || {
        f.read("other/status")
            .is_some_and(|s| s.starts_with("draft"))
    });
    fs::remove_dir_all(f.agents().join("other")).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        !f.agents().join("other").exists(),
        "a draft that was removed is gone"
    );
}

/// A Claude background job reports `done` after each turn while its process idles for the
/// next: it stays in its folder, idle, and takes `send` and inbox notes.
#[test]
fn a_finished_turn_keeps_claude_reachable() {
    let f = Folder::serving();
    let (id, n) = ready(&f, "say pong");
    let done = f.claude().join(format!("jobs/{}/state.json", &id[..8]));
    assert!(fs::read_to_string(done).unwrap().contains("\"done\""));
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        f.read(&format!("{n}/status"))
            .unwrap()
            .starts_with("idle\n")
    );
    assert!(f.read(&format!("done/{n}/status")).is_none());
    let out = f.cones(&["folder", "send", &n, "say ping"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let out = f.cones(&["folder", "wait", "-t", "10", &n]);
    assert_eq!(
        (stdout(&out), out.status.code()),
        ("ping".into(), Some(0)),
        "{}",
        stderr(&out)
    );
    append(&f, &n, "say inbox\n");
    wait_until("the inbox note's answer", || {
        f.last_answer(&id).as_deref() == Some("inbox")
    });
}
