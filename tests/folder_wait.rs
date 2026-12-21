//! The folder's `wait` for an answer (piece 3), end to end on `crate::folder_common::Folder`:
//! `cones folder send` then `cones folder wait`, against the order-following fake Claude. Each
//! test ends on the answers `wait` printed and the exit codes it gave, which a rerun repeats.
use crate::folder_common::{Folder, stderr, stdout, wait_until};
use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    process::Stdio,
    time::{Duration, Instant},
};

/// The folder number of fake session `id`: the pid its registry record names.
fn number(f: &Folder, id: &str) -> String {
    let mut found = None;
    wait_until("the session's registry record", || {
        found = fs::read_dir(f.claude().join("sessions"))
            .into_iter()
            .flatten()
            .filter_map(|e| fs::read_to_string(e.ok()?.path()).ok())
            .filter_map(|s| serde_json::from_str::<Value>(&s).ok())
            .find(|v| v["sessionId"] == id)
            .and_then(|v| v["pid"].as_u64());
        found.is_some()
    });
    found.unwrap().to_string()
}

/// A fake session that has answered `prompt`, by number. The registry names its pid before
/// the service reserves that number, and a command only takes a reserved one.
fn ready(f: &Folder, prompt: &str) -> String {
    let id = f.launch(prompt);
    wait_until("the prompt's answer", || f.last_answer(&id).is_some());
    let n = number(f, &id);
    wait_until("its number reserved", || {
        let text = fs::read_to_string(f.state().join("folder/agents.json")).unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or_default();
        v["agents"][&id]["number"].as_u64().map(|k| k.to_string()) == Some(n.clone())
    });
    n
}

fn send(f: &Folder, n: &str, text: &str) {
    let out = f.cones(&["folder", "send", n, text]);
    assert!(out.status.success(), "send {text:?}: {}", stderr(&out));
}

/// `cones folder wait ARGS`: exit code, stdout, stderr.
fn wait(f: &Folder, args: &[&str]) -> (i32, String, String) {
    let out = f.cones(&[&["folder", "wait"], args].concat());
    (out.status.code().unwrap_or(-1), stdout(&out), stderr(&out))
}

fn answered(f: &Folder, n: &str) -> String {
    let (code, out, err) = wait(f, &[n]);
    assert_eq!(code, 0, "{out}\n{err}");
    out
}

fn tell(f: &Folder, n: &str, text: &str) -> String {
    send(f, n, text);
    answered(f, n)
}

