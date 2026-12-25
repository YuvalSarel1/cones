//! The folder's commands and install (piece 5), end to end on `crate::folder_common::Folder`.
//! `cones folder install` and `uninstall` reach launchd through `tests/fixtures/fake_launchctl.py`,
//! named by `CONES_TEST_LAUNCHCTL`: the real launchctl addresses the user's own domain. Each
//! test ends on the fake Claude's log of what it received, the folder's files or the fake
//! launchd's records.
use crate::folder_common::*;
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

fn launchctl() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_launchctl.py")
}

/// `cones folder ARGS` with the fake launchd.
fn folder(f: &Folder, args: &[&str]) -> Output {
    let mut all = vec!["folder"];
    all.extend(args);
    f.command(&all)
        .env("CONES_TEST_LAUNCHCTL", launchctl())
        .output()
        .unwrap()
}

/// `~/agents/SCRIPT ARGS` that must succeed; what it printed.
fn ok(f: &Folder, script: &str, args: &[&str]) -> String {
    let out = f.script(script, args);
    assert!(
        out.status.success(),
        "{script} {args:?}: {:?} {}",
        out.status,
        stderr(&out)
    );
    stdout(&out)
}

/// It fails at once with the code and one line, `cones: ...`, that says `says`.
fn refused(out: &Output, code: i32, says: &str) {
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(code), "{err}");
    assert!(err.contains(says), "{says:?} is not in {err:?}");
}

/// `start OPTIONS DIR TEXT` in the work folder; its number.
fn start(f: &Folder, options: &[&str], text: &str) -> String {
    let mut all = options.to_vec();
    all.extend([f.work.to_str().unwrap(), text]);
    let n = ok(f, "start", &all);
    assert!(n.chars().all(|c| c.is_ascii_digit()), "start printed {n:?}");
    n
}

/// Started, and done with its first task.
fn ready(f: &Folder, text: &str) -> String {
    let n = start(f, &[], text);
    ok(f, "wait", &[&n]);
    n
}

/// The conversation process `n` had, also after it ended.
fn session(f: &Folder, n: &str) -> String {
    fs::read_to_string(f.claude().join(format!("sessions/{n}.was"))).unwrap()
}

/// What the fake Claude took for one conversation, in order.
fn took(f: &Folder, session: &str) -> Vec<String> {
    f.received()
        .into_iter()
        .filter(|r| r.session == session)
        .map(|r| r.text)
        .collect()
}

fn alive(pid: &str) -> bool {
    unsafe { libc::kill(pid.parse().unwrap(), 0) == 0 }
}

fn up() -> Folder {
    let f = Folder::serving();
    wait_until("the folder", || f.read("help").is_some());
    f
}

#[test]
fn install_refuses_a_folder_that_is_not_its_own() {
    let f = Folder::new();
    // What agentsfs leaves: its marker and its files.
    fs::create_dir(f.agents()).unwrap();
    fs::write(f.agents().join(".agentsfs"), "").unwrap();
    fs::write(f.agents().join("ps"), "theirs").unwrap();
    let out = folder(&f, &["install"]);
    refused(&out, 1, "not made by cones");
    let mut left: Vec<_> = fs::read_dir(f.agents())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, [".agentsfs", "ps"]);
    assert_eq!(f.read("ps").as_deref(), Some("theirs"));
    assert!(!f.home().join("Library/LaunchAgents").exists());
    assert!(
        !f.home().join("launchd/local.cones-folder.pid").exists(),
        "a service was loaded"
    );
}

