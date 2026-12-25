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

/// What the reader of `files_never_wait` saw since the last phase began.
#[derive(Default)]
struct Seen {
    reads: usize,
    status: std::collections::HashSet<String>,
    hint: bool,
    /// The byte of each whole 60,000-byte result read.
    payloads: std::collections::HashSet<char>,
}

/// Each file read whole while a turn is held busy, released and replaced by a large answer:
/// never half a status, result or ps, never a missing file, never a read that waits for the
/// agent. A read that waits stops the reader, and the minute's guard fails the test.
#[test]
fn files_never_wait() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };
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
    let (seen, stop) = (
        Arc::new(Mutex::new(Seen::default())),
        Arc::new(AtomicBool::new(false)),
    );
    let reader = {
        let (seen, stop, agents, n) = (seen.clone(), stop.clone(), f.agents(), n.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                for file in ["ps", "help", "status", "result", "mail", "log", "inbox"] {
                    let path = match file {
                        "ps" | "help" => agents.join(file),
                        _ => agents.join(&n).join(file),
                    };
                    let text = fs::read_to_string(&path)
                        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                    let mut seen = seen.lock().unwrap();
                    match file {
                        "status" => {
                            let first = text.lines().next().unwrap_or_default().to_owned();
                            assert!(WORDS.contains(&first.as_str()), "half a status: {text:?}");
                            assert!(text.lines().any(|l| l.starts_with("updated ")), "{text:?}");
                            seen.status.insert(first);
                        }
                        "result" => {
                            let body = text.trim_end_matches('\n');
                            let byte = body.as_bytes().first().map(|b| *b as char);
                            let whole = body.len() == 60003
                                && body.ends_with("END")
                                && body[..60000].chars().all(|c| Some(c) == byte);
                            assert!(
                                text == hint || whole,
                                "half a result: {} bytes, {:?}",
                                text.len(),
                                &text[..40.min(text.len())]
                            );
                            seen.hint |= text == hint;
                            if whole {
                                seen.payloads.insert(byte.unwrap());
                            }
                        }
                        "ps" => assert!(
                            text.lines()
                                .last()
                                .is_some_and(|l| l.starts_with("written ")),
                            "half a ps: {text:?}"
                        ),
                        _ => {}
                    }
                    seen.reads += 1;
                }
            }
        })
    };
    let watch = |what: &str, done: &dyn Fn(&Seen) -> bool| {
        wait_until(what, || {
            assert!(!reader.is_finished(), "the reader stopped: see its panic");
            done(&seen.lock().unwrap())
        });
    };
    for c in ['b', 'c'] {
        let gate = format!("gate-{c}");
        append(
            &f,
            &n,
            &format!("hold {gate}\nsay {}END\n", c.to_string().repeat(60000)),
        );
        f.held(&gate);
        *seen.lock().unwrap() = Seen::default();
        watch("every file read while it works", &|s| {
            s.status.contains("working") && s.hint && s.reads >= 7
        });
        // Every file is read again from the release on: idle and the answer come after it.
        *seen.lock().unwrap() = Seen::default();
        f.release(&gate);
        watch("the whole new answer once it is idle", &|s| {
            s.status.contains("idle") && s.payloads.contains(&c) && s.reads >= 7
        });
    }
    stop.store(true, Ordering::Relaxed);
    reader.join().expect("a read went wrong");
    let last = format!("say {}END", "c".repeat(60000));
    assert_eq!(lines(&f, &id, "say c"), HashMap::from([(last, 1)]));
}