/// A `wait` started now, to end later.
fn waiting(f: &Folder, args: &[&str]) -> std::process::Child {
    f.command(&[&["folder", "wait"], args].concat())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// A `wait` started now that has chosen the note of each of its `targets`, so a later note
/// is not the one it waits for.
fn waiting_chosen(f: &Folder, args: &[&str], targets: usize) -> std::process::Child {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static WAITERS: AtomicUsize = AtomicUsize::new(0);
    let chosen = f.home().join(format!(
        "waiter-{}",
        WAITERS.fetch_add(1, Ordering::Relaxed)
    ));
    let child = f
        .command(&[&["folder", "wait"], args].concat())
        .env("CONES_TEST_WAITING", &chosen)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until("the waiter to choose its notes", || {
        fs::read_to_string(&chosen).is_ok_and(|t| t.lines().count() == targets)
    });
    child
}

fn ended(child: std::process::Child) -> (i32, String, String) {
    let out = child.wait_with_output().unwrap();
    (out.status.code().unwrap_or(-1), stdout(&out), stderr(&out))
}

fn signal(n: &str, sig: i32) {
    unsafe { libc::kill(n.parse().unwrap(), sig) };
}

/// Never the answer before: the notes are the same text, so only their place tells them apart.
#[test]
fn send_then_wait() {
    let f = Folder::serving();
    let n = ready(&f, "count");
    for i in 2..8 {
        assert_eq!(tell(&f, &n, "count"), i.to_string(), "note {i}");
    }
    // Also while it is still busy with the note before.
    send(&f, &n, "wait 0.7\ncount");
    send(&f, &n, "count");
    assert_eq!(answered(&f, &n), "9");
}

/// Waiting starts while the agent is frozen holding the note and the service restarts.
#[test]
fn waits_through_a_restart() {
    let mut f = Folder::serving();
    let n = ready(&f, "count");
    assert_eq!(tell(&f, &n, "count"), "2");
    signal(&n, libc::SIGSTOP);
    send(&f, &n, "count");
    f.stop_serve();
    f.start_serve();
    // The agent is frozen, so an answer before it goes on can only be the one before: "2".
    let mut early = waiting_chosen(&f, &[&n], 1);
    let before = early.try_wait().unwrap();
    signal(&n, libc::SIGCONT);
    assert!(before.is_none(), "it answered before the agent did");
    assert_eq!(ended(early), (0, "3".into(), String::new()));
    send(&f, &n, "wait 1.5\ncount");
    f.stop_serve();
    f.start_serve();
    assert_eq!(answered(&f, &n), "4");
}

/// Another note comes right behind: each answer goes to who waited for it.
#[test]
fn waits_for_its_own_answer() {
    let f = Folder::serving();
    let n = ready(&f, "say ready");
    for i in 0..3 {
        let gate = format!("gate-{i}");
        send(&f, &n, &format!("hold {gate}\nsay mine-{i}"));
        f.held(&gate);
        let mine = waiting_chosen(&f, &[&n], 1);
        send(&f, &n, &format!("say next-{i}"));
        f.release(&gate);
        assert_eq!(ended(mine).1, format!("mine-{i}"), "try {i}");
        assert_eq!(answered(&f, &n), format!("next-{i}"));
    }
}

/// The note goes out while the agent is in the middle of writing down an equal one, so the
/// saved offset falls inside that record.
#[test]
fn half_a_line() {
    let f = Folder::serving();
    let n = ready(&f, "count");
    // The agent stops halfway through writing the note down until this file goes.
    fs::write(f.home().join("halves"), "").unwrap();
    send(&f, &n, "count");
    let transcript = fs::read_dir(f.claude().join("projects"))
        .unwrap()
        .flat_map(|d| fs::read_dir(d.unwrap().path()).unwrap())
        .map(|e| e.unwrap().path())
        .next()
        .unwrap();
    wait_until("half a line", || {
        !fs::read_to_string(&transcript).unwrap().ends_with('\n')
    });
    fs::write(f.home().join("rest"), "1.5").unwrap();
    send(&f, &n, "count");
    fs::remove_file(f.home().join("halves")).unwrap();
    assert_eq!(answered(&f, &n), "3", "the answer to the note before");
}

#[test]
fn wait_for_several() {
    let f = Folder::serving();
    let (slow, quick) = (ready(&f, "say ready"), ready(&f, "say ready"));
    signal(&slow, libc::SIGSTOP);
    send(&f, &slow, "say slow done");
    send(&f, &quick, "say quick done");
    let mut child = waiting(&f, &["-t", "15", &slow, &quick]);
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut next = || lines.next().unwrap().unwrap();
    assert!(next().starts_with(&format!("== {quick} ")));
    assert_eq!(next(), "quick done");
    signal(&slow, libc::SIGCONT);
    assert!(next().starts_with(&format!("== {slow} ")));
    assert_eq!(next(), "slow done");
    assert_eq!(ended(child), (0, String::new(), String::new()));
    // One goes wrong: the others are still told.
    let bad = ready(&f, "say ready");
    send(&f, &bad, "wait 0.5\ncrash");
    send(&f, &quick, "say again");
    let (code, out, _) = wait(&f, &[&bad, &quick]);
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains(&format!("== {quick}")) && out.contains("again"),
        "{out}"
    );
    assert!(
        out.contains(&format!("== {bad}")) && out.contains("gone"),
        "{out}"
    );
}

