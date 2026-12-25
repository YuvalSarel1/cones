//! The agents folder's fixture, shared by every `folder_*` module: a disposable HOME with its
//! own Claude home, STATE_DIR and `~/agents`, the order-following fake Claude of
//! `tests/fixtures/fake_claude_fleet.py` (`$HOME/fake-peer`) on the launch path, and
//! `cones folder serve` for the test's lifetime. Nothing outside the fixture is read or
//! written: no real `~/.cones`, `~/.claude`, `~/agents` or LaunchAgent label.
pub(crate) use crate::wait_until;
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
};

pub struct Folder {
    root: tempfile::TempDir,
    pub work: PathBuf,
    serve: Option<Child>,
}

/// One message the fake Claude took: its prompt or a cross-session note, exact text.
#[derive(Debug, PartialEq, Eq)]
pub struct Received {
    pub session: String,
    /// `prompt` or `socket`.
    pub via: String,
    pub text: String,
}

#[allow(dead_code)] // each piece uses its own share of the helpers
impl Folder {
    pub fn new() -> Self {
        // Short prefix: the fake's socket and cones' terminal host live under /tmp, which macOS
        // bounds at 104 bytes a path.
        let root = tempfile::Builder::new()
            .prefix("cones-folder-")
            .tempdir_in("/tmp")
            .unwrap();
        let path = root.path();
        for dir in ["state", "claude", "work", ".local/bin"] {
            fs::create_dir_all(path.join(dir)).unwrap();
        }
        crate::install_fixture("fake_claude_fleet.py", path.join(".local/bin/claude"));
        fs::write(path.join("fake-peer"), "").unwrap();
        // Claude alone is offered, so no other native home is scanned and the machine's own
        // sessions cannot reach these assertions.
        fs::write(
            path.join("jobs.yaml"),
            "version: 4\ndefaults:\n  codex_enabled: false\n  pi_enabled: false\n  \
             opencode_enabled: false\n  gemini_enabled: false\n  cursor_enabled: false\n  \
             copilot_enabled: false\n  amp_enabled: false\n  droid_enabled: false\n  \
             kimi_enabled: false\n  grok_enabled: false\njobs: []\n",
        )
        .unwrap();
        let work = path.join("work").canonicalize().unwrap();
        Self {
            root,
            work,
            serve: None,
        }
    }

    /// The fixture with `cones folder serve` running until it is dropped or `stop_serve`.
    pub fn serving() -> Self {
        let mut f = Self::new();
        f.start_serve();
        f
    }

    pub fn home(&self) -> &Path {
        self.root.path()
    }

    pub fn state(&self) -> PathBuf {
        self.home().join("state")
    }

    pub fn claude(&self) -> PathBuf {
        self.home().join("claude")
    }

    /// `~/agents` in the fixture's HOME.
    pub fn agents(&self) -> PathBuf {
        self.home().join("agents")
    }

