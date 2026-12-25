//! Two real folder services and their scripts. Each home has only the fake
//! Claude on its launch path and fake_ssh.py for the other machine.
use crate::folder_common::*;
use std::{
    fs,
    os::unix::fs::{MetadataExt, symlink},
    path::Path,
    process::Output,
};

fn pair() -> (Folder, Folder) {
    let a = Folder::new();
    let b = Folder::new();
    for (here, there) in [(&a, &b), (&b, &a)] {
        symlink(there.home(), here.home().join("desk")).unwrap();
        symlink(
            env!("CARGO_BIN_EXE_cones"),
            here.home().join(".local/bin/cones"),
        )
        .unwrap();
        symlink(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_ssh.py"),
            here.home().join(".local/bin/ssh"),
        )
        .unwrap();
        symlink(here.claude(), here.home().join(".claude")).unwrap();
        mode(here, "ok");
        configure(here, true);
    }
    (a, b)
}

fn mode(f: &Folder, value: &str) {
    fs::write(f.home().join("next"), value).unwrap();
    fs::rename(f.home().join("next"), f.home().join("mode")).unwrap();
}

fn configure(f: &Folder, enabled: bool) {
    let path = f.home().join("jobs.yaml");
    let text = fs::read_to_string(&path).unwrap();
    let mut text = text.split("hosts:").next().unwrap().to_owned();
    if enabled {
        text += "hosts: [{name: home, ssh: other}]\n"
    }
    fs::write(f.home().join("new"), text).unwrap();
    fs::rename(f.home().join("new"), path).unwrap();
}

fn ok(f: &Folder, script: &str, args: &[&str]) -> String {
    let out = f.script(script, args);
    assert!(out.status.success(), "{script} {args:?} {}", stderr(&out));
    stdout(&out)
}
fn contains(f: &Folder, path: &str, what: &str) {
    wait_until(&format!("{path} contains {what}"), || {
        f.read(path).is_some_and(|s| s.contains(what))
    });
}
fn failed(out: Output, what: &str) {
    assert!(!out.status.success());
    assert!(stderr(&out).contains(what), "{}", stderr(&out));
}

#[test]
fn remote_numbers_commands_and_inbox() {
    let (mut a, mut b) = pair();
    b.start_serve();
    a.start_serve();
    let prompt = "-n ' \" $(touch PWNED) `touch PWNED` $HOME\nsay kumquat";
    let id = ok(&a, "start", &["home:~/work", "--", prompt]);
    let n = id.strip_prefix("home/").unwrap();
    assert_eq!(ok(&a, "wait", &[&id]), "kumquat");
    assert_eq!(b.received()[0].text, prompt);
    contains(&a, "ps", &id);
    contains(&a, &format!("{id}/result"), "kumquat");
    contains(&a, &format!("{id}/log"), "kumquat");
    contains(&a, &format!("{id}/status"), "tool    claude");
    let log = a.agents().join(&id).join("log");
    let inode = log.metadata().unwrap().ino();
    mode(&a, "observe");
    assert_eq!(
        ok(&a, "send", &[&id, "--", prompt]),
        format!("sent to {id}")
    );
    assert_eq!(ok(&a, "wait", &[&id]), "kumquat");
    assert!(b.received()[1].text.contains(prompt));
    assert!(!b.home().join("PWNED").exists() && !b.work.join("PWNED").exists());
    contains(&a, &format!("{id}/mail"), prompt);
    fs::write(a.agents().join(&id).join("inbox"), "say anonymous\n").unwrap();
    contains(&a, &format!("{id}/result"), "anonymous");
    contains(&a, &format!("{id}/log"), "anonymous");
    assert_eq!(inode, log.metadata().unwrap().ino());
    let replies = fs::read_to_string(a.home().join("replies")).unwrap();
    let delta = replies
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|r| r[n][3][1].as_str().is_some_and(|t| t.contains("anonymous")))
        .unwrap();
    assert!(delta[n][3][0].as_u64().unwrap() > 0, "{delta}");
    assert!(
        !delta[n][3][1].as_str().unwrap().contains("kumquat"),
        "{delta}"
    );
    mode(&a, "ok");
    assert!(ok(&a, "ask", &[&id, "what?"]).contains("kumquat"));
    let twin = ok(&a, "fork", &[&id, "recall"]);
    assert!(twin.starts_with("home/") && twin != id);
    assert!(ok(&a, "wait", &[&twin]).contains("kumquat"));
    let local = ok(&a, "start", &[".", "say here"]);
    contains(&b, "ps", &format!("home/{local}"));
    assert!(!b.read("ps").unwrap().contains(&format!("home/{n} ")));
    assert!(!a.agents().join("home/home").exists());
    let sent = ok(&a, "send", &[&format!("{local},{id}"), "say both"]);
    for target in [&local, &id] {
        assert!(sent.contains(&format!("sent to {target}")))
    }
    let waited = ok(&a, "wait", &[&local, &id]);
    assert_eq!(
        waited.matches("both\n").count() + usize::from(waited.ends_with("both")),
        2,
        "{waited}"
    );
    assert!(waited.contains(&format!("== {id} ")) && waited.contains(&format!("== {local} ")));
    let stopped = ok(&a, "stop", &[&local, &id, &twin]);
    for target in [&local, &id, &twin] {
        assert!(stopped.contains(&format!("stopped {target}")))
    }
}