#[test]
fn wait_runs_out() {
    let mut f = Folder::serving();
    let (busy, idle) = (ready(&f, "say ready"), ready(&f, "say ready"));
    f.stop_serve();
    signal(&busy, libc::SIGSTOP);
    send(&f, &busy, "say late");
    // The agent is frozen, so only the timer ends this wait: the upper bound is a guard.
    let began = Instant::now();
    let (code, out, _) = wait(&f, &["-t", "1", &busy]);
    let took = began.elapsed();
    assert_eq!(code, 124, "{out}");
    assert!(
        took >= Duration::from_millis(900) && took < Duration::from_secs(20),
        "{took:?}"
    );
    assert!(!out.contains("late"), "{out}");
    assert_eq!(tell(&f, &idle, "say early"), "early");
    // Long enough for a loaded machine to read the roster before it runs out.
    let (code, out, _) = wait(&f, &["-t", "5", &idle, &busy]);
    assert_eq!(code, 124);
    assert!(
        out.contains("early"),
        "what did finish is still told: {out}"
    );
    signal(&busy, libc::SIGCONT);
    assert_eq!(wait(&f, &["-t", "60", &busy]).1, "late");
}

/// The user started no one, so there is no answer, and it must not look as if there was.
#[test]
fn wait_for_nobody() {
    let f = Folder::serving();
    ready(&f, "say ready");
    let (code, out, err) = wait(&f, &[]);
    assert!(code == 1 || code == 2, "exit {code}: {out}");
    assert!(out.is_empty() && !err.is_empty(), "{out:?} {err:?}");
}

/// An agent started two, and one was gone before it waited: that one is not left out.
#[test]
fn wait_for_one_that_died() {
    let f = Folder::serving();
    let lead = ready(&f, "say ready");
    let cones = format!(
        "{} --jobs {} --state-dir {} folder",
        env!("CARGO_BIN_EXE_cones"),
        f.home().join("jobs.yaml").display(),
        f.state().display()
    );
    let work = f.work.display();
    send(&f, &lead, &format!("run {cones} start {work} 'say fine'"));
    let good = answered(&f, &lead);
    send(&f, &lead, &format!("run {cones} start {work} 'say up'"));
    let bad = answered(&f, &lead);
    // Crashing at once would end it before cones' launch sees it in the roster.
    send(&f, &lead, &format!("run {cones} send {bad} crash"));
    answered(&f, &lead);
    wait_until("the crashed one to end", || {
        (unsafe {
            libc::kill(
                bad.parse()
                    .unwrap_or_else(|_| panic!("not a number: {bad}")),
                0,
            )
        }) != 0
    });
    send(&f, &lead, &format!("run {cones} wait; echo \"exit $?\""));
    let out = answered(&f, &lead);
    assert!(out.ends_with("exit 1"), "{out}");
    assert!(
        out.contains(&format!("== {bad}")) && out.contains(&format!("== {good}")),
        "{out}"
    );
    assert!(out.contains("fine"), "{out}");
}

#[test]
fn wait_says_what_went_wrong() {
    let f = Folder::serving();
    let n = ready(&f, "say ready");
    send(&f, &n, "wait 0.5\ncrash");
    let (code, out, err) = wait(&f, &[&n]);
    assert_eq!(code, 1);
    assert!(format!("{out}{err}").contains("gone"), "{out} {err}");

    let n = ready(&f, "say ready");
    send(&f, &n, "question which database?");
    let (code, out, err) = wait(&f, &[&n]);
    assert_eq!(code, 1);
    assert!(
        out.starts_with("needs you") && out.contains("which database?"),
        "{out} {err}"
    );

    let n = ready(&f, "say fine");
    send(&f, &n, "wait 1\ninterrupt");
    let (code, out, err) = wait(&f, &[&n]);
    assert_eq!(code, 1);
    assert!(format!("{out}{err}").contains("interrupt") && !out.contains("fine"));
    assert_eq!(tell(&f, &n, "say on we go"), "on we go");

    // Stopped, or closed by its user, while somebody waits.
    for stop in [true, false] {
        let n = ready(&f, "say fine");
        send(&f, &n, "wait 20");
        // The waiter has found its note before the agent ends.
        let waiter = waiting_chosen(&f, &[&n], 1);
        if stop {
            let out = f.cones(&["folder", "stop", &n]);
            assert!(out.status.success(), "{}", stderr(&out));
        } else {
            signal(&n, libc::SIGTERM);
        }
        let began = Instant::now();
        let (code, out, err) = ended(waiter);
        // Its turn never ends, so a waiter that missed the end would never return.
        assert!(began.elapsed() < Duration::from_secs(20));
        assert_eq!(code, 1, "{out}");
        assert!(format!("{out}{err}").contains("gone"), "{out} {err}");
    }
}

