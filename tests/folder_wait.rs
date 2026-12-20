//! The folder's `wait` for an answer (piece 3), end to end on `crate::folder_common::Folder`:
//! `cones folder send` then `cones folder wait`, against the order-following fake Claude. Each
//! test ends on the answers `wait` printed and the exit codes it gave, which a rerun repeats.
use crate::folder_common::{Folder, stderr, stdout, wait_until};
use serde_json::Value;
use std::{
    fs,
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

/// A fake session that has answered `prompt`, by number.
fn ready(f: &Folder, prompt: &str) -> String {
    let id = f.launch(prompt);
    wait_until("the prompt's answer", || f.last_answer(&id).is_some());
    number(f, &id)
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
    let mut early = waiting(&f, &[&n]);
    std::thread::sleep(Duration::from_millis(1500));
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
        send(&f, &n, &format!("wait 0.8\nsay mine-{i}"));
        let mine = waiting(&f, &[&n]);
        std::thread::sleep(Duration::from_millis(300));
        send(&f, &n, &format!("say next-{i}"));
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
    fs::write(f.home().join("halves"), "2").unwrap();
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
    fs::remove_file(f.home().join("halves")).unwrap();
    fs::write(f.home().join("rest"), "1.5").unwrap();
    send(&f, &n, "count");
    assert_eq!(answered(&f, &n), "3", "the answer to the note before");
}

#[test]
fn wait_for_several() {
    let f = Folder::serving();
    let (slow, quick) = (ready(&f, "say ready"), ready(&f, "say ready"));
    send(&f, &slow, "wait 1.5\nsay slow done");
    send(&f, &quick, "wait 0.5\nsay quick done");
    let (code, out, err) = wait(&f, &[&slow, &quick]);
    assert_eq!(code, 0, "{err}");
    let (q, s) = (
        out.find("quick done").unwrap(),
        out.find("slow done").unwrap(),
    );
    assert!(q < s, "in finishing order: {out}");
    assert!(out.contains(&format!("== {quick}")) && out.contains(&format!("== {slow}")));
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
    let f = Folder::serving();
    let (busy, idle) = (ready(&f, "say ready"), ready(&f, "say ready"));
    send(&f, &busy, "wait 4\nsay late");
    let began = Instant::now();
    let (code, out, _) = wait(&f, &["-t", "1", &busy]);
    let took = began.elapsed();
    assert_eq!(code, 124, "{out}");
    assert!(
        took >= Duration::from_millis(900) && took < Duration::from_secs(3),
        "{took:?}"
    );
    assert!(!out.contains("late"), "{out}");
    send(&f, &idle, "say early");
    let (code, out, _) = wait(&f, &["-t", "1", &idle, &busy]);
    assert_eq!(code, 124);
    assert!(
        out.contains("early"),
        "what did finish is still told: {out}"
    );
    assert_eq!(wait(&f, &["-t", "10", &busy]).1, "late");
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
        let waiter = waiting(&f, &[&n]);
        // The waiter has found its note before the agent ends.
        std::thread::sleep(Duration::from_millis(500));
        if stop {
            let out = f.cones(&["folder", "stop", &n]);
            assert!(out.status.success(), "{}", stderr(&out));
        } else {
            signal(&n, libc::SIGTERM);
        }
        let began = Instant::now();
        let (code, out, err) = ended(waiter);
        assert!(began.elapsed() < Duration::from_secs(5));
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
