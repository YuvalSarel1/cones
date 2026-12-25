//! Remote hosts end to end: this machine's `cones` and its dashboard, a fake `ssh` on PATH and
//! the other machine's own `cones` in a home of its own. The network is never used and no model
//! is called. Each test leaves what it asserted on under `$CARGO_TARGET_TMPDIR/e2e/<test>/`.
use crate::dashboard::Dashboard;
use serde_json::Value;
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::Output,
    time::{Duration, Instant},
};

const HOSTS: &str = "hosts:\n  - name: desk\n    ssh: desk-alias\n";

/// This machine, and `desk`, whose home holds its own cones, settings, state and fake Claude.
struct Pair {
    here: Dashboard,
    path: String,
}

impl Pair {
    fn new(test: &str) -> Self {
        let here = Dashboard::new(test, &["claude"]);
        here.install("claude", "fake_harness.py");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        for dir in [
            "bin",
            "bare",
            "old/.local/bin",
            "desk/.local/bin",
            "desk/.cones",
            "desk/work",
        ] {
            fs::create_dir_all(here.path(dir)).unwrap();
        }
        symlink(fixtures.join("fake_ssh.py"), here.path("bin/ssh")).unwrap();
        symlink(
            env!("CARGO_BIN_EXE_cones"),
            here.path("desk/.local/bin/cones"),
        )
        .unwrap();
        symlink(
            fixtures.join("fake_harness.py"),
            here.path("desk/.local/bin/claude"),
        )
        .unwrap();
        let old = here.path("old/.local/bin/cones");
        fs::write(&old, "#!/bin/sh\necho cones 0.4.10\n").unwrap();
        fs::set_permissions(&old, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let settings = fs::read_to_string(here.path("jobs.yaml")).unwrap();
        // Each lists the other, which must not make them ask in circles.
        fs::write(
            here.path("desk/.cones/config.yaml"),
            format!("{settings}hosts:\n  - name: air\n    ssh: air-alias\n"),
        )
        .unwrap();
        fs::write(here.path("jobs.yaml"), format!("{settings}{HOSTS}")).unwrap();
        for file in ["prices.json", "formula.rb"] {
            fs::copy(
                here.path("state").join(file),
                here.path("desk/.cones").join(file),
            )
            .unwrap();
        }
        let path = format!("{}:/usr/bin:/bin", here.path("bin").display());
        let pair = Self { here, path };
        pair.mode("ok");
        pair
    }

    /// Replaced whole, since a poll may read it at any moment.
    fn mode(&self, mode: &str) {
        fs::write(self.here.path("mode.new"), mode).unwrap();
        fs::rename(self.here.path("mode.new"), self.here.path("mode")).unwrap();
    }

    fn cli(&self, args: &[&str]) -> Output {
        self.cli_within("20000", args)
    }

    fn cli_within(&self, limit_ms: &str, args: &[&str]) -> Output {
        let root = self.here.root.path().display().to_string();
        self.here.cli(
            args,
            &[
                ("PATH", &self.path),
                ("FAKE_SSH", &root),
                ("CONES_TEST_REMOTE_MS", limit_ms),
            ],
        )
    }

    fn start(&mut self, limit_ms: &'static str) {
        let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
        self.here.env = vec![
            ("PATH", leak(self.path.clone())),
            (
                "FAKE_SSH",
                leak(self.here.root.path().display().to_string()),
            ),
            ("CONES_TEST_REMOTE_MS", limit_ms),
        ];
        self.here.start();
    }

    fn calls(&self) -> Vec<Value> {
        fs::read_to_string(self.here.path("ssh.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn launch_here(&self, prompt: &str) -> String {
        let dir = self.here.project();
        ok(&self.cli(&["launch", "--dir", dir.to_str().unwrap(), prompt]))
            .trim()
            .to_owned()
    }

    fn launch_there(&self, prompt: &str) -> String {
        ok(&self.cli(&["launch", "--host", "desk", "--dir", "~/work", prompt]))
            .trim()
            .to_owned()
    }

    /// The sessions a machine's fake Claude has registered.
    fn registry(&self, home: &str) -> Vec<String> {
        let mut ids: Vec<_> = fs::read_dir(self.here.path(home).join(".claude/sessions"))
            .into_iter()
            .flatten()
            .map(|e| e.unwrap().path())
            .map(|p: PathBuf| p.file_stem().unwrap().to_string_lossy().into_owned())
            .collect();
        ids.sort();
        ids
    }

    fn report(&self, name: &str, text: &str) {
        let rel = format!("report-{name}");
        fs::write(self.here.path(&rel), text).unwrap();
        self.here.keep_as(&rel, name);
    }
}

fn err(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn ok(out: &Output) -> String {
    assert!(out.status.success(), "{}", err(out));
    String::from_utf8(out.stdout.clone()).unwrap()
}

fn rows(text: &str) -> Vec<Value> {
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn ls_lists_both_machines_and_marks_the_remote_rows() {
    let pair = Pair::new("remote_ls");
    let here = pair.launch_here("local work");
    let there = pair.launch_there("remote work");
    let native = there.strip_prefix("desk:").expect("a marked id");
    assert_eq!(pair.registry("home"), [here.as_str()]);
    assert_eq!(pair.registry("desk"), [native]);

    let both = rows(&ok(&pair.cli(&["ls", "--json"])));
    assert_eq!(both.len(), 2, "{both:?}");
    let local = &both[0];
    assert_eq!(local["id"], here.as_str());
    assert!(local.get("host").is_none(), "{local}");
    let remote = &both[1];
    assert_eq!(remote["kind"], "session");
    assert_eq!(remote["id"], there.as_str());
    assert_eq!(remote["host"], "desk");
    assert_eq!(remote["status"], "idle");
    assert_eq!(remote["session"]["session_id"], native);
    let work = pair.here.path("desk/work").canonicalize().unwrap();
    assert_eq!(remote["session"]["cwd"], work.to_str().unwrap());

    let table = ok(&pair.cli(&["ls"]));
    let line = table.lines().find(|l| l.starts_with(&there)).unwrap();
    assert!(line.contains(":"), "{line}");
    assert!(
        line.split('\t').nth(1).unwrap().starts_with("desk:"),
        "{line}"
    );

    // A folder or a job is this machine's, and a status asks both.
    let before = pair.calls().len();
    let dir = pair.here.project();
    let scoped = rows(&ok(&pair.cli(&[
        "ls",
        "--json",
        "--dir",
        dir.to_str().unwrap(),
    ])));
    assert_eq!(scoped.len(), 1);
    assert_eq!(pair.calls().len(), before, "--dir asked the remote");
    assert_eq!(ok(&pair.cli(&["ls", "--json", "--status", "blocked"])), "");
    assert_eq!(pair.calls().len(), before + 1);

    // Without hosts the same rows are what they were, and ssh is never run.
    let settings = fs::read_to_string(pair.here.path("jobs.yaml")).unwrap();
    fs::write(pair.here.path("jobs.yaml"), settings.replace(HOSTS, "")).unwrap();
    let calls = pair.calls().len();
    let alone = rows(&ok(&pair.cli(&["ls", "--json"])));
    assert_eq!(alone, std::slice::from_ref(local));
    assert_eq!(pair.calls().len(), calls);
    pair.report(
        "rows.json",
        &serde_json::to_string_pretty(&serde_json::json!({
            "hosts": both.iter().map(|r| r["host"].clone()).collect::<Vec<_>>(),
            "states": both.iter().map(|r| r["status"].clone()).collect::<Vec<_>>(),
        }))
        .unwrap(),
    );
}

#[test]
fn a_host_that_cannot_answer_is_named_and_local_rows_still_print() {
    let pair = Pair::new("remote_failures");
    let here = pair.launch_here("local work");
    let mut report = String::new();
    for (mode, says) in [
        (
            "down",
            "desk: unreachable: ssh: connect to host desk.invalid port 22: Operation timed out",
        ),
        (
            "locked",
            "desk: unreachable: me@desk.invalid: Permission denied (publickey,password).",
        ),
        ("bare", "desk: cones is not installed there"),
        ("old", "desk: runs cones 0.4.10, too old for remote hosts"),
        (
            "lost",
            "desk: unreachable: connection lost: Connection to desk.invalid closed",
        ),
    ] {
        pair.mode(mode);
        let out = pair.cli(&["ls", "--json"]);
        let listed = rows(&ok(&out));
        assert_eq!(listed.len(), 1, "{mode}");
        assert_eq!(listed[0]["id"], here.as_str());
        assert!(err(&out).contains(says), "{mode}: {}", err(&out));

        let out = pair.cli(&["launch", "--host", "desk", "--dir", "work", "task"]);
        assert!(!out.status.success() && out.stdout.is_empty(), "{mode}");
        // Only a connection that dropped after cones ran leaves it open whether one started.
        let started = match mode {
            "lost" => "the session may have started",
            _ => "nothing was started",
        };
        assert!(err(&out).contains(started), "{mode}: {}", err(&out));
        report += &format!("{mode}: {}", err(&out));
    }
    assert_eq!(pair.registry("desk").len(), 1, "only `lost` reached cones");
    // One given up on may still be running there.
    pair.mode("hang");
    let args = ["launch", "--host", "desk", "--dir", "work", "task"];
    let out = pair.cli_within("1000", &args);
    assert!(
        err(&out).contains("may have started") && err(&out).contains("no answer in 1s"),
        "{}",
        err(&out)
    );
    pair.report("failures.txt", &report);
}

#[test]
fn a_launch_carries_the_prompt_and_folder_intact_and_runs_none_of_it() {
    let pair = Pair::new("remote_launch");
    let folder = "-it's $(touch PWNED) `touch PWNED` \"q\" \\ dir";
    fs::create_dir_all(pair.here.path("desk").join(folder)).unwrap();
    let prompt = "--model '\"; touch PWNED; $(touch PWNED) `touch PWNED` $HOME \\\\ \\n\n\
                  }\n' second line\n!! %s ~ * שלום 🚧";
    let dir = format!("--dir={folder}");
    let id = ok(&pair.cli(&[
        "launch",
        "--host",
        "desk",
        &dir,
        "--harness=claude",
        "--",
        prompt,
    ]));
    let id = id.trim().strip_prefix("desk:").expect("a marked id");
    assert_eq!(pair.registry("desk"), [id]);
    assert!(pair.registry("home").is_empty());

    // The other machine's own ledger says what its cones was given.
    let ledger = fs::read_to_string(pair.here.path("desk/.cones/launches.jsonl")).unwrap();
    let submitted = rows(&ledger)
        .into_iter()
        .map(|mut r| r["data"].take())
        .find(|r| r["prompt"].is_string())
        .expect("a recorded prompt");
    assert_eq!(submitted["prompt"], prompt);
    assert!(
        submitted["cwd"].as_str().unwrap().ends_with(folder),
        "{submitted}"
    );
    let found = std::process::Command::new("find")
        .arg(pair.here.root.path())
        .args(["-name", "PWNED"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&found.stdout), "");

    // Nothing of ours is on ssh's command line, which cannot ask and gives up on its own.
    let call = &pair.calls()[0];
    let args: Vec<&str> = call["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert_eq!(args[args.len() - 3..], ["--", "desk-alias", "/bin/sh -s"]);
    for option in ["BatchMode=yes", "ConnectTimeout=5"] {
        assert!(args.windows(2).any(|w| w == ["-o", option]), "{args:?}");
    }
    pair.report("prompt.txt", submitted["prompt"].as_str().unwrap());

    // What the remote refuses comes back in its own words, and local-only options are refused.
    let out = pair.cli(&["launch", "--host", "desk", "--dir", "missing", "task"]);
    assert!(
        err(&out).contains("desk: launch directory"),
        "{}",
        err(&out)
    );
    let out = pair.cli(&["launch", "--host", "nowhere", "--dir", "~", "task"]);
    assert!(err(&out).contains("no host nowhere; `hosts` lists desk"));
    let out = pair.cli(&["launch", "--host", "desk", "--dir", "~", "--wait", "task"]);
    assert!(!out.status.success());
    assert_eq!(pair.registry("desk").len(), 1);
}

#[test]
fn commands_that_stop_at_this_machine_refuse_a_remote_id() {
    let pair = Pair::new("remote_refusals");
    let here = pair.launch_here("local work");
    // The same native id on both machines, the case a bare id would get wrong.
    let entry = format!(".claude/sessions/{here}.json");
    fs::create_dir_all(pair.here.path("desk/.claude/sessions")).unwrap();
    fs::copy(
        pair.here.path("home").join(&entry),
        pair.here.path("desk").join(&entry),
    )
    .unwrap();
    let there = format!("desk:{here}");
    let listed = ok(&pair.cli(&["ls", "--json"]));
    assert!(
        rows(&listed).iter().any(|r| r["id"] == there.as_str()),
        "{listed}"
    );
    let registered = fs::read_to_string(pair.here.path("home").join(&entry)).unwrap();
    let calls = pair.calls().len();
    let mut report = String::new();
    for args in [
        &["stop", &there][..],
        &["stop", "--force", &there],
        &["rm", &there],
        &["send", &there, "hello"],
        &["show", &there],
        &["resume", &there],
        &["fork", &there],
        &["wait", &there],
        &["rename", &there, "name"],
        &["adopt", &there, "--parent", &here],
        &["adopt", &here, "--parent", &there],
        &["place", &there],
        &["place", &there, "set", "pinned"],
        &["btw", &there, "why"],
        &["compact", &there],
        &["comms", "send", &there, "hello"],
        &["comms", "wait", "--id", &there],
        &["launch", "--dir", ".", "--parent", &there, "task"],
        &["__attach", &there],
        &["__logs", &there],
    ] {
        let out = pair.cli(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", err(&out));
        assert!(
            err(&out).contains(&format!("{there} is on desk, and `cones "))
                && err(&out).contains("does not reach remote hosts yet"),
            "{args:?}: {}",
            err(&out)
        );
        assert!(out.stdout.is_empty(), "{args:?}");
        report += &err(&out).replace(&here, "ID");
    }
    assert_eq!(pair.calls().len(), calls, "a refusal asked the remote");
    let after = fs::read_to_string(pair.here.path("home").join(&entry)).unwrap();
    assert_eq!(after, registered);
    assert_eq!(pair.registry("home"), [here.as_str()]);
    let live = rows(&ok(&pair.cli(&["ls", "--json", "--dir", "."])));
    assert_eq!(live[0]["id"], here.as_str());
    pair.report("refusals.txt", &report);
}

#[test]
fn hosts_are_checked_when_the_settings_are_read() {
    let pair = Pair::new("remote_config");
    let path = pair.here.path("jobs.yaml");
    let settings = fs::read_to_string(&path).unwrap().replace(HOSTS, "");
    let mut report = String::new();
    for (hosts, says) in [
        ("[{name: desk, ssh: -oProxyCommand=evil}]", "start with `-`"),
        ("[{name: desk, ssh: 'desk evil'}]", "hold spaces"),
        ("[{name: 'a:b', ssh: desk}]", "ASCII letters"),
        (
            "[{name: desk, ssh: a}, {name: desk, ssh: b}]",
            "listed twice",
        ),
        ("[{name: desk}]", "missing field `ssh`"),
    ] {
        fs::write(&path, format!("{settings}hosts: {hosts}\n")).unwrap();
        let out = pair.cli(&["ls"]);
        assert!(!out.status.success(), "{hosts}");
        assert!(err(&out).contains(says), "{hosts}: {}", err(&out));
        report += &err(&out);
    }
    assert!(pair.calls().is_empty());
    fs::write(&path, &settings).unwrap();
    ok(&pair.cli(&["config", "set", "hosts", "[{name: desk, ssh: desk-alias}]"]));
    // The written setting is read back: the host is asked.
    assert_eq!(ok(&pair.cli(&["ls", "--json"])), "");
    assert_eq!(pair.calls().len(), 1);
    pair.report("refused.txt", &report);
}

#[test]
fn the_dashboard_lists_starts_and_refuses_remote_sessions() {
    let mut pair = Pair::new("remote_dashboard");
    let here = pair.launch_here("local work");
    pair.launch_there("remote work");
    pair.start("20000");
    let screen = pair.here.wait_for("the remote row", |s| {
        s.contains("desk · 1 session") && s.contains("desk:~/work")
    });
    assert!(
        screen.contains("~/project") || screen.contains("/project"),
        "{screen}"
    );
    pair.here.capture("both-machines");

    // Up from the menu wraps to the last row, which is the remote one.
    pair.here.press("up", b"\x1b[A");
    for _ in 0..12 {
        if pair.here.screen().contains("listed here only") {
            break;
        }
        pair.here.press("up", b"\x1b[A");
    }
    pair.here.wait_text("Type to start a new agent on desk");
    pair.here.capture("selected");
    for (name, key, says) in [
        ("enter", &b"\r"[..], "cones cannot open it from here yet"),
        (
            "ctrl+x",
            b"\x18",
            "cones cannot stop or remove it from here yet",
        ),
        (
            "ctrl+x again",
            b"\x18",
            "cones cannot stop or remove it from here yet",
        ),
        ("ctrl+n", b"\x0e", "cones cannot rename it from here yet"),
        ("ctrl+y", b"\x19", "cones cannot fork it from here yet"),
        (
            "ctrl+d",
            b"\x04",
            "cones cannot start a coordinator there from here yet",
        ),
        ("ctrl+t", b"\x14", "cones cannot place it from here yet"),
        (
            "ctrl+o",
            b"\x0f",
            "cones cannot change its launch settings from here yet",
        ),
    ] {
        pair.here.press(name, key);
        pair.here.wait_text(says);
        // Moving on clears it, so the next one is read afresh.
        pair.here.press("left", b"\x1b[D");
        pair.here
            .wait_for("a clear line", |s| !s.contains("from here yet"));
    }
    // The dashboard's peek adds a row of the fake Claude's own; ours is still there.
    assert!(pair.registry("home").contains(&here));
    assert_eq!(pair.registry("desk").len(), 1);

    pair.here.typed("it's $(touch PWNED) work");
    pair.here.wait_text("start claude on desk");
    pair.here.press("enter", b"\r");
    pair.here.wait_text("started claude on desk · desk:");
    pair.here.wait_text("desk · 2 sessions");
    pair.here.capture("started");
    let local = fs::read_to_string(pair.here.path("state/launches.jsonl")).unwrap();
    assert!(!local.contains("PWNED"), "started locally: {local}");
    let ledger = fs::read_to_string(pair.here.path("desk/.cones/launches.jsonl")).unwrap();
    assert!(
        rows(&ledger)
            .iter()
            .any(|r| r["data"]["prompt"] == "it's $(touch PWNED) work"
                && r["data"]["cwd"].as_str().unwrap().ends_with("/desk/work")),
        "{ledger}"
    );

    // The host goes away: its rows stay and say how old they are.
    pair.mode("down");
    pair.here.press("ctrl+r", b"\x12");
    let screen = pair.here.wait_text("desk · unreachable · last answer");
    assert!(
        screen.contains("2 sessions") && screen.contains("desk:~/work"),
        "{screen}"
    );
    assert!(screen.contains("Operation timed out"), "{screen}");
    pair.here.capture("unreachable");

    // A start it cannot take gives the prompt back.
    pair.here.typed("try again");
    pair.here.press("enter", b"\r");
    pair.here.wait_for("the failure and the prompt", |s| {
        s.contains("claude on desk failed") && s.contains("› try again")
    });
    pair.mode("ok");
    pair.here.press("ctrl+r", b"\x12");
    pair.here.wait_text("desk · 2 sessions");
    pair.here.capture("back");
    pair.here.keep_as("ssh.jsonl", "ssh.jsonl");
}

#[test]
fn a_host_that_never_answers_leaves_the_dashboard_responsive() {
    let mut pair = Pair::new("remote_hang");
    pair.launch_here("local work");
    pair.mode("hang");
    let began = Instant::now();
    pair.start("4000");
    pair.here.wait_text("desk · connecting");
    // Every key is drawn while the ssh is still out: it cannot end before its four seconds.
    pair.here.typed("typed while waiting");
    pair.here.wait_text("typed while waiting");
    pair.here.capture("connecting");
    assert!(
        began.elapsed() > Duration::from_secs(4)
            || pair.here.screen().contains("desk · connecting"),
        "the read ended early:\n{}",
        pair.here.screen()
    );
    pair.here.wait_for("the reason", |s| {
        s.contains("desk · unreachable") && s.contains("no answer in 4s")
    });
    pair.here.capture("gave-up");
    assert!(pair.here.running());
}