#[test]
fn uncertain_delivery_survives_a_dead_service_and_never_replays() {
    let (mut a, mut b) = pair();
    b.start_serve();
    let n = ok(&b, "start", &[".", "say ready"]);
    let id = format!("home/{n}");
    a.start_serve();
    contains(&a, &format!("{id}/result"), "ready");
    mode(&a, "cut");
    failed(a.script("send", &[&id, "say cut"]), "may have");
    let unsent = format!("{id}/inbox.unsent");
    contains(&a, &unsent, "say cut");
    mode(&a, "pause");
    fs::write(a.agents().join(&id).join("inbox"), "say killed\n").unwrap();
    wait_until("ssh after delivery but before exit", || {
        a.home().join("delivered").exists()
    });
    a.stop_serve();
    mode(&a, "ok");
    a.start_serve();
    contains(&a, &unsent, "say killed");
    contains(&a, &format!("{id}/result"), "killed");
    a.pass();
    let received = b.received();
    assert_eq!(received.len(), 3, "{received:?}");
    assert!(received[1].text.contains("say cut") && received[2].text.contains("say killed"));
    let text = a.read(&unsent).unwrap();
    assert_eq!(text.lines().count(), 2);
    assert!(text.contains("say cut") && text.contains("say killed"));

    ok(&b, "stop", &[&n]);
    wait_until("retired remote agent", || !a.agents().join(&id).exists());
    mode(&a, "down");
    contains(&a, "ps", "unreachable");
    assert!(!a.agents().join(&id).exists());
    let mut orphans: Vec<_> = fs::read_dir(a.state().join("folder/orphans"))
        .unwrap()
        .flatten()
        .map(|e| fs::read_to_string(e.path()).unwrap())
        .filter(|s| !s.is_empty())
        .collect();
    orphans.sort();
    assert_eq!(orphans, ["say cut\n", "say killed\n"]);
}

#[test]
fn a_collision_an_outage_and_removing_the_host() {
    let (mut a, mut b) = pair();
    // Each PID is occupied. Both services assign the same fallback number.
    for f in [&a, &b] {
        let sid = f.launch("say ready");
        wait_until("ready", || f.last_answer(&sid).is_some());
        let record = fs::read_dir(f.claude().join("sessions"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "was"))
            .unwrap();
        fs::create_dir_all(f.agents().join(record.file_stem().unwrap())).unwrap();
        fs::write(f.agents().join(".cones-folder"), "").unwrap();
    }
    b.start_serve();
    a.start_serve();
    let id = "home/100000";
    contains(&a, "ps", id);
    contains(&a, "home/100000/result", "ready");
    mode(&a, "down");
    contains(&a, "ps", "unreachable");
    contains(&a, "home/100000/status", "last answer");
    assert_eq!(a.read("home/100000/result").unwrap().trim(), "ready");
    failed(a.script("send", &[id, "say wrong"]), "home");
    failed(a.script("stop", &["home/../100000"]), "home");
    failed(a.script("stop", &["home/--help"]), "home");
    assert_eq!(a.received().len(), 1);
    ok(&a, "send", &["100000", "say local"]);
    assert_eq!(ok(&a, "wait", &["100000"]), "local");
    mode(&a, "ok");
    ok(&a, "send", &[id, "say remote"]);
    assert_eq!(ok(&a, "wait", &[id]), "remote");
    contains(&a, "home/100000/result", "remote");
    contains(&a, "ps", "home: online");
    assert!(
        !a.read("home/100000/status")
            .unwrap()
            .contains("unreachable")
    );
    assert_eq!(a.received().len(), 2);
    assert_eq!(b.received().len(), 2);
    a.stop_serve();
    fs::write(a.agents().join("home/100000/inbox"), "say keep this").unwrap();
    configure(&a, false);
    a.start_serve();
    wait_until("removed host", || !a.agents().join("home").exists());
    assert!(
        fs::read_dir(a.state().join("folder/orphans"))
            .unwrap()
            .flatten()
            .any(|e| fs::read_to_string(e.path()).unwrap() == "say keep this")
    );
    assert_eq!(b.received().len(), 2);
    mode(&a, "down");
    configure(&a, true);
    contains(&a, "ps", "unreachable");
    assert!(!a.agents().join(id).exists());
    mode(&a, "ok");
    contains(&a, "home/100000/result", "remote");
    assert!(a.read("home/100000/inbox.unsent").is_none());
    let copies = fs::read_dir(a.state().join("folder/orphans"))
        .unwrap()
        .flatten()
        .filter(|e| fs::read_to_string(e.path()).unwrap().contains("say wrong"))
        .count();
    assert_eq!(copies, 1);
}

