//! Remote hosts end to end: this machine's `cones` and its dashboard, a fake `ssh` on PATH and
//! the other machine's own `cones` in a home of its own. The network is never used and no model
//! is called. Each test leaves what it asserted on under `$CARGO_TARGET_TMPDIR/e2e/<test>/`.
use crate::dashboard::Dashboard;
use serde_json::Value;
use std::{
    fs,
    os::unix::fs::symlink,
    path::PathBuf,
    process::Output,
    time::{Duration, Instant},
};

const HOSTS: &str = "hosts:\n  - name: desk\n    ssh: desk-alias\n";

/// A cones that records what it was asked and answers what the test wrote.
const ECHO: &str = r#"#!/usr/bin/python3
import json, os, pathlib, sys
if sys.argv[1:] == ["--version"]:
    sys.exit(print("cones 9.0.0") or 0)
root = pathlib.Path(os.environ["ECHO_ROOT"])
with open(root / "argv.jsonl", "a") as log:
    log.write(json.dumps(sys.argv[1:]) + "\n")
said = json.loads((root / "said").read_text())
sys.stdout.write(said["out"])
sys.stderr.write(said["err"])
sys.exit(said["code"])
"#;

/// This machine, and `desk`, whose home holds its own cones, settings, state and fake Claude.
struct Pair {
    here: Dashboard,
    path: String,
}

impl Pair {
    fn new(test: &str) -> Self {
        Self::with(test, &["claude"])
    }