#[test]
fn result_says_how_to_wait() {
    let f = Folder::serving();
    let (_, n) = ready(&f, "say before");
    append(&f, &n, "hold reply\nsay after\n");
    let wait = f.agents().canonicalize().unwrap().join("wait");
    let hint = format!(
        "working: to wait for the answer run: {} {n}\n",
        wait.display()
    );
    wait_until("the hint and working status", || {
        f.read(&format!("{n}/result")).as_deref() == Some(hint.as_str())
            && f.read(&format!("{n}/status"))
                .is_some_and(|s| s.starts_with("working"))
    });
    // The hint works from any folder, while the answer is still pending.
    let chosen = f.home().join("chosen");
    let child = Command::new(&wait)
        .arg(&n)
        .current_dir("/")
        .env("HOME", f.home())
        .env("CONES_TEST_WAITING", &chosen)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until("wait to choose the note", || chosen.exists());
    f.release("reply");
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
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

/// A short note written and closed is taken on the first look, with no quiet period: also
/// with a zombie around, as there often is, a process that ended and that nobody reaped. The
/// service is down, so the one call to `taken` is the only look. Restarted, it hands each
/// note out once, to the agent that owns the inbox.
#[test]
fn notes_are_quick() {
    let mut f = Folder::serving();
    let (id, n) = ready(&f, "say ready");
    f.stop_serve();
    let mut keys = Vec::new();
    for zombie in [false, true] {
        let mut child = zombie.then(|| {
            let child = Command::new("/usr/bin/true").spawn().unwrap();
            // Until it has exited, still unreaped.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let waited = unsafe {
                libc::waitid(
                    libc::P_PID,
                    child.id(),
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            assert_eq!(waited, 0, "{}", std::io::Error::last_os_error());
            child
        });
        let note = format!("say quick-{zombie}");
        append(&f, &n, &format!("{note}\n"));
        let taken = cones::folder::taken(&f.agents(), &f.state()).unwrap();
        let mine = taken
            .iter()
            .find(|p| p.text == note)
            .unwrap_or_else(|| panic!("not taken at the first look: {:?}", keys));
        assert_eq!(mine.session_id, id);
        assert!(!mine.key.is_empty());
        // What was taken before stays taken under the same key until it is handed out.
        let mut all: Vec<_> = taken.iter().map(|p| p.key.clone()).collect();
        all.sort();
        keys.push(mine.key.clone());
        let mut want = keys.clone();
        want.sort();
        assert_eq!(all, want);
        if let Some(child) = &mut child {
            child.wait().unwrap();
        }
    }
    f.start_serve();
    for zombie in [false, true] {
        let note = format!("say quick-{zombie}");
        wait_until(&note, || lines(&f, &id, &note).contains_key(&note));
    }
    f.pass();
    assert_eq!(
        lines(&f, &id, "say quick-"),
        HashMap::from([("say quick-false".into(), 1), ("say quick-true".into(), 1)])
    );
}

/// One descriptor stays open across a pickup, a restart, a stop and the wake that follows:
/// every line written through it arrives once, in order, at the conversation it was for.
#[test]
fn a_writer_who_holds_on() {
    let mut f = Folder::serving();
    let (id, n) = ready(&f, "say ready");
    let mut held = fs::OpenOptions::new()
        .append(true)
        .open(f.agents().join(&n).join("inbox"))
        .unwrap();
    let got = |f: &Folder, note: &str| lines(f, &id, note).contains_key(note);
    let write = |f: &Folder, held: &mut fs::File, what: &str| {
        let note = format!("say hold-{what}.");
        held.write_all(format!("{note}\n").as_bytes()).unwrap();
        wait_until(&note, || got(f, &note));
    };
    write(&f, &mut held, "at first");
    write(&f, &mut held, "after the pickup");
    f.stop_serve();
    held.write_all(b"say hold-meanwhile.\n").unwrap();
    f.start_serve();
    wait_until("the note written while it was down", || {
        got(&f, "say hold-meanwhile.")
    });
    write(&f, &mut held, "after a restart");
    f.answered(&id, "hold-after a restart.");
    let out = f.cones(&["stop", &id]);
    assert!(out.status.success(), "{}", stderr(&out));
    let pid: i32 = n.parse().unwrap();
    wait_until("the agent to end and its folder to move to done", || {
        (unsafe { libc::kill(pid, 0) }) != 0 && f.read(&format!("done/{n}/inbox")).is_some()
    });
    // Woken by the note it is sent: piece 2 and 5, after integration.
    write(&f, &mut held, "after it was stopped");
    wait_until("a new process for the same conversation", || {
        fs::read_dir(f.claude().join("sessions"))
            .into_iter()
            .flatten()
            .filter_map(|e| fs::read_to_string(e.ok()?.path()).ok())
            .filter_map(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .any(|v| {
                v["sessionId"] == id.as_str()
                    && v["pid"]
                        .as_i64()
                        .is_some_and(|p| p as i32 != pid && unsafe { libc::kill(p as i32, 0) } == 0)
            })
    });
    drop(held);
    f.pass();
    let order: Vec<String> = f
        .received()
        .into_iter()
        .filter(|r| r.session == id)
        .flat_map(|r| {
            r.text
                .lines()
                .filter(|l| l.starts_with("say hold-"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(
        order,
        [
            "at first",
            "after the pickup",
            "meanwhile",
            "after a restart",
            "after it was stopped"
        ]
        .map(|w| format!("say hold-{w}."))
    );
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
    f.pass();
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
    }
    f.pass();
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
    f.pass();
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
    let right = format!(
        "draft\nname    review\ntool    claude\nfolder  {}\nmodel   \n",
        hand.display()
    );
    wait_until("the corrected settings in status", || {
        f.read("review/status").as_deref() == Some(right.as_str())
    });
    append(&f, "review", "say reviewed\n");
    // Started by the service from here on: piece 5, after integration.
    wait_until("it to start", || fs::read_link(&review).is_ok());
    let n = fs::read_link(&review).unwrap();
    assert!(n.to_str().unwrap().parse::<u32>().is_ok(), "{n:?}");
    wait_until("its folder", || {
        f.read(&format!("{}/status", n.display()))
            .is_some_and(|s| s.contains(&format!("folder  {}", hand.display())))
    });
    // One launch, with the note as its prompt, working in the draft's folder.
    let got = f.received();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(
        (got[0].via.as_str(), got[0].text.as_str()),
        ("prompt", "say reviewed")
    );
    let cwd = fs::read_dir(f.claude().join("sessions"))
        .unwrap()
        .filter_map(|e| fs::read_to_string(e.ok()?.path()).ok())
        .filter_map(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .find(|v| v["sessionId"] == got[0].session.as_str())
        .and_then(|v| v["cwd"].as_str().map(str::to_owned));
    assert_eq!(cwd.as_deref(), hand.to_str());
    fs::create_dir(f.agents().join("other")).unwrap();
    wait_until("a draft", || {
        f.read("other/status")
            .is_some_and(|s| s.starts_with("draft"))
    });
    fs::remove_dir_all(f.agents().join("other")).unwrap();
    f.pass();
    assert!(
        f.agents().join("other").symlink_metadata().is_err(),
        "a draft that was removed is gone"
    );
}

/// A Claude background job reports `done` after each turn while its process idles for the
/// next: it stays in its folder, idle, and takes `send` and inbox notes.
#[test]
fn a_finished_turn_keeps_claude_reachable() {
    let f = Folder::serving();
    let (id, n) = ready(&f, "say pong");
    f.answered(&id, "pong");
    f.pass();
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