/// The transcript is replaced after the note's offset, as a compaction might: no old answer
/// is passed off as this one.
#[test]
fn a_rewritten_transcript() {
    let f = Folder::serving();
    let n = ready(&f, "say before");
    send(&f, &n, "wait 1\nsay after");
    let path = fs::read_dir(f.claude().join("projects"))
        .unwrap()
        .flat_map(|d| fs::read_dir(d.unwrap().path()).unwrap())
        .map(|e| e.unwrap().path())
        .next()
        .unwrap();
    let copy = path.with_extension("tmp");
    fs::write(&copy, "").unwrap();
    fs::rename(&copy, &path).unwrap();
    let (code, out, err) = wait(&f, &[&n]);
    assert_eq!(code, 1, "{out}");
    assert!(
        format!("{out}{err}").contains("no longer tell"),
        "{out} {err}"
    );
}

fn transcript(f: &Folder, id: &str) -> std::path::PathBuf {
    cones::fleet::sessions(&f.claude())
        .unwrap()
        .into_iter()
        .find(|r| r.session_id == id)
        .unwrap()
        .transcript_path
        .unwrap()
}

#[test]
fn raw_prompts_with_the_same_offset() {
    let f = Folder::serving();
    let n = ready(&f, "count");
    signal(&n, libc::SIGSTOP);
    send(&f, &n, "count \t");
    send(&f, &n, "count     ");
    signal(&n, libc::SIGCONT);
    assert_eq!(wait(&f, &["-t", "5", &n]), (0, "3".into(), String::new()));
}

#[test]
fn interrupted_launch() {
    let f = Folder::serving();
    let id = f.launch("interrupt");
    let path = transcript(&f, &id);
    wait_until("the interruption", || {
        fs::read_to_string(&path)
            .unwrap()
            .contains("[Request interrupted")
    });
    assert_eq!(
        wait(&f, &["-t", "3", &id]),
        (1, "interrupted".into(), String::new())
    );
}

#[test]
fn settled_background_job() {
    let f = Folder::serving();
    let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    fs::create_dir_all(f.claude().join("sessions")).unwrap();
    let job = f.claude().join("jobs/aaaaaaaa");
    fs::create_dir_all(&job).unwrap();
    for state in ["stopped", "failed"] {
        fs::write(
            job.join("state.json"),
            serde_json::json!({
                "sessionId":id, "state":state, "cwd":f.work, "detail":"test failure"
            })
            .to_string(),
        )
        .unwrap();
        let (code, out, err) = wait(&f, &["-t", "3", id]);
        assert_eq!(code, 1, "{state} {out} {err}");
        assert!(
            out.starts_with(if state == "stopped" { "gone" } else { "failed" }),
            "{state} {out} {err}"
        );
    }
}

/// Four targets whose first prompt is not in their transcript yet share one deadline: one
/// each in turn would take four times as long, which no scheduling slack explains.
#[test]
fn first_prompt_counts_toward_one_deadline() {
    let mut f = Folder::serving();
    f.stop_serve();
    let ids: Vec<String> = (0..4).map(|i| f.launch(&format!("say {i}"))).collect();
    wait_until("every answer", || {
        ids.iter().all(|id| f.last_answer(id).is_some())
    });
    let path = transcript(&f, &ids[0]);
    let bytes = fs::read(&path).unwrap();
    for id in &ids {
        fs::write(transcript(&f, id), "").unwrap();
    }
    let args: Vec<&str> = ["-t", "2"]
        .into_iter()
        .chain(ids.iter().map(String::as_str))
        .collect();
    let began = Instant::now();
    let (code, out, err) = wait(&f, &args);
    assert_eq!(code, 124, "{out} {err}");
    assert!(out.is_empty());
    assert!(
        (Duration::from_millis(1900)..Duration::from_secs(7)).contains(&began.elapsed()),
        "{:?}",
        began.elapsed()
    );
    let child = waiting(&f, &["-t", "60", &ids[0]]);
    fs::write(path, bytes).unwrap();
    assert_eq!(ended(child), (0, "0".into(), String::new()));
}