    /// `cones ARGS` as the fixture's user, from the work folder.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cones"));
        command
            .args(["--jobs", self.home().join("jobs.yaml").to_str().unwrap()])
            .args(["--state-dir", self.state().to_str().unwrap()])
            .args(args)
            .current_dir(&self.work);
        self.environment(&mut command);
        command
    }

    fn environment(&self, command: &mut Command) {
        if self.home().join(".local/bin/ssh").exists() {
            command
                .env(
                    "PATH",
                    format!("{}/.local/bin:/usr/bin:/bin", self.home().display()),
                )
                .env("FAKE_SSH", self.home());
        }
        command
            .env("HOME", self.home())
            .env("CONES_TEST_FAST", "1")
            .env("CLAUDE_CONFIG_DIR", self.claude())
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("OPENCODE_DB")
            .env_remove("OPENCODE_TUI_CONFIG");
    }

    pub fn cones(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    pub fn start_serve(&mut self) {
        self.start_service(self.command(&["folder", "serve"]));
    }

    pub fn start_service(&mut self, mut command: Command) {
        assert!(self.serve.is_none(), "the service is already running");
        self.serve = Some(
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(fs::File::create(self.home().join("serve.err")).unwrap())
                .spawn()
                .unwrap(),
        );
        // Ready once it has published: until then the commands say it is not installed.
        wait_until("the folder's first pass", || {
            self.agents().join("help").is_file()
        });
    }

    /// Kill the service the way launchd does on a crash: no chance to tidy up.
    pub fn stop_serve(&mut self) {
        if let Some(mut child) = self.serve.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// `~/agents/SCRIPT ARGS`, as an agent or the user runs it: the script names cones itself.
    pub fn script(&self, script: &str, args: &[&str]) -> Output {
        // The install test exercises direct execution. Run the same files with their
        // interpreter here so each fresh copy needs no executable startup scan.
        let mut command = Command::new("/bin/sh");
        command
            .arg(self.agents().join(script))
            .args(args)
            .current_dir(&self.work);
        self.environment(&mut command);
        command.output().unwrap()
    }

    /// A file under `~/agents`, or `None` while it does not exist.
    pub fn read(&self, path: &str) -> Option<String> {
        fs::read_to_string(self.agents().join(path)).ok()
    }

    /// A fake Claude session started through `cones launch` in the work folder, by session id.
    pub fn launch(&self, prompt: &str) -> String {
        let out = self.cones(&[
            "launch",
            "--dir",
            self.work.to_str().unwrap(),
            "--harness",
            "claude",
            prompt,
        ]);
        assert!(out.status.success(), "{}", stderr(&out));
        stdout(&out)
    }

    /// Every message the fake Claude sessions took, in the order they took them.
    pub fn received(&self) -> Vec<Received> {
        fs::read_to_string(self.home().join("claude-received.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let v: Value = serde_json::from_str(line).unwrap();
                Received {
                    session: v["session"].as_str().unwrap().to_owned(),
                    via: v["via"].as_str().unwrap().to_owned(),
                    text: v["text"].as_str().unwrap().to_owned(),
                }
            })
            .collect()
    }

    /// The last answer the fake wrote to `session`'s transcript, once its turn has ended.
    pub fn last_answer(&self, session: &str) -> Option<String> {
        let path = fs::read_dir(self.claude().join("projects"))
            .ok()?
            .filter_map(|d| Some(d.ok()?.path().join(format!("{session}.jsonl"))))
            .find(|p| p.exists())?;
        fs::read_to_string(path)
            .ok()?
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .rfind(|m| m["message"]["stop_reason"] == "end_turn")
            .and_then(|m| {
                m["message"]["content"][0]["text"]
                    .as_str()
                    .map(str::to_owned)
            })
    }

    /// The daemon writes the answer before marking the job done. A prior turn's
    /// idle status alone doesn't mean this message has been processed.
    pub fn answered(&self, id: &str, answer: &str) {
        let job = self.claude().join(format!("jobs/{}/state.json", &id[..8]));
        wait_until(&format!("the completed answer {answer:?}"), || {
            self.last_answer(id).as_deref() == Some(answer)
                && fs::read(&job)
                    .is_ok_and(|b| serde_json::from_slice::<Value>(&b).unwrap()["state"] == "done")
        });
    }

    /// The fake's `hold NAME` order has started its turn and is holding it.
    pub fn held(&self, name: &str) {
        wait_until(&format!("the turn holding {name}"), || {
            self.home().join(format!("{name}.held")).exists()
        });
    }

    /// Let the turn holding `name` go on.
    pub fn release(&self, name: &str) {
        fs::write(self.home().join(name), "").unwrap();
    }

    /// Until a whole service pass that began after this call has published. A new draft's
    /// status comes from a pass that listed the folder after the draft was made; the pass
    /// that publishes a second one read the roster after the first was seen.
    pub fn pass(&self) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static PROBES: AtomicUsize = AtomicUsize::new(0);
        for _ in 0..2 {
            let name = format!("pass-{}", PROBES.fetch_add(1, Ordering::Relaxed));
            fs::create_dir(self.agents().join(&name)).unwrap();
            wait_until("a service pass", || {
                self.read(&format!("{name}/status"))
                    .is_some_and(|s| s.starts_with("draft\n"))
            });
        }
    }

    /// Every process the fake started: they end with the HOME, but a test kills its own.
    fn daemons(&self) -> Vec<i32> {
        fs::read_to_string(self.home().join("fixture-daemons"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.parse().ok())
            .collect()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        self.stop_serve();
        let home = self.home().canonicalize().unwrap();
        for pid in self.daemons().into_iter().filter(|p| works_in(*p, &home)) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
}

/// Whether `pid` works in `home`: a recorded pid the system gave to somebody else since does not.
fn works_in(pid: i32, home: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = size_of_val(&info) as i32;
    let at = (&raw mut info).cast();
    let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, at, size) };
    let cwd = unsafe { std::ffi::CStr::from_ptr(info.pvi_cdir.vip_path.as_ptr().cast()) };
    got == size && Path::new(std::ffi::OsStr::from_bytes(cwd.to_bytes())).starts_with(home)
}

pub fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

pub fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).trim().to_owned()
}

#[test]
fn a_launched_fake_claude_logs_its_prompt_and_a_note_and_answers_both() {
    let f = Folder::new();
    let id = f.launch("say hello");
    wait_until("the prompt's answer", || {
        f.last_answer(&id).as_deref() == Some("hello")
    });

    // Plain `cones send` puts a sender line in front of the first line; the fake ignores a
    // line that is no order, so the orders start on the second.
    let out = f.cones(&["send", &id, "note\nsay second\nsay line"]);
    assert!(out.status.success(), "{}", stderr(&out));
    wait_until("the note's answer", || {
        f.last_answer(&id).as_deref() == Some("second\nline")
    });

    let got = f.received();
    assert_eq!(got.len(), 2, "{got:?}");
    // Its socket goes with the HOME, also when it is killed.
    let record = fs::read_dir(f.claude().join("sessions"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "json"))
        .and_then(|p| serde_json::from_str::<Value>(&fs::read_to_string(p).ok()?).ok())
        .unwrap();
    let socket = record["messagingSocketPath"].as_str().unwrap();
    assert!(Path::new(socket).starts_with(f.home()), "{socket}");
    assert_eq!(
        got[0],
        Received {
            session: id.clone(),
            via: "prompt".into(),
            text: "say hello".into()
        }
    );
    assert_eq!(
        (got[1].session.as_str(), got[1].via.as_str()),
        (id.as_str(), "socket")
    );
    // `cones send` frames the note in Claude's envelope, and the log keeps its exact bytes.
    assert!(
        got[1].text.starts_with("<cross-session-message ")
            && got[1]
                .text
                .ends_with(" note\nsay second\nsay line\n</cross-session-message>"),
        "{:?}",
        got[1].text
    );
}