#[test]
fn collisions_and_missing_installations_are_reported() {
    let (mut a, _b) = pair();
    fs::create_dir_all(a.agents().join("home")).unwrap();
    fs::write(a.agents().join(".cones-folder"), "").unwrap();
    fs::write(a.agents().join("home/inbox"), "mine").unwrap();
    a.start_serve();
    contains(&a, "ps", "left alone");
    assert_eq!(a.read("home/inbox").unwrap(), "mine");
    assert!(a.read("home/status").is_none());
    fs::rename(a.agents().join("home"), a.home().join("mine")).unwrap();
    contains(&a, "ps", "cones folder install");
    assert!(!a.read("ps").unwrap().contains("unreachable"));
    let missing = a.script("wait", &["home/1"]);
    assert_eq!(missing.status.code(), Some(3));
    failed(missing, "cones folder install");
    fs::create_dir_all(a.home().join("old/.local/bin")).unwrap();
    let old = a.home().join("old/.local/bin/cones");
    fs::write(&old, "#!/bin/sh\necho cones 0.4.10\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(old, fs::Permissions::from_mode(0o700)).unwrap();
    mode(&a, "old");
    contains(&a, "ps", "brew upgrade cones");
    assert!(!a.read("ps").unwrap().contains("unreachable"));
}

#[test]
fn two_callers_wait_for_their_own_answers() {
    let (mut a, mut b) = pair();
    b.start_serve();
    a.start_serve();
    let n = ok(&b, "start", &[".", "hold gate\nsay initial"]);
    b.held("gate");
    let id = format!("home/{n}");
    let script = |task: &str| {
        format!(
            "run export PATH=$HOME/.local/bin:/usr/bin:/bin FAKE_SSH=$HOME; $HOME/agents/{task}"
        )
    };
    let first = ok(
        &a,
        "start",
        &[".", &script(&format!("send {id} 'say first'"))],
    );
    assert_eq!(ok(&a, "wait", &[&first]), format!("sent to {id}"));
    let second = ok(
        &a,
        "start",
        &[".", &script(&format!("send {id} 'say second'"))],
    );
    assert_eq!(ok(&a, "wait", &[&second]), format!("sent to {id}"));
    let timeout = a.script("wait", &["-t", "0.3", &id]);
    assert_eq!(timeout.status.code(), Some(124), "{}", stderr(&timeout));
    b.release("gate");
    for (caller, expected) in [(&first, "first"), (&second, "second")] {
        ok(&a, "send", &[caller, &script(&format!("wait {id}"))]);
        assert_eq!(ok(&a, "wait", &[caller]), expected);
    }
    contains(&b, &format!("{n}/mail"), "say second");
    let mail = b.read(&format!("{n}/mail")).unwrap();
    let senders: std::collections::HashSet<_> = mail
        .lines()
        .filter_map(|line| {
            line.split_once("from remote ")?
                .1
                .split_once(',')
                .map(|p| p.0)
        })
        .collect();
    assert_eq!(senders.len(), 2, "{mail}");
}

#[test]
fn slow_peer_does_not_block_another_or_local_pickup_and_uninstall_saves_inboxes() {
    let (mut a, mut b) = pair();
    b.start_serve();
    let n = ok(&b, "start", &[".", "hold gate\nsay ready"]);
    b.held("gate");
    let path = a.home().join("jobs.yaml");
    let text = fs::read_to_string(&path).unwrap().replace(
        "[{name: home",
        "[{name: asleep, ssh: slow-alias}, {name: home",
    );
    fs::write(path, text).unwrap();
    a.start_serve();
    let id = format!("home/{n}");
    let local = ok(&a, "start", &[".", "say local"]);
    contains(&a, &format!("{local}/result"), "local");
    fs::write(a.agents().join(&local).join("inbox"), "say delivered").unwrap();
    contains(&a, &format!("{local}/result"), "delivered");
    contains(&a, &format!("{id}/result"), &format!("~/agents/wait {id}"));
    assert!(a.home().join("sleeping").exists());
    assert!(!a.home().join("go").exists());
    fs::write(a.home().join("go"), "").unwrap();
    contains(&a, "ps", &format!("asleep/{n}"));
    b.release("gate");
    a.stop_serve();
    let dir = a.agents().join(&id);
    fs::write(dir.join("inbox"), "keep unread").unwrap();
    fs::remove_file(dir.join("log")).unwrap();
    fs::write(dir.join("log"), "user log").unwrap();
    let out = a
        .command(&["folder", "uninstall"])
        .env(
            "CONES_TEST_LAUNCHCTL",
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_launchctl.py"),
        )
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(fs::read_to_string(dir.join("log")).unwrap(), "user log");
    assert!(!dir.join("status").exists());
    assert!(!a.agents().join("asleep").exists());
    assert!(
        fs::read_dir(a.state().join("folder/orphans"))
            .unwrap()
            .flatten()
            .any(|e| fs::read_to_string(e.path()).unwrap() == "keep unread")
    );
}

#[test]
fn a_bad_file_only_costs_that_file_and_a_partial_log_resumes() {
    let (mut a, mut b) = pair();
    b.start_serve();
    let n = ok(&b, "start", &[".", "say first"]);
    let other = ok(&b, "start", &[".", "say second"]);
    contains(&b, &format!("{n}/result"), "first");
    contains(&b, &format!("{other}/result"), "second");
    b.stop_serve();
    let dir = b.agents().join(&n);
    fs::write(dir.join("mail"), vec![b'x'; (4 << 20) + 1]).unwrap();
    fs::write(dir.join("log"), b"whole\xe2\x82").unwrap();
    fs::write(
        dir.join("status"),
        format!("failed: details\nname    demo\ntool    claude\nfolder  /work\nparent  {other}\n"),
    )
    .unwrap();
    a.start_serve();
    let id = format!("home/{n}");
    contains(&a, "ps", "mail omitted");
    contains(&a, &format!("home/{other}/result"), "second");
    assert_eq!(a.read(&format!("{id}/log")).unwrap(), "whole");
    let ps = a.read("ps").unwrap();
    let header = ps.lines().next().unwrap();
    let row = ps.lines().find(|l| l.starts_with(&id)).unwrap();
    for (key, value) in [
        ("NUMBER", id.as_str()),
        ("STATE", "failed"),
        ("TOOL", "claude"),
        ("NAME", "demo"),
        ("PARENT", &format!("home/{other}")),
        ("FOLDER", "/work"),
    ] {
        assert_eq!(row.find(value), header.find(key), "{ps}");
    }
    assert!(
        row.contains("mail omitted") && !row.contains("details") && ps.contains("home: online"),
        "{ps}"
    );
    let result = a.agents().join(&id).join("result");
    fs::remove_file(&result).unwrap();
    fs::write(&result, "mine").unwrap();
    fs::write(dir.join("log"), "whole€").unwrap();
    fs::write(dir.join("mail"), "recovered").unwrap();
    contains(&a, &format!("{id}/log"), "whole€");
    contains(&a, &format!("{id}/mail"), "recovered");
    contains(&a, "ps", "result omitted");
    assert_eq!(fs::read_to_string(&result).unwrap(), "mine");
    assert!(!a.read("ps").unwrap().contains("mail omitted"));
}

#[test]
fn wait_survives_a_connection_lost_between_answers() {
    let (mut a, mut b) = pair();
    b.start_serve();
    a.start_serve();
    let n = ok(&b, "start", &[".", "say initial"]);
    let id = format!("home/{n}");
    contains(&b, &format!("{n}/result"), "initial");
    ok(&a, "send", &[&id, "say recovered\x07"]);
    contains(&b, &format!("{n}/result"), "recovered");
    mode(&a, "retry");
    assert_eq!(ok(&a, "wait", &["-t", "45", &id]), "recovered");
    assert!(a.home().join("dropped").exists());
    assert_eq!(b.received().len(), 2);
}

#[test]
fn missing_installation_keeps_the_last_status_without_claiming_an_outage() {
    let (mut a, mut b) = pair();
    b.start_serve();
    let n = ok(&b, "start", &[".", "say available"]);
    a.start_serve();
    let id = format!("home/{n}");
    contains(&a, &format!("{id}/result"), "available");
    b.stop_serve();
    fs::remove_file(b.agents().join("help")).unwrap();
    for path in ["ps", &format!("{id}/status")] {
        contains(&a, path, "cones folder install");
        let text = a.read(path).unwrap();
        assert!(
            text.contains("last answer")
                && !text.contains("unreachable")
                && text.contains("claude"),
            "{text}"
        );
    }
    assert_eq!(a.read(&format!("{id}/result")).unwrap().trim(), "available");
}