#[test]
fn an_unread_note_never_returns_another_turn() {
    let mut f = Folder::serving();
    let id = f.launch("say ready");
    let n = number(&f, &id);
    assert_eq!(tell(&f, &n, "say first"), "first");
    wait_until("idle", || {
        f.read(&format!("{n}/status"))
            .is_some_and(|s| s.starts_with("idle"))
    });
    f.stop_serve();
    signal(&n, libc::SIGSTOP);
    send(&f, &n, "say second");
    let path = transcript(&f, &id);
    let mut log = fs::OpenOptions::new().append(true).open(&path).unwrap();
    for body in [
        "say second",
        "<cross-session-message from=\"cones:other\" from-name=\"unknown\">\nsay second\n</cross-session-message>",
    ] {
        writeln!(
            log,
            "{}",
            serde_json::json!({"type":"user","message":{"content": body}})
        )
        .unwrap();
        writeln!(log, "{}", serde_json::json!({"type":"assistant","message":{"content":"another answer","stop_reason":"end_turn"}})).unwrap();
    }
    let mut child = waiting(&f, &["-t", "8", &n]);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        child.try_wait().unwrap().is_none(),
        "matched a terminal or foreign turn"
    );
    let record = f.state().join("folder/notes").join(&id).join("2.json");
    let mut note: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    note["at"]["secs_since_epoch"] = 0.into();
    let tmp = record.with_extension("tmp");
    fs::write(&tmp, note.to_string()).unwrap();
    fs::rename(tmp, record).unwrap();
    f.start_serve();
    wait_until("only the unread note returned", || {
        f.read(&format!("{n}/inbox.unsent")).as_deref() == Some("say second\n")
    });
    for (code, out, err) in [ended(child), wait(&f, &["-t", "3", &n])] {
        assert_eq!(code, 1, "{out} {err}");
        assert!(out.contains("has not read it"), "{out}");
    }
    signal(&n, libc::SIGCONT);
}

#[test]
fn replacement_and_in_place_rewrite_before_wait() {
    for replace in [true, false] {
        let mut f = Folder::serving();
        let id = f.launch("say before");
        wait_until("before", || f.last_answer(&id).is_some());
        f.stop_serve();
        send(&f, &id, "say after");
        wait_until("after", || f.last_answer(&id).as_deref() == Some("after"));
        let path = transcript(&f, &id);
        let log = fs::read_to_string(&path).unwrap();
        if replace {
            let tmp = path.with_extension("tmp");
            fs::write(&tmp, &log).unwrap();
            fs::rename(tmp, &path).unwrap();
        } else {
            fs::write(&path, log.replace("before", "change")).unwrap();
        }
        let (code, out, err) = wait(&f, &["-t", "3", &id]);
        assert_eq!(code, 1, "{out} {err}");
        assert!(out.contains("no longer tell"), "{out}");
    }
}

/// Claude Code 2.1.353 writes its thinking and its answer as two records that both end the
/// turn: `wait` prints the answer, while the turn runs and after it.
#[test]
fn waits_past_the_thinking_record() {
    let f = Folder::serving();
    let id = f.launch("wait 1\nsay pong");
    assert_eq!(
        wait(&f, &["-t", "10", &id]),
        (0, "pong".into(), String::new())
    );
    assert_eq!(
        wait(&f, &["-t", "10", &id]),
        (0, "pong".into(), String::new())
    );
}

/// Claude 2.1.353 writes a note it took as a meta user record from a peer. That record is the
/// receipt: `wait` gives the answer at once, `mail` says delivered, `log` shows the note and
/// nothing goes to `inbox.unsent`.
#[test]
fn a_note_claude_took_is_delivered() {
    let f = Folder::serving();
    let n = ready(&f, "say pong");
    send(&f, &n, "say two");
    // Well under the 60 s after which an unread note counts as lost.
    let (code, out, err) = wait(&f, &["-t", "30", &n]);
    assert_eq!((code, out.as_str()), (0, "two"), "{err}");
    wait_until("mail and log to show the note", || {
        f.read(&format!("{n}/mail"))
            .is_some_and(|m| m.contains(", delivered\nsay two\n"))
            && f.read(&format!("{n}/log"))
                .is_some_and(|l| l.contains("say two"))
    });
    assert_eq!(f.read(&format!("{n}/inbox.unsent")), None);
}