    fn with(test: &str, harnesses: &[&str]) -> Self {
        let here = Dashboard::new(test, harnesses);
        here.install("claude", "fake_harness.py");
        for dir in [
            "bin",
            "bare",
            "old/.local/bin",
            "echo/.local/bin",
            "desk/.local/bin",
            "desk/.cones",
            "desk/work",
        ] {
            fs::create_dir_all(here.path(dir)).unwrap();
        }
        crate::install_fixture("fake_ssh.py", here.path("bin/ssh"));
        symlink(
            env!("CARGO_BIN_EXE_cones"),
            here.path("desk/.local/bin/cones"),
        )
        .unwrap();
        let bin = here.path("desk/.local/bin");
        for harness in harnesses {
            crate::install_fixture("fake_harness.py", bin.join(harness));
        }
        for (file, text) in [
            ("old/.local/bin/cones", "#!/bin/sh\necho cones 0.4.10\n"),
            ("echo/.local/bin/cones", ECHO),
        ] {
            let file = here.path(file);
            fs::write(&file, text).unwrap();
            let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
            fs::set_permissions(&file, mode).unwrap();
        }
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
            // A local preview attaches to the existing session, just as it does on desk.
            ("FAKE_NATIVE", "1"),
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
    // Nor does silence say it never ran: here it did.
    pair.mode("cut");
    let args = ["launch", "--host", "desk", "--dir", "work", "task"];
    let out = pair.cli(&args);
    assert!(err(&out).contains("may have started"), "{}", err(&out));
    assert_eq!(pair.registry("desk").len(), 2);
    // One given up on may still be running there.
    pair.mode("hang");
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
        &["adopt", &there, "--parent", &here][..],
        &["adopt", &here, "--parent", &there],
        &["place", &there],
        &["place", &there, "set", "pinned"],
        &["comms", "send", &there, "hello"],
        &["comms", "wait", "--id", &there],
        &["launch", "--dir", ".", "--parent", &there, "task"],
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
fn a_command_on_a_remote_id_acts_there_and_never_here() {
    let pair = Pair::new("remote_actions");
    let here = pair.launch_here("local work");
    // The same native id on both machines, the case a bare id would get wrong.
    let entry = format!(".claude/sessions/{here}.json");
    let first = pair.launch_there("remote work");
    let first = first.strip_prefix("desk:").unwrap();
    let theirs = pair.here.path("desk/.claude/sessions");
    let twin: String = fs::read_to_string(theirs.join(format!("{first}.json"))).unwrap();
    fs::write(
        pair.here.path("desk").join(&entry),
        twin.replace(first, &here).replace(&first[..8], &here[..8]),
    )
    .unwrap();
    fs::remove_file(theirs.join(format!("{first}.json"))).unwrap();
    let there = format!("desk:{here}");
    let registered = fs::read_to_string(pair.here.path("home").join(&entry)).unwrap();

    assert_eq!(
        ok(&pair.cli(&["wait", &there, "--timeout", "30"])),
        format!("{there}\tidle\n")
    );
    let out = pair.cli(&["wait", &there, &here]);
    assert!(err(&out).contains("one machine"), "{}", err(&out));
    // Neither a job's name nor a folder there is taken for a session.
    for target in ["desk:daily", "desk:~/work", "desk:"] {
        let out = pair.cli(&["rm", target]);
        assert_eq!(out.status.code(), Some(1), "{target}");
        assert!(err(&out).contains("nothing was done"), "{}", err(&out));
    }
    // Nor is a job there that happens to be named like the session.
    let settings = pair.here.path("desk/.cones/config.yaml");
    let text = fs::read_to_string(&settings).unwrap();
    let job = format!(
        "jobs:\n  - name: {here}\n    harness: claude\n    schedule: '0 0 1 1 *'\n    \
         cwd: {}\n    prompt: yearly\n",
        pair.here.path("desk/work").display()
    );
    assert!(text.contains("jobs: []\n"));
    fs::write(&settings, text.replace("jobs: []\n", &job)).unwrap();
    let said = ok(&pair.cli(&["rm", &there]));
    let kept = fs::read_to_string(&settings).unwrap();
    assert!(kept.contains(&job), "the job was deleted: {kept}");
    assert!(said.contains(&there), "{said}");
    assert!(pair.registry("desk").is_empty());
    let native = fs::read_to_string(pair.here.path("desk/.claude/native.log")).unwrap();
    assert!(native.contains(&format!("rm {}", &here[..8])), "{native}");
    let after = fs::read_to_string(pair.here.path("home").join(&entry)).unwrap();
    assert_eq!(after, registered);
    assert!(!pair.here.path("home/.claude/native.log").exists());
    let live = rows(&ok(&pair.cli(&["ls", "--json"])));
    assert_eq!(live.len(), 1);
    assert_eq!(live[0]["id"], here.as_str());
    pair.report("removed.txt", &said.replace(&here, "ID"));
}

#[test]
fn a_command_on_a_remote_id_carries_its_arguments_intact() {
    let pair = Pair::new("remote_forward");
    pair.mode("echo");
    let id = "0199f2a4-7c1e-7000-8000-00000000a11d";
    let there = format!("desk:{id}");
    let text = "-x it's \"$(touch PWNED)\" `touch PWNED` \\\n}\nשלום";
    let say = |out: &str, err: &str, code: i32| {
        let said = serde_json::json!({"out": out, "err": err, "code": code});
        fs::write(pair.here.path("said"), said.to_string()).unwrap();
    };
    let mut asked = Vec::new();
    for (args, want) in [
        (
            &["send", &there, "--", text][..],
            &["send", "--", id, text][..],
        ),
        (&["rename", &there, "--", text], &["rename", "--", id, text]),
        (&["stop", &there], &["stop", "--", id]),
        (&["stop", "--force", &there], &["stop", "--force", "--", id]),
        (&["resume", &there], &["resume", "--", id]),
        (&["compact", &there], &["compact", "--", id]),
        (
            &["btw", &there, "--model=m", "--timeout", "9", "--", text],
            &["btw", "--model=m", "--timeout=9.000", "--", id, text],
        ),
        (
            &["show", &there, "--tail", "3", "--json"],
            &["show", "--tail=3", "--json", "--", id],
        ),
    ] {
        say(&format!("did {id}\n"), "", 0);
        let out = ok(&pair.cli(args));
        // What acts on a session names it as it is named here; a conversation is left alone.
        let shown = match args[0] {
            "btw" | "show" => format!("did {id}\n"),
            _ => format!("did {there}\n"),
        };
        assert_eq!(out, shown, "{args:?}");
        let log = fs::read_to_string(pair.here.path("argv.jsonl")).unwrap();
        let last: Vec<String> = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        assert_eq!(last, want, "{args:?}");
        asked.push(last);
    }
    say("0199f2a4-fork\n", "claude fork running detached\n", 0);
    assert_eq!(ok(&pair.cli(&["fork", &there])), "desk:0199f2a4-fork\n");
    say(&format!("{id}\tclaude\t/work\ttitle\n  a match\n"), "", 0);
    let found = ok(&pair.cli(&["search", "--host", "desk", "--limit", "2", "--", "-it's"]));
    assert_eq!(found, format!("{there}\tclaude\t/work\ttitle\n  a match\n"));

    say(
        &format!("{{\"entries\":[{{\"key\":{{\"session_id\":\"{id}\"}}}}]}}\n"),
        "",
        0,
    );
    let found = ok(&pair.cli(&["search", "--host", "desk", "--json", "x"]));
    let found: Value = serde_json::from_str(&found).unwrap();
    assert_eq!(found["host"], "desk");
    assert_eq!(found["entries"][0]["id"], there.as_str());
    assert_eq!(found["entries"][0]["key"]["session_id"], id);

    // Its errors name the host and its exit code comes through.
    say("", &format!("cones: {id} is working on a turn\n"), 1);
    let out = pair.cli(&["stop", &there]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        err(&out),
        format!("cones: desk: {there} is working on a turn\n")
    );
    say("timeout\n", "", 2);
    let out = pair.cli(&["btw", &there, "why"]);
    assert_eq!(out.status.code(), Some(2));
    let out = pair.cli(&["wait", &there, "--timeout", "0.2"]);
    assert_eq!(
        (out.status.code(), &out.stdout[..]),
        (Some(2), &b"timeout\n"[..])
    );

    // An id no harness writes goes nowhere, and a lost answer is not called a failure.
    let calls = pair.calls().len();
    for bad in ["desk:--force", "desk:a b", "desk:$(x)", "desk:"] {
        for verb in ["stop", "__attach", "compact"] {
            let out = pair.cli(&[verb, bad]);
            assert!(err(&out).contains("is not a session id"), "{}", err(&out));
        }
    }
    assert_eq!(pair.calls().len(), calls);
    pair.mode("cut");
    let out = pair.cli(&["send", &there, "hello"]);
    assert!(err(&out).contains("may have been done"), "{}", err(&out));
    pair.mode("down");
    let out = pair.cli(&["send", &there, "hello"]);
    assert!(err(&out).contains("nothing was done"), "{}", err(&out));
    pair.report("argv.json", &serde_json::to_string_pretty(&asked).unwrap());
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
fn the_dashboard_lists_starts_and_acts_on_remote_sessions() {
    let mut pair = Pair::new("remote_dashboard");
    let here = pair.launch_here("local work");
    let there = pair.launch_there("remote work");
    let there = there.strip_prefix("desk:").unwrap().to_owned();
    pair.start("20000");
    let screen = pair.here.wait_for("the remote row", |s| {
        s.contains("desk · 1 session") && s.contains("desk:~/work")
    });
    assert!(
        screen.contains("~/project") || screen.contains("/project"),
        "{screen}"
    );
    // One count over both machines, and one set of columns.
    let screen = pair
        .here
        .wait_for("both in the header", |s| s.contains("2 idle"));
    let columns: Vec<Vec<usize>> = screen
        .lines()
        .filter(|l| l.contains("title") && l.contains("context") && l.contains("model"))
        .map(|l| {
            let at = ["title", "context", "activity", "model", "age"];
            at.iter().map(|c| l.find(c).unwrap()).collect()
        })
        .collect();
    assert_eq!(columns.len(), 2, "{screen}");
    assert_eq!(columns[0], columns[1], "{screen}");
    pair.here.capture("both-machines");

    // Up from the menu wraps to the last row, which is the remote one.
    pair.here.up_to("Type to start a new agent on desk");
    pair.here.capture("selected");
    for (name, key, says) in [
        (
            "ctrl+d",
            &b"\x04"[..],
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
    assert_eq!(pair.registry("home"), [here.as_str()]);
    assert_eq!(pair.registry("desk"), [there.as_str()]);

    // The session itself in the pane, typed into and left running.
    pair.here.press("enter", b"\r");
    pair.here
        .wait_text(&format!("attached to {} COLORTERM=truecolor", &there[..8]));
    pair.here.typed("hello desk");
    pair.here.press("enter", b"\r");
    pair.here.wait_text("heard hello desk");
    pair.here.capture("attached");
    let calls = pair.calls();
    let pane = calls.iter().find(|c| c["args"][0] == "-t").unwrap();
    let args = pane["args"].to_string();
    for own in [r#""-e","none""#, "ControlPath=none", "BatchMode=yes"] {
        assert!(args.contains(own), "{args}");
    }
    // The link drops: the pane says so, and nothing there was stopped.
    pair.mode("down");
    pair.here.wait_text("cones stopped nothing there");
    pair.here.capture("dropped");
    pair.mode("ok");
    pair.here.press("ctrl+r", b"\x12");
    pair.here.wait_text("desk · 1 session");
    assert_eq!(pair.registry("desk"), [there.as_str()]);
    pair.here.press("enter", b"\r");
    pair.here.wait_text(&format!("attached to {}", &there[..8]));
    pair.here.press("ctrl+z", b"\x1a");
    pair.here.wait_text("Type to start a new agent on desk");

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

    // ctrl+x twice takes the selected one off the host's own list, and no local one.
    pair.here.press("ctrl+u", b"\x15");
    pair.here.press("ctrl+x", b"\x18");
    pair.here.wait_text("ctrl+x again to delete it on desk");
    pair.here.press("ctrl+x", b"\x18");
    pair.here.wait_text("desk · 1 session");
    assert_eq!(pair.registry("desk").len(), 1);
    assert_eq!(pair.registry("home"), [here.as_str()]);

    // A folder there with no session yet is added by HOST:PATH and started in.
    fs::create_dir_all(pair.here.path("desk/fresh")).unwrap();
    pair.here.up_to("enter add folder");
    pair.here.typed("desk:~/fresh");
    pair.here.press("enter", b"\r");
    pair.here.wait_text("desk:~/fresh added");
    pair.here.wait_text("no sessions here");
    pair.here.typed("start in the fresh one");
    pair.here.press("enter", b"\r");
    pair.here.wait_text("started claude on desk");
    pair.here
        .wait_for("its row in place of the empty one", |s| {
            s.contains("desk:~/fresh") && !s.contains("no sessions here")
        });
    pair.here.capture("fresh-folder");
    pair.here.keep_as("ssh.jsonl", "ssh.jsonl");
}

#[test]
fn a_client_in_a_cones_terminal_there_opens_here_and_outlives_the_pane() {
    let mut pair = Pair::with("remote_terminal", &["claude", "pi"]);
    let there = ok(&pair.cli(&[
        "launch",
        "--host=desk",
        "--dir=work",
        "--harness=pi",
        "remote pi work",
    ]));
    let there = there.trim().to_owned();
    pair.start("20000");
    pair.here.wait_text("desk · 1 session");
    pair.here.up_to("agent on desk");
    pair.here.press("enter", b"\r");
    pair.here.wait_text("pi fixture ready");
    // ssh gave the launch no terminal to describe, and the client still draws in color.
    pair.here.wait_text("color xterm-256color truecolor");
    pair.here.typed("typed over ssh");
    pair.here.wait_text("typed over ssh");
    pair.here.capture("attached");
    pair.here.press("ctrl+z", b"\x1a");
    // Closing the dashboard ends the client's view and not the client.
    pair.here.press("ctrl+c", b"\x03");
    pair.here.press("ctrl+c", b"\x03");
    pair.here.wait_for("the dashboard to end", |_| true);
    let listed = rows(&ok(&pair.cli(&["ls", "--json"])));
    let row = listed.iter().find(|r| r["host"] == "desk");
    let id = row.expect("still running")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let said = ok(&pair.cli(&["stop", "--force", &id]));
    let after = rows(&ok(&pair.cli(&["ls", "--json"])));
    assert!(after.iter().all(|r| r["host"] != "desk"), "{after:?}");
    pair.report("stopped.txt", &format!("{}\n", said.contains("desk:")));
    assert!(there.starts_with("desk:"), "{there}");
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

const PHONE: &str = "3021cc60-185c-5afd-aee1-106ba1b96a19";

impl Pair {
    /// A session on `desk` that `claude remote-control` runs for a phone: no terminal, a binary
    /// named by its version, and Claude's marker beside the transcript.
    fn phone_session(&self) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        let work = self.here.path("desk/work").canonicalize().unwrap();
        let key: String = work
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let project = self.here.path("desk/.claude/projects").join(key);
        let marker = project.join(PHONE).join("remote-control");
        fs::create_dir_all(&marker).unwrap();
        fs::write(marker.join(format!("{PHONE}.jsonl")), "{}\n").unwrap();
        let said = |role: &str, content: Value| {
            serde_json::json!({
                "type": role, "uuid": uuid::Uuid::new_v4().to_string(), "sessionId": PHONE,
                "cwd": work, "timestamp": "2026-12-25T16:14:33.075Z",
                "message": {"role": role, "content": content},
            })
            .to_string()
        };
        let reply = serde_json::json!([{"type": "text", "text": "on it"}]);
        let lines = [
            said("user", "asked from the phone".into()),
            said("assistant", reply),
        ];
        fs::write(
            project.join(format!("{PHONE}.jsonl")),
            lines.join("\n") + "\n",
        )
        .unwrap();
        let child = std::process::Command::new("/bin/sleep")
            .arg0(self.here.path("desk/.local/share/claude/versions/2.1.358"))
            .arg("600")
            .spawn()
            .unwrap();
        let registry = self.here.path("desk/.claude/sessions");
        fs::create_dir_all(&registry).unwrap();
        fs::write(
            registry.join(format!("{PHONE}.json")),
            serde_json::json!({
                "pid": child.id(), "sessionId": PHONE, "cwd": work, "kind": "interactive",
                "status": "idle", "entrypoint": "sdk-cli",
                "name": "work-d7", "nameSource": "derived",
            })
            .to_string(),
        )
        .unwrap();
        child
    }

    fn native_log(&self) -> String {
        fs::read_to_string(self.here.path("desk/.claude/native.log")).unwrap_or_default()
    }
}

/// A session started from a phone, taken over by its `HOST:ID`: its client is stopped and the
/// conversation resumed under its own id, with Remote Control kept so the phone still has it.
#[test]
fn a_phone_session_there_is_taken_over_by_id_and_stays_on_the_phone() {
    let pair = Pair::new("phone_cli");
    let mut phone = pair.phone_session();
    let id = format!("desk:{PHONE}");
    let listed = rows(&ok(&pair.cli(&["ls", "--json"])));
    let row = listed.iter().find(|r| r["id"] == id.as_str()).unwrap();
    assert_eq!(row["session"]["remote_control"], true, "{row}");
    assert_eq!(row["session"]["title"], "asked from the phone", "{row}");

    // Without the flag a running session is left alone.
    let refused = pair.cli(&["resume", &id]);
    assert!(!refused.status.success());
    assert!(
        err(&refused).contains("already running"),
        "{}",
        err(&refused)
    );
    assert!(
        phone.try_wait().unwrap().is_none(),
        "the phone's client was stopped"
    );

    let reaper = std::thread::spawn(move || phone.wait().unwrap());
    assert_eq!(ok(&pair.cli(&["resume", "--take-over", &id])).trim(), id);
    assert!(!reaper.join().unwrap().success(), "stopped by a signal");
    let log = pair.native_log();
    assert!(log.contains(&format!("--resume {PHONE}")), "{log}");
    assert!(
        log.contains("--remote-control=asked from the phone"),
        "{log}"
    );
    let listed = rows(&ok(&pair.cli(&["ls", "--json"])));
    let mine: Vec<_> = listed.iter().filter(|r| r["id"] == id.as_str()).collect();
    assert_eq!(mine.len(), 1, "{listed:?}");
    assert_eq!(mine[0]["session"]["kind"], "bg", "{listed:?}");
    assert!(mine[0]["session"]["remote_control"].is_null(), "{listed:?}");

    // It is an ordinary background session now, so there is nothing to take over.
    let again = pair.cli(&["resume", "--take-over", &id]);
    assert!(!again.status.success());
    assert!(
        err(&again).contains("already runs where cones can open it"),
        "{}",
        err(&again)
    );
}

/// The same from the dashboard: Enter on the host's row offers the take-over, and choosing it
/// opens the session in the pane here.
#[test]
fn enter_on_a_phone_session_there_takes_it_over_and_opens_it() {
    let mut pair = Pair::new("phone_dashboard");
    let mut phone = pair.phone_session();
    let reaper = std::thread::spawn(move || phone.wait().unwrap());
    pair.start("20000");
    pair.here.wait_text("desk · 1 session");
    pair.here.up_to("Type to start a new agent on desk");
    pair.here.wait_text("take over");
    pair.here.press("enter", b"\r");
    pair.here.wait_text("the phone follows it");
    pair.here.capture("menu");
    assert!(!pair.native_log().contains("--resume"), "asked first");
    pair.here.press("enter", b"\r");
    pair.here.wait_text(&format!("attached to {}", &PHONE[..8]));
    pair.here.capture("attached");
    reaper.join().unwrap();
    pair.here.typed("hello from here");
    pair.here.press("enter", b"\r");
    pair.here.wait_text("heard hello from here");
    assert!(pair.native_log().contains("--remote-control"));
}

/// T3 thread ids hold colons, which no harness id does, and there is no client to join: Enter
/// here watches the conversation there.
#[test]
fn a_t3_thread_there_is_read_messaged_and_watched_from_here() {
    let mut pair = Pair::with("remote_t3", &["claude", "codex", "grok"]);
    let db = crate::t3::fixture(&pair.here.path("desk"), &pair.here.path("desk/work"));
    crate::t3::streaming(&db);
    for table in [
        "threads",
        "provider_threads",
        "runs",
        "runtime_requests",
        "messages",
        "turn_items",
    ] {
        db.execute_batch(&format!(
            "UPDATE orchestration_v2_projection_{table} SET thread_id='mcp:launch:'||thread_id"
        ))
        .unwrap();
    }
    let id = "desk:mcp:launch:thread-c";
    let shown = ok(&pair.cli(&["show", id]));
    assert!(shown.contains("first prompt"), "{shown}");
    let said = ok(&pair.cli(&["send", id, "note from here"]));
    assert!(said.contains(id), "{said}");
    let sent = fs::read_to_string(pair.here.path("desk/mcp:launch:thread-c.sent")).unwrap();
    assert!(sent.contains("note from here"), "{sent}");
    let refused = err(&pair.cli(&["stop", id]));
    assert!(refused.contains("T3 Code owns this thread"), "{refused}");

    pair.start("20000");
    pair.here.wait_text("[T3] Trial c");
    pair.here.select_down("Trial c");
    pair.here.press("enter", b"\r");
    pair.here.wait_text("echo visible");
    db.execute_batch(
        r#"INSERT INTO orchestration_v2_projection_turn_items VALUES
        ('mcp:launch:thread-c','c',5,'assistant_message','completed','{"text":"reply from desk"}')"#,
    )
    .unwrap();
    pair.here.wait_text("reply from desk");
    pair.here.capture("watched");
    pair.here.quit();
}