#[test]
fn commands_before_install_exit_3_and_wrong_usage_exits_2() {
    let f = Folder::new();
    let dir = f.work.to_str().unwrap();
    for args in [
        &["send", "4211", "hi"][..],
        &["wait", "4211"],
        &["wait"],
        &["start", dir, "hi"],
        &["stop", "4211"],
        &["ask", "4211", "why?"],
        &["fork", "4211"],
    ] {
        refused(&folder(&f, args), 3, "not installed");
    }
    for args in [
        &["send"][..],
        &["send", "4211"],
        &["start"],
        &["stop"],
        &["ask"],
        &["ask", "4211"],
        &["fork"],
        &["wait", "-t"],
        &["wait", "-t", "soon", "4211"],
        &["wait", "-x", "4211"],
        &["start", "-x", dir, "say no"],
        &["start", "-t"],
        &["sned", "4211", "hi"],
    ] {
        let out = folder(&f, args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", stderr(&out));
    }
    // Not on this branch: restricted agents and limits are named, not ignored.
    refused(&folder(&f, &["start", "-a", "read .", dir, "x"]), 2, "-a");
    refused(
        &folder(&f, &["start", "-l", "memory 1G", dir, "x"]),
        2,
        "-l",
    );
    assert!(f.received().is_empty());
}

/// An upgrade replaces the binary and not the running service. Installing again restarts it, and
/// so does the first dashboard, once.
#[test]
fn an_upgrade_restarts_the_service() {
    let f = Folder::new();
    let pid = || fs::read_to_string(f.home().join("launchd/local.cones-folder.pid")).unwrap();
    let serving = f.state().join("folder/serving");
    let version = || fs::read_to_string(&serving).unwrap_or_default();
    let install = || {
        let out = folder(&f, &["install"]);
        assert!(out.status.success(), "{}", stderr(&out));
        wait_until("the service's version", || {
            version() == env!("CARGO_PKG_VERSION")
        });
        pid()
    };
    let first = install();
    let second = install();
    assert_ne!(first, second);
    assert!(!alive(&first) && alive(&second));

    let dashboard = || {
        let mut child = Command::new("/usr/bin/script")
            .args(["-q", "/dev/null", env!("CARGO_BIN_EXE_cones")])
            .args(["--jobs", f.home().join("jobs.yaml").to_str().unwrap()])
            .args(["--state-dir", f.state().to_str().unwrap()])
            .env("HOME", f.home())
            .env("CLAUDE_CONFIG_DIR", f.claude())
            .env("CONES_TEST_FAST", "1")
            .env("CONES_TEST_LAUNCHCTL", launchctl())
            .env("TERM", "xterm-256color")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // The skill is written right after the service is looked at.
        let skill = f.state().join("skill");
        wait_until("the dashboard to start", || skill.exists());
        child.kill().unwrap();
        child.wait().unwrap();
        fs::remove_dir_all(skill).unwrap();
    };
    dashboard();
    assert_eq!(pid(), second, "the same version is left running");
    // One that predates the record, as every service before it does.
    fs::remove_file(&serving).unwrap();
    dashboard();
    let third = pid();
    assert_ne!(third, second);
    assert!(!alive(&second) && alive(&third));
    wait_until("the new service", || version() == env!("CARGO_PKG_VERSION"));
}

#[test]
fn uninstall() {
    let f = Folder::new();
    let out = folder(&f, &["install"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let plist = f
        .home()
        .join("Library/LaunchAgents/local.cones-folder.plist");
    let job = plist::Value::from_file(&plist).unwrap();
    let args: Vec<_> = job.as_dictionary().unwrap()["ProgramArguments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_string().unwrap().to_owned())
        .collect();
    assert_eq!(args[args.len() - 2..], ["folder", "serve"]);
    let service = fs::read_to_string(f.home().join("launchd/local.cones-folder.pid")).unwrap();
    assert!(alive(&service));
    for script in ["send", "wait", "start", "stop", "ask", "fork"] {
        let mode = fs::metadata(f.agents().join(script))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "{script}");
    }

    let n = start(&f, &["-n", "named"], "say kept");
    ok(&f, "wait", &[&n]);
    wait_until("its files", || {
        fs::read_link(f.agents().join("named")).is_ok()
    });
    let mine = f.agents().join("2026");
    fs::create_dir(&mine).unwrap();
    fs::write(mine.join("log"), "my log").unwrap();
    std::os::unix::fs::symlink("2026", f.agents().join("year")).unwrap();

    let out = folder(&f, &["uninstall"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let mut left: Vec<_> = walk(&f.agents())
        .into_iter()
        .filter(|p| !p.starts_with("."))
        .collect();
    left.sort();
    assert_eq!(left, ["2026", "2026/log", "year"]);
    assert!(!plist.exists() && !alive(&service), "the service is gone");
    assert!(alive(&n), "conversations stay");
}

/// Every path under `root`, relative, without following links.
fn walk(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut todo = vec![root.to_owned()];
    while let Some(dir) = todo.pop() {
        for e in fs::read_dir(&dir).unwrap() {
            let path = e.unwrap().path();
            found.push(
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            );
            if path.symlink_metadata().unwrap().is_dir() {
                todo.push(path);
            }
        }
    }
    found
}

#[test]
fn uninstall_while_somebody_writes() {
    let f = Folder::new();
    assert!(folder(&f, &["install"]).status.success());
    let n = ready(&f, "say ready");
    let inbox = f.agents().join(format!("{n}/inbox"));
    wait_until("its inbox", || inbox.exists());
    let mut writer = fs::OpenOptions::new().append(true).open(&inbox).unwrap();
    // The service is stopped first, so it cannot take what is written before the uninstall.
    let service = fs::read_to_string(f.home().join("launchd/local.cones-folder.pid")).unwrap();
    unsafe { libc::kill(service.trim().parse().unwrap(), libc::SIGKILL) };
    wait_until("the service to end", || !alive(service.trim()));
    writer.write_all(b"say in time\n").unwrap();
    let out = folder(&f, &["uninstall"]);
    assert!(out.status.success(), "{}", stderr(&out));
    writer.write_all(b"say too late\n").unwrap();
    let links = {
        use std::os::unix::fs::MetadataExt;
        writer.metadata().unwrap().nlink()
    };
    drop(writer);
    assert!(links > 0, "what it wrote is in no folder any more");
    let kept: String = walk(&f.state().join("folder/orphans"))
        .iter()
        .filter_map(|p| fs::read_to_string(f.state().join("folder/orphans").join(p)).ok())
        .collect();
    assert!(kept.contains("say too late"), "{kept:?}");
}

#[test]
fn uninstall_leaves_no_empty_inbox_behind() {
    let f = Folder::new();
    assert!(folder(&f, &["install"]).status.success());
    let n = ready(&f, "say ready");
    wait_until("its inbox", || {
        f.agents().join(format!("{n}/inbox")).exists()
    });
    let out = folder(&f, &["uninstall"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!f.agents().exists(), "the folder went");
    let at = f.state().join("folder/orphans");
    let empty: Vec<_> = walk(&at)
        .into_iter()
        .filter(|p| fs::metadata(at.join(p)).is_ok_and(|m| m.is_file() && m.len() == 0))
        .collect();
    assert!(empty.is_empty(), "{empty:?}");
}

#[test]
fn both_forms() {
    let f = up();
    let n = ready(&f, "say ready");
    assert_eq!(ok(&f, "send", &[&n, "say one"]), format!("sent to {n}"));
    let out = folder(&f, &["wait", &n]);
    assert_eq!(
        (out.status.code(), stdout(&out), stderr(&out)),
        (Some(0), "one".into(), String::new())
    );
    // As over ssh: nothing of cones on the PATH and no state folder named; only the home.
    let out = Command::new("/usr/bin/env")
        .arg("-i")
        .arg(format!("HOME={}", f.home().display()))
        .arg(format!("CLAUDE_CONFIG_DIR={}", f.claude().display()))
        .args(["PATH=/usr/bin:/bin", "agents/send", &n, "say two"])
        .current_dir(f.home())
        .output()
        .unwrap();
    assert_eq!(
        (out.status.code(), stdout(&out)),
        (Some(0), format!("sent to {n}")),
        "{}",
        stderr(&out)
    );
    assert_eq!(ok(&f, "wait", &[&n]), "two");
    for script in ["send", "wait", "start", "stop", "ask", "fork"] {
        let text = f.read(script).unwrap();
        assert!(text.starts_with("#!/bin/sh\n"), "{script}");
        let out = Command::new(f.agents().join(script))
            .env_clear()
            .env("HOME", f.home())
            .arg("--help")
            .output()
            .unwrap();
        assert!(out.status.success(), "{script}: {}", stderr(&out));
        assert!(stdout(&out).contains(&format!("folder {script}")));
        assert!(
            text.lines().count() <= 3,
            "{script} is more than a thin script"
        );
    }
    // A note that starts with `-` passes after `--` and on stdin, unchanged.
    ok(&f, "send", &[&n, "--", "-n say three"]);
    ok(&f, "wait", &[&n]);
    let mut send = f.command(&["folder", "send", &n]);
    let mut child = send
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"-x\nsay four")
        .unwrap();
    assert!(child.wait_with_output().unwrap().status.success());
    assert_eq!(ok(&f, "wait", &[&n]), "four");
    let got = took(&f, &session(&f, &n));
    let bare: Vec<_> = got
        .iter()
        .map(|t| {
            t.split_once(">\n").map_or(t.as_str(), |(_, rest)| {
                rest.trim_end_matches("\n</cross-session-message>")
            })
        })
        .collect();
    assert_eq!(
        bare,
        [
            "say ready",
            "say one",
            "say two",
            "-n say three",
            "-x\nsay four"
        ]
    );
}

#[test]
fn wrong_usage() {
    let f = up();
    let n = ready(&f, "say ready");
    // Busy for as long as the test holds it: a refusal must not wait for its answer.
    ok(&f, "send", &[&n, "hold gate\nsay released"]);
    f.held("gate");
    for args in [
        &["send", "4000000", "hi"][..],
        &["send", "nobody", "hi"],
        &["wait", "4000000"],
        &["wait", &n, "nobody"],
        &["stop", "nobody"],
        &["ask", "nobody", "why?"],
        &["fork", "nobody"],
    ] {
        let began = Instant::now();
        refused(&folder(&f, args), 1, "");
        assert!(began.elapsed() < Duration::from_secs(30), "{args:?} waited");
    }
    let nowhere = f.work.join("nowhere");
    refused(
        &folder(&f, &["start", nowhere.to_str().unwrap(), "say no"]),
        1,
        "nowhere",
    );
    refused(
        &folder(
            &f,
            &["start", "-t", "vim", f.work.to_str().unwrap(), "say no"],
        ),
        1,
        "vim",
    );
    // Nothing is sent when one of the names is wrong.
    refused(
        &folder(&f, &["send", &format!("{n},nobody"), "say partly"]),
        1,
        "nobody",
    );
    let got = took(&f, &session(&f, &n));
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got[1].contains("hold gate\nsay released"), "{got:?}");
    f.release("gate");
    assert_eq!(ok(&f, "wait", &[&n]), "released");
}

#[test]
fn start_stop_fork_and_ask() {
    let f = up();
    let n = start(&f, &["-n", "first"], "say the word is kumquat");
    assert_eq!(ok(&f, "wait", &[&n]), "the word is kumquat");
    refused(
        &folder(
            &f,
            &["start", "-n", "first", f.work.to_str().unwrap(), "say no"],
        ),
        1,
        "taken",
    );

    // ask: a copy answers; the agent itself is not interrupted and takes nothing. It works
    // on its own note until the test lets it go.
    ok(&f, "send", &[&n, "hold gate\nsay original"]);
    f.held("gate");
    let asked = ok(&f, "ask", &[&n, "what is", "the word?"]);
    assert!(
        asked.starts_with("asked what is the word?: ") && asked.contains("kumquat"),
        "{asked}"
    );
    assert_eq!(
        f.last_answer(&session(&f, &n)).as_deref(),
        Some("the word is kumquat"),
        "it waited for the agent"
    );

    // fork: a second agent that knows what the first knows, and its first note.
    let twin = ok(&f, "fork", &["-n", "twin", &n, "recall"]);
    assert_ne!(twin, n);
    assert!(ok(&f, "wait", &[&twin]).contains("kumquat"));
    assert_eq!(
        f.last_answer(&session(&f, &n)).as_deref(),
        Some("the word is kumquat"),
        "the copies ran while the agent was still busy"
    );
    f.release("gate");
    assert_eq!(ok(&f, "wait", &[&n]), "original");
    let original = took(&f, &session(&f, &n));
    assert_eq!(original.len(), 2, "the original noticed: {original:?}");

    // stop: both end, their conversations stay.
    let mut stopped: Vec<_> = ok(&f, "stop", &[&n, &twin])
        .lines()
        .map(str::to_owned)
        .collect();
    stopped.sort();
    let mut expected = vec![format!("stopped {n}"), format!("stopped {twin}")];
    expected.sort();
    assert_eq!(stopped, expected);
    wait_until("both to end", || !alive(&n) && !alive(&twin));
    assert!(f.last_answer(&session(&f, &n)).is_some());
}

#[test]
fn stop_and_wake() {
    let f = up();
    let n = ready(&f, "say my name is kiwi");
    let k = ready(&f, "say ready");
    ok(&f, "stop", &[&n, &k]);
    wait_until("them to end", || !alive(&n) && !alive(&k));
    // A note wakes a finished agent, sent or written to its inbox.
    let sent = ok(&f, "send", &[&n, "recall"]);
    let new = sent.strip_prefix("sent to ").unwrap().to_owned();
    assert_eq!(new, n, "an agent keeps its number");
    assert!(ok(&f, "wait", &[&new]).contains("kiwi"));
    let inbox = f.agents().join(format!("done/{k}/inbox"));
    wait_until("it to move to done", || inbox.exists());
    fs::OpenOptions::new()
        .append(true)
        .open(&inbox)
        .unwrap()
        .write_all(b"say awake\n")
        .unwrap();
    let k_session = session(&f, &k);
    wait_until("the inbox note to wake it", || {
        f.last_answer(&k_session).as_deref() == Some("awake")
    });
    assert!(
        took(&f, &session(&f, &n))
            .last()
            .unwrap()
            .ends_with("recall\n</cross-session-message>")
    );
}

#[test]
fn one_service() {
    let f = up();
    let n = ready(&f, "say ready");
    let mut second = f
        .command(&["folder", "serve"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let began = Instant::now();
    let status = loop {
        if let Some(status) = second.try_wait().unwrap() {
            break status;
        }
        if began.elapsed() > Duration::from_secs(8) {
            let _ = second.kill();
            panic!("a second service runs beside the first");
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(
        !status.success(),
        "a second service ended as if all were well"
    );
    ok(&f, "send", &[&n, "say undisturbed"]);
    assert_eq!(ok(&f, "wait", &[&n]), "undisturbed");
}

#[test]
fn survives_a_restart() {
    let mut f = up();
    let n = start(&f, &["-n", "steady"], "say before");
    let old = ready(&f, "say finished");
    ok(&f, "wait", &[&n]);
    ok(&f, "stop", &[&old]);
    wait_until("the files", || {
        f.read(&format!("{n}/result"))
            .is_some_and(|r| r.trim() == "before")
            && f.read(&format!("done/{old}/status")).is_some()
    });
    let mine = [
        f.agents().join("notes.txt"),
        f.agents().join(format!("{n}/mine")),
    ];
    for file in &mine {
        fs::write(file, "keep me").unwrap();
    }
    let mail = f.read(&format!("{n}/mail")).unwrap();
    let log = f.read(&format!("{n}/log")).unwrap();
    f.stop_serve();
    f.start_serve();
    wait_until("the agent to be back", || {
        f.read(&format!("{n}/status"))
            .is_some_and(|s| s.starts_with("idle"))
    });
    assert_eq!(f.read(&format!("{n}/mail")).unwrap(), mail);
    assert!(f.read(&format!("{n}/log")).unwrap().starts_with(&log));
    assert_eq!(
        fs::read_link(f.agents().join("steady"))
            .unwrap()
            .to_string_lossy()
            .trim_end_matches('/'),
        n
    );
    assert!(
        f.read(&format!("done/{old}/result"))
            .unwrap()
            .contains("finished")
    );
    for file in &mine {
        assert_eq!(
            fs::read_to_string(file).unwrap(),
            "keep me",
            "not ours to touch"
        );
    }
    ok(&f, "send", &[&n, "say after"]);
    assert_eq!(ok(&f, "wait", &[&n]), "after");
}

#[test]
fn closed_while_down() {
    let mut f = up();
    let team = f.work.join("team");
    fs::create_dir(&team).unwrap();
    let mut started = Vec::new();
    for _ in 0..2 {
        let n = ok(&f, "start", &[team.to_str().unwrap(), "say ready"]);
        ok(&f, "wait", &[&n]);
        started.push(n);
    }
    f.stop_serve();
    for n in &started {
        unsafe { libc::kill(n.parse().unwrap(), libc::SIGTERM) };
    }
    wait_until("them to close", || started.iter().all(|n| !alive(n)));
    f.start_serve();
    let before = f.received();
    let out = f
        .command(&["folder", "send", "all", "say rise"])
        .current_dir(&team)
        .output()
        .unwrap();
    refused(&out, 1, "no other agent");
    f.pass();
    assert_eq!(f.received(), before, "`send all` reached a closed agent");
    let open = fs::read_dir(f.claude().join("sessions"))
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|x| x == "json")
        })
        .count();
    assert_eq!(open, 0, "a closed agent opened again");
}

#[test]
fn opened_by_the_user() {
    let f = up();
    let n = ready(&f, "say nap");
    ok(&f, "stop", &[&n]);
    wait_until("it to end", || !alive(&n));
    // The user reopens it without the folder; the folder never closes or writes to it.
    let out = f.cones(&["resume", &session(&f, &n)]);
    assert!(out.status.success(), "{}", stderr(&out));
    let before = f.received();
    f.pass();
    let open: Vec<String> = fs::read_dir(f.claude().join("sessions"))
        .unwrap()
        .filter_map(|e| {
            let path = e.unwrap().path();
            (path.extension()? == "json").then(|| fs::read_to_string(path).unwrap())
        })
        .collect();
    assert_eq!(open.len(), 1, "it was closed under the user's hands");
    assert_eq!(f.received(), before);
}

/// `text` written at `path` in one rename, the way an editor saves: a new file, never cones'.
fn replace_with(path: &Path, text: &str) {
    let tmp = path.with_file_name(".mine");
    fs::write(&tmp, text).unwrap();
    fs::rename(tmp, path).unwrap();
}

/// What the files under `orphans/` hold, together.
fn orphaned(f: &Folder) -> String {
    let at = f.state().join("folder/orphans");
    walk(&at)
        .iter()
        .filter_map(|p| fs::read_to_string(at.join(p)).ok())
        .collect()
}

#[test]
fn uninstall_takes_nothing_it_did_not_make() {
    let f = Folder::new();
    assert!(folder(&f, &["install"]).status.success());
    let (n, m) = (ready(&f, "say one"), ready(&f, "say two"));
    wait_until("their folders", || {
        [&n, &m]
            .iter()
            .all(|x| f.agents().join(x).join("log").exists())
    });
    // `done` becomes a link to somebody's folder that has an `N/log` and an `N/inbox`.
    let theirs = f.home().join("theirs");
    fs::create_dir_all(theirs.join(&n)).unwrap();
    fs::write(theirs.join(&n).join("log"), "their log").unwrap();
    fs::write(theirs.join(&n).join("inbox"), "their inbox").unwrap();
    let done = f.agents().join("done");
    wait_until("done is a link", || {
        let _ = fs::remove_dir(&done);
        std::os::unix::fs::symlink(&theirs, &done).is_ok()
    });
    // M's folder becomes one that is not cones'.
    fs::rename(f.agents().join(&m), f.home().join("moved")).unwrap();
    fs::create_dir(f.agents().join(&m)).unwrap();
    fs::write(f.agents().join(&m).join("log"), "my log").unwrap();

    let out = folder(&f, &["uninstall"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let mut left = walk(&theirs);
    left.sort();
    assert_eq!(left, [n.clone(), format!("{n}/inbox"), format!("{n}/log")]);
    assert_eq!(
        [&format!("{n}/log"), &format!("{n}/inbox")]
            .map(|p| fs::read_to_string(theirs.join(p)).unwrap()),
        ["their log", "their inbox"]
    );
    assert_eq!(f.read(&format!("{m}/log")).as_deref(), Some("my log"));
    assert!(fs::read_link(&done).is_ok(), "the link stays");
    assert!(!f.agents().join(&n).exists(), "N's own folder went");
    assert!(!orphaned(&f).contains("their inbox"));
}

#[test]
fn reinstall_delivers_nothing_written_after_uninstall() {
    let f = Folder::new();
    assert!(folder(&f, &["install"]).status.success());
    let n = ready(&f, "say ready");
    let sid = session(&f, &n);
    let inbox = f.agents().join(format!("{n}/inbox"));
    wait_until("its inbox", || inbox.exists());
    let mut writer = fs::OpenOptions::new().append(true).open(&inbox).unwrap();
    writer.write_all(b"say first\n").unwrap();
    wait_until("the first note", || {
        took(&f, &sid).iter().any(|t| t.contains("say first"))
    });
    let out = folder(&f, &["uninstall"]);
    assert!(out.status.success(), "{}", stderr(&out));
    // Into the file it took, which the service watched while the writer held it.
    writer.write_all(b"say late\n").unwrap();
    drop(writer);
    assert!(folder(&f, &["install"]).status.success());
    wait_until("its inbox again", || inbox.exists());
    fs::write(&inbox, "say after\n").unwrap();
    wait_until("the note after", || {
        took(&f, &sid).iter().any(|t| t.contains("say after"))
    });
    let got = took(&f, &sid);
    assert!(!got.iter().any(|t| t.contains("say late")), "{got:?}");
    assert!(orphaned(&f).contains("say late"));
}

#[test]
fn reinstall_launches_nothing_written_to_a_draft_after_uninstall() {
    let f = Folder::new();
    assert!(folder(&f, &["install"]).status.success());
    let dir = f.agents().join("review");
    fs::create_dir(&dir).unwrap();
    wait_until("the draft's inbox", || f.read("review/status").is_some());
    fs::write(dir.join("folder"), f.work.to_str().unwrap()).unwrap();
    let mut writer = fs::OpenOptions::new()
        .append(true)
        .open(dir.join("inbox"))
        .unwrap();
    let out = folder(&f, &["uninstall"]);
    assert!(out.status.success(), "{}", stderr(&out));
    writer.write_all(b"say late\n").unwrap();
    drop(writer);
    assert_eq!(
        fs::read_to_string(dir.join("folder")).unwrap(),
        f.work.to_str().unwrap(),
        "the draft keeps its settings"
    );
    assert!(folder(&f, &["install"]).status.success());
    fs::create_dir(f.agents().join("other")).unwrap();
    wait_until("a pass after it", || f.read("other/status").is_some());
    assert!(f.received().is_empty(), "{:?}", f.received());
    assert!(orphaned(&f).contains("say late"));
}

#[test]
fn the_service_serves_the_home_that_installed_it() {
    let f = Folder::new();
    assert!(folder(&f, &["install"]).status.success());
    assert!(!f.home().join("account/agents").exists());
    let mode = |p: &str| {
        fs::metadata(f.agents().join(p))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode("done"), 0o700);
}

#[test]
fn an_install_whose_service_never_starts_is_taken_back() {
    use fs2::FileExt;
    let f = Folder::new();
    fs::create_dir_all(f.state().join("folder")).unwrap();
    let held = fs::File::create(f.state().join("folder/serve.lock")).unwrap();
    held.lock_exclusive().unwrap();
    // The lock means it can never start, so the wait for it is cut short.
    let out = f
        .command(&["folder", "install"])
        .env("CONES_TEST_LAUNCHCTL", launchctl())
        .env("CONES_TEST_INSTALL_MS", "500")
        .output()
        .unwrap();
    refused(&out, 1, "did not start");
    refused(&out, 1, "serve.err.log");
    assert!(
        !f.home()
            .join("Library/LaunchAgents/local.cones-folder.plist")
            .exists()
    );
    assert!(!f.home().join("launchd/local.cones-folder.pid").exists());
}

#[test]
fn files_put_in_place_of_cones_own_stay() {
    let mut f = up();
    let n = ready(&f, "say ready");
    let log = f.agents().join(format!("{n}/log"));
    wait_until("its log", || {
        f.read(&format!("{n}/log"))
            .is_some_and(|l| l.contains("ready"))
    });
    replace_with(&log, "mine");
    ok(&f, "send", &[&n, "say more"]);
    ok(&f, "wait", &[&n]);
    wait_until("a pass after it", || {
        f.read(&format!("{n}/result")).as_deref() == Some("more\n")
    });
    assert_eq!(f.read(&format!("{n}/log")).as_deref(), Some("mine"));
    fs::remove_file(&log).unwrap();
    wait_until("cones' log again", || {
        f.read(&format!("{n}/log"))
            .is_some_and(|l| l.contains("more"))
    });

    let send = f.agents().join("send");
    replace_with(&send, "#!/bin/sh\necho mine\n");
    f.stop_serve();
    fs::remove_file(f.agents().join("ps")).unwrap();
    f.start_serve();
    wait_until("a restarted service", || f.read("ps").is_some());
    assert_eq!(f.read("send").as_deref(), Some("#!/bin/sh\necho mine\n"));
}

#[test]
fn a_service_that_is_not_the_folders() {
    let f = Folder::new();
    let agents = f.home().join("Library/LaunchAgents");
    fs::create_dir_all(&agents).unwrap();
    let plist = agents.join("local.cones-folder.plist");
    let theirs = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
        <key>Label</key><string>local.cones-folder</string><key>ProgramArguments</key>\
        <array><string>/bin/echo</string></array></dict></plist>\n";
    // Ending in `folder serve` does not make it cones' either.
    let suffix = theirs.replace(
        "<string>/bin/echo</string>",
        "<string>/bin/echo</string><string>folder</string><string>serve</string>",
    );
    for theirs in [theirs, &suffix] {
        fs::write(&plist, theirs).unwrap();
        for task in ["install", "uninstall"] {
            refused(&folder(&f, &[task]), 1, "did not install");
            assert_eq!(fs::read_to_string(&plist).unwrap(), theirs, "{task}");
        }
    }
    assert!(!f.agents().exists(), "a refused install writes nothing");
    assert!(
        !f.home()
            .join("launchd")
            .join("local.cones-folder.pid")
            .exists()
    );

    // Loaded, with no plist to say whose it is.
    fs::remove_file(&plist).unwrap();
    let mut job = Command::new("/bin/sleep").arg("60").spawn().unwrap();
    fs::create_dir_all(f.home().join("launchd")).unwrap();
    fs::write(
        f.home().join("launchd/local.cones-folder.pid"),
        job.id().to_string(),
    )
    .unwrap();
    for task in ["install", "uninstall"] {
        refused(&folder(&f, &[task]), 1, "did not install");
        assert!(job.try_wait().unwrap().is_none(), "{task} booted it out");
    }
    assert!(!plist.exists());
    job.kill().unwrap();
    job.wait().unwrap();
    fs::remove_file(f.home().join("launchd/local.cones-folder.pid")).unwrap();

    // The folder's own plist, while launchd runs another program under its label.
    assert!(folder(&f, &["install"]).status.success());
    let ours = fs::read_to_string(&plist).unwrap();
    let loaded = f.home().join("launchd/local.cones-folder.args");
    fs::write(&loaded, r#"["/bin/sleep", "60"]"#).unwrap();
    for task in ["install", "uninstall"] {
        refused(&folder(&f, &[task]), 1, "did not install");
        assert_eq!(fs::read_to_string(&plist).unwrap(), ours, "{task}");
        assert!(f.home().join("launchd/local.cones-folder.pid").exists());
    }
}

/// A jobs.yaml cones cannot read is refused, never replaced by the built-in policy, which
/// would start Claude past its permission prompts against `claude_skip_permissions: false`.
#[test]
fn an_unreadable_jobs_file_refuses_start() {
    let f = up();
    fs::write(
        f.home().join("jobs.yaml"),
        "defaults:\n  claude_skip_permissions: false\n",
    )
    .unwrap();
    let out = folder(&f, &["start", f.work.to_str().unwrap(), "say no"]);
    refused(&out, 1, "jobs.yaml cannot be read");
    assert!(f.received().is_empty());
    let calls = fs::read_to_string(f.home().join("claude-calls.jsonl")).unwrap_or_default();
    assert!(!calls.contains("--bg"), "{calls}");
}
