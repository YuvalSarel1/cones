//! The real dashboard binary in a pty, read through a vt100 screen. No model is called.
//!
//! `Dashboard` owns a disposable HOME, state dir, jobs file and project folder, starts
//! `cones` on a pseudo terminal and keeps the screen it draws. Flows press keys and wait
//! for text, then `capture` the screen. Each test leaves its artifact under
//! `$CARGO_TARGET_TMPDIR/e2e/<test>/`: the numbered screens it asserted on, the keys it
//! pressed, and the files cones wrote, with the fixture root shown as `$ROOT` so a rerun
//! produces the same artifact. Flow tests live in `dashboard_*.rs` beside this file.
use serde_json::Value;
use std::{
    fmt::Write as _,
    fs,
    io::{Read, Write},
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub fn json_files(dir: &Path) -> Vec<Value> {
    let mut out: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .map(|p| serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap())
        .collect();
    out.sort_by_key(|v: &Value| v["pid"].as_u64().or(v["session"]["pid"].as_u64()));
    out
}

/// The host records cones keeps for the processes it owns.
pub fn hosted(d: &Dashboard) -> Vec<Value> {
    json_files(&d.path("state/terminals"))
}

fn open_folders(root: &Path, dirs: &[PathBuf]) {
    fs::write(
        root.join("state/open-folders.json"),
        serde_json::to_vec(dirs).unwrap(),
    )
    .unwrap();
}

/// The tap formula's `url` line, the only line the update check reads.
pub fn formula(version: &str) -> String {
    format!(
        "class Cones < Formula\n  url \"https://github.com/YuvalSarel1/cones/archive/refs/tags/v{version}.tar.gz\"\nend\n"
    )
}

pub const ROWS: u16 = 35;
pub const COLS: u16 = 140;
const HARNESSES: [&str; 11] = [
    "claude", "codex", "pi", "opencode", "gemini", "cursor", "copilot", "amp", "droid", "kimi",
    "grok",
];

pub struct Dashboard {
    pub root: tempfile::TempDir,
    child: Option<Child>,
    master: Option<std::fs::File>,
    screen: Arc<Mutex<vt100::Parser>>,
    /// Every byte the dashboard wrote, for escapes the screen does not keep.
    output: Arc<Mutex<Vec<u8>>>,
    artifact: PathBuf,
    shots: usize,
    keys: String,
    /// The binary `start` runs; `cones` under test unless a test places a copy elsewhere.
    pub exe: PathBuf,
    /// Start with `--trace`, which logs every timing sample.
    pub trace: bool,
    /// More environment for the dashboard, after the fixture's own.
    pub env: Vec<(&'static str, &'static str)>,
}

impl Dashboard {
    /// A fixture with every harness disabled except `enabled`. Nothing starts yet, so a test
    /// can write transcripts, registries or jobs first.
    pub fn new(test: &str, enabled: &[&str]) -> Self {
        let root = tempfile::Builder::new()
            .prefix("cones-e2e-")
            .tempdir_in("/tmp")
            .unwrap();
        for dir in ["state", "home/.local/bin", "project"] {
            fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        let mut jobs = String::from("version: 4\ndefaults:\n");
        for h in HARNESSES {
            let _ = writeln!(jobs, "  {h}_enabled: {}", enabled.contains(&h));
        }
        jobs.push_str("jobs: []\n");
        fs::write(root.path().join("jobs.yaml"), jobs).unwrap();
        let project = root.path().join("project");
        open_folders(root.path(), &[project]);
        // A fresh tap formula at this version, so no dashboard checks GitHub for updates.
        fs::write(
            root.path().join("state/formula.rb"),
            formula(env!("CARGO_PKG_VERSION")),
        )
        .unwrap();
        // A fresh price snapshot, so no dashboard downloads prices from models.dev.
        let prices = cones::cost::Catalog::parse(
            br#"{"fixture":{"models":{"fixture":{"cost":{"input":1,"output":1}}}}}"#,
            chrono::Utc::now(),
        )
        .unwrap();
        fs::write(
            root.path().join("state/prices.json"),
            serde_json::to_vec(&prices).unwrap(),
        )
        .unwrap();
        let artifact = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join("e2e")
            .join(test);
        let _ = fs::remove_dir_all(&artifact);
        fs::create_dir_all(&artifact).unwrap();
        Self {
            root,
            child: None,
            master: None,
            screen: Arc::new(Mutex::new(vt100::Parser::new(ROWS, COLS, 0))),
            output: Arc::default(),
            artifact,
            shots: 0,
            keys: String::new(),
            exe: PathBuf::from(env!("CARGO_BIN_EXE_cones")),
            trace: false,
            env: Vec::new(),
        }
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    pub fn home(&self) -> PathBuf {
        self.path("home")
    }

    /// Keep `dirs` open in the list, as `+ add folder` would, replacing the project folder.
    pub fn open_folders(&self, dirs: &[PathBuf]) {
        open_folders(self.root.path(), dirs);
    }

    pub fn project(&self) -> PathBuf {
        self.path("project")
    }

    /// Put `fixture` (a file under tests/fixtures) on the launch path as `name`.
    pub fn install(&self, name: &str, fixture: &str) {
        crate::install_fixture(fixture, self.path("home/.local/bin").join(name));
    }

    fn env(&self) -> Vec<(&'static str, PathBuf)> {
        let home = self.home();
        vec![
            ("HOME", home.clone()),
            ("CLAUDE_CONFIG_DIR", home.join(".claude")),
            ("CODEX_HOME", home.join(".codex")),
            ("PI_CODING_AGENT_DIR", home.join(".pi")),
            ("XDG_DATA_HOME", home.join(".local/share")),
            ("SHELL", PathBuf::from("/bin/zsh")),
            ("TERM", PathBuf::from("xterm-256color")),
        ]
    }

    /// Run one `cones` command against this fixture, as an agent's shell would.
    pub fn cli(&self, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
        let mut command = Command::new(&self.exe);
        command
            .args(["--jobs".as_ref(), self.path("jobs.yaml").as_os_str()])
            .args(["--state-dir".as_ref(), self.path("state").as_os_str()])
            .args(args)
            .current_dir(self.project())
            .env_remove("CODEX_THREAD_ID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .envs(self.env())
            .env("CONES_TEST_FAST", "1")
            .envs(env.iter().copied())
            .stdin(Stdio::null());
        command.output().unwrap()
    }

    /// Start the dashboard and wait for its first frame.
    pub fn start(&mut self) {
        let (mut master, mut slave) = (0, 0);
        let mut size = libc::winsize {
            ws_row: ROWS,
            ws_col: COLS,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            )
        };
        assert_eq!(opened, 0, "openpty");
        let slave = unsafe { OwnedFd::from_raw_fd(slave) };
        let mut command = Command::new(&self.exe);
        command
            .arg(if self.trace { "--trace" } else { "--debug" })
            .current_dir(self.project())
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        command.args([
            "--jobs".as_ref(),
            self.path("jobs.yaml").as_os_str(),
            "--state-dir".as_ref(),
            self.path("state").as_os_str(),
        ]);
        for name in [
            "ZDOTDIR",
            "CONES_ZDOTDIR",
            "OPENCODE_DB",
            "OPENCODE_TUI_CONFIG",
            "AWS_PROFILE",
            "CLAUDE_CODE_USE_BEDROCK",
        ] {
            command.env_remove(name);
        }
        command.envs(self.env()).env("CONES_TEST_FAST", "1");
        command.envs(self.env.iter().copied());
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        let master = unsafe { std::fs::File::from_raw_fd(master) };
        let mut reader = master.try_clone().unwrap();
        let screen = self.screen.clone();
        let output = self.output.clone();
        let ghostty = self.env.contains(&("TERM_PROGRAM", "ghostty"));
        let start = output.lock().unwrap().len();
        let mut answered = false;
        std::thread::spawn(move || {
            let mut buf = [0; 65536];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                screen.lock().unwrap().process(&buf[..n]);
                let mut output = output.lock().unwrap();
                output.extend_from_slice(&buf[..n]);
                // Answer once, after the last probe, even if the PTY split the query.
                let query = b"\x1b]11;?\x1b\\";
                let probe = &output[start..];
                if !answered && probe.windows(query.len()).any(|w| w == query) {
                    answered = true;
                    if ghostty && probe.windows(6).any(|w| w == b"\x1b_Gi=3") {
                        reader.write_all(b"\x1b_Gi=31;OK\x1b\\").unwrap();
                    }
                    reader
                        .write_all(b"\x1b]10;rgb:e4e4/e4e4/e4e4\x07\x1b]11;rgb:1414/1414/1414\x07")
                        .unwrap();
                }
            }
        });
        self.child = Some(child);
        self.master = Some(master);
        self.wait_for("first frame", |s| !s.trim().is_empty());
    }

    /// The screen as plain text, one line per row, trailing spaces trimmed.
    pub fn screen(&self) -> String {
        let parser = self.screen.lock().unwrap();
        let mut out = String::new();
        for row in parser.screen().rows(0, COLS) {
            out.push_str(row.trim_end());
            out.push('\n');
        }
        out
    }

    /// The foreground colour of the first cell of the first `text` on the screen.
    pub fn colour_of(&self, text: &str) -> Option<vt100::Color> {
        self.cell_of(text).map(|c| c.fgcolor())
    }

    /// The OSC 8 target of the first cell of the first `text` on the screen.
    pub fn link_of(&self, text: &str) -> Option<String> {
        let cell = self.cell_of(text)?;
        let parser = self.screen.lock().unwrap();
        parser.screen().link(cell.link()).map(|url| url.to_string())
    }

    /// Every OSC 7 working directory the dashboard named, in order, as `file://` URLs.
    pub fn reported_dirs(&self) -> Vec<String> {
        let output = self.output.lock().unwrap();
        let text = String::from_utf8_lossy(&output);
        text.split("\x1b]7;")
            .skip(1)
            .filter_map(|rest| rest.split_once("\x1b\\").map(|(url, _)| url.to_owned()))
            .collect()
    }

    /// Every graphics command the dashboard wrote, in order, without its escape and end.
    pub fn graphics(&self) -> Vec<String> {
        let output = self.output.lock().unwrap();
        String::from_utf8_lossy(&output)
            .split("\x1b_G")
            .skip(1)
            .filter_map(|rest| rest.split_once("\x1b\\").map(|(c, _)| c.to_owned()))
            .collect()
    }

    /// What the dashboard wrote after leaving the alternate screen, for the shell's screen.
    pub fn handed_back(&self) -> Vec<u8> {
        let output = self.output.lock().unwrap();
        let at = output.windows(8).rposition(|w| w == b"\x1b[?1049l");
        at.map_or_else(Vec::new, |at| output[at + 8..].to_vec())
    }

    /// The first cell of the first `text` on the screen.
    /// The cell at a 1-based (column, row), as a mouse report names it.
    pub fn cell_at(&self, x: usize, y: usize) -> Option<vt100::Cell> {
        let parser = self.screen.lock().unwrap();
        parser.screen().cell(y as u16 - 1, x as u16 - 1).cloned()
    }

    pub fn cell_of(&self, text: &str) -> Option<vt100::Cell> {
        let parser = self.screen.lock().unwrap();
        let screen = parser.screen();
        for row in 0..ROWS {
            let mut line = String::new();
            let mut cols = Vec::new();
            for col in 0..COLS {
                if let Some(cell) = screen.cell(row, col)
                    && !cell.is_wide_continuation()
                {
                    let text = cell.contents();
                    let text = if text.is_empty() { " " } else { text };
                    cols.extend(std::iter::repeat_n(col, text.len()));
                    line.push_str(text);
                }
            }
            if let Some(at) = line.find(text) {
                return screen.cell(row, cols[at]).cloned();
            }
        }
        None
    }

    /// Wait until `ready` holds on a settled screen, failing with the last screen. Settled
    /// means unchanged across two reads: one action can draw several frames (a notice, then the
    /// reloaded table), and callers assert on more than what they waited for. A working row's
    /// spinner steps every 160ms, so its glyphs do not count as a change; otherwise a loaded
    /// machine can miss every still moment before a 2s ctrl+x mark expires.
    pub fn wait_for(&self, what: &str, mut ready: impl FnMut(&str) -> bool) -> String {
        let still = |s: &str| s.replace(['▁', '▂', '▃', '▄', '▅', '▆', '▇'], "▁");
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut last = String::new();
        loop {
            let screen = self.screen();
            if ready(&screen) {
                let frame = still(&screen);
                if frame == last {
                    return screen;
                }
                last = frame;
            } else {
                last.clear();
            }
            if Instant::now() > deadline {
                panic!("timed out waiting for {what}; screen:\n{screen}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until the screen shows `text`.
    pub fn wait_text(&self, text: &str) -> String {
        self.wait_for(&format!("{text:?}"), |s| s.contains(text))
    }

    pub fn select_down(&mut self, title: &str) {
        self.navigate("down", b"\x1b[B", title, |s| {
            s.lines()
                .find(|l| l.contains("▌ "))
                .is_some_and(|l| l.contains(title))
        });
    }

    pub fn up_to(&mut self, hint: &str) {
        self.navigate("up", b"\x1b[A", hint, |s| s.contains(hint));
    }

    /// Send one arrow at a time so a delayed frame cannot make us overshoot.
    fn navigate(&mut self, key: &str, bytes: &[u8], what: &str, ready: impl Fn(&str) -> bool) {
        let at = |s: &str| s.lines().position(|l| l.contains("▌ "));
        let mut screen = self.screen();
        for _ in 0..ROWS {
            if ready(&screen) {
                return;
            }
            let before = at(&screen);
            self.burst(key, bytes);
            screen = self.wait_for(what, |s| {
                ready(s) || at(s).is_some_and(|row| Some(row) != before)
            });
        }
        panic!("no row {what}:\n{screen}");
    }

    /// Wait until any file at `rel` satisfies `ready`, then return its contents.
    pub fn wait_file(&self, rel: &str, mut ready: impl FnMut(&str) -> bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let text = fs::read_to_string(self.path(rel)).unwrap_or_default();
            if ready(&text) {
                return text;
            }
            if Instant::now() > deadline {
                panic!(
                    "timed out waiting for {rel}:\n{text}\nscreen:\n{}",
                    self.screen()
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Send raw bytes, recorded by `label` in the artifact's key log.
    pub fn press(&mut self, label: &str, bytes: &[u8]) {
        self.burst(label, bytes);
        // One crossterm event per write; a burst can be read as a paste.
        std::thread::sleep(Duration::from_millis(15));
    }

    /// Send raw bytes with no pause after, so the next write can land within one read window.
    pub fn burst(&mut self, label: &str, bytes: &[u8]) {
        let _ = writeln!(self.keys, "{label}");
        let master = self.master.as_mut().expect("dashboard started");
        master.write_all(bytes).unwrap();
        master.flush().unwrap();
    }

    pub fn typed(&mut self, text: &str) {
        let _ = writeln!(self.keys, "type {text:?}");
        for c in text.chars() {
            let mut buf = [0; 4];
            let master = self.master.as_mut().expect("dashboard started");
            master
                .write_all(c.encode_utf8(&mut buf).as_bytes())
                .unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    /// Save the screen as the next numbered artifact and return it.
    pub fn capture(&mut self, label: &str) -> String {
        self.shots += 1;
        let screen = self.screen();
        fs::write(
            self.artifact.join(format!("{:02}-{label}.txt", self.shots)),
            self.rooted(&screen),
        )
        .unwrap();
        let _ = writeln!(self.keys, "# capture {:02}-{label}", self.shots);
        screen
    }

    /// Copy a file cones wrote into the artifact.
    pub fn keep(&self, rel: &str) {
        self.keep_as(rel, &rel.replace('/', "_"));
    }

    /// Copy a file cones wrote into the artifact under `name`, for a file kept at several steps.
    pub fn keep_as(&self, rel: &str, name: &str) {
        let text = fs::read_to_string(self.path(rel)).unwrap();
        fs::write(self.artifact.join(name), self.rooted(&text)).unwrap();
    }

    fn rooted(&self, text: &str) -> String {
        let root = self.root.path().display().to_string();
        // macOS reaches /tmp as /private/tmp.
        text.replace(&format!("/private{root}"), "$ROOT")
            .replace(&root, "$ROOT")
    }

    /// Ctrl+C twice, then wait for exit.
    pub fn quit(&mut self) {
        self.press("ctrl+c", b"\x03");
        self.burst("ctrl+c", b"\x03");
        self.wait_exit();
    }

    pub fn running(&mut self) -> bool {
        self.child.as_mut().unwrap().try_wait().unwrap().is_none()
    }

    pub fn wait_exit(&mut self) {
        let child = self.child.as_mut().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "dashboard did not quit:\n{}",
                self.screen()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Dashboard {
    fn drop(&mut self) {
        let _ = fs::write(self.artifact.join("keys.txt"), &self.keys);
        if std::thread::panicking() {
            let _ = fs::copy(
                self.path("state/tui-debug.log"),
                self.artifact.join("tui-debug.log"),
            );
        }
        eprintln!("e2e artifact: {}", self.artifact.display());
        if let Some(child) = self.child.as_mut()
            && child.try_wait().ok().flatten().is_none()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
        // Stop every host this fixture started and every process its registries name.
        let terminals = self.path("state/terminals");
        for entry in fs::read_dir(terminals).into_iter().flatten().flatten() {
            if let Ok(record) = fs::read_to_string(entry.path())
                && let Ok(value) = serde_json::from_str::<serde_json::Value>(&record)
                && let Some(pid) = value["session"]["pid"].as_i64()
            {
                unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            }
        }
        let sessions = self.home().join(".claude/sessions");
        for entry in fs::read_dir(sessions).into_iter().flatten().flatten() {
            if let Ok(record) = fs::read_to_string(entry.path())
                && let Ok(value) = serde_json::from_str::<serde_json::Value>(&record)
                && let Some(pid) = value["pid"].as_i64()
            {
                unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            }
        }
    }
}

#[test]
fn smoke_the_dashboard_draws_the_open_folder() {
    let mut d = Dashboard::new("smoke", &[]);
    d.start();
    let screen = d.capture("first-frame");
    assert!(screen.contains("no sessions here"), "{screen}");
    assert!(screen.contains("terminal (zsh)"), "{screen}");
    // A row drawn wider than measured clips at the edge instead of wrapping and scrolling the frame.
    let drawn = d.output.lock().unwrap().clone();
    let entered = drawn.windows(8).position(|w| w == b"\x1b[?1049h");
    let unwrapped = drawn.windows(5).position(|w| w == b"\x1b[?7l");
    assert!(
        entered.zip(unwrapped).is_some_and(|(e, u)| u > e),
        "autowrap stays on in the frame"
    );
    d.quit();
    // Only escape sequences reach the shell's screen: a printed byte moves its prompt off column 0.
    let handed = d.handed_back();
    assert!(
        handed.windows(5).any(|w| w == b"\x1b[?7h"),
        "the shell gets autowrap back: {handed:?}"
    );
    assert!(handed.starts_with(b"\x1b"), "{handed:?}");
    assert!(
        !handed.contains(&0x18),
        "Ghostty prints CAN as a cell: {handed:?}"
    );
}

/// Every frame is a synchronized update, so its opening escape counts the frames drawn.
fn frames_during(d: &Dashboard, window: Duration) -> usize {
    let count = |d: &Dashboard| {
        d.output
            .lock()
            .unwrap()
            .windows(8)
            .filter(|w| w == b"\x1b[?2026h")
            .count()
    };
    let before = count(d);
    std::thread::sleep(window);
    count(d) - before
}

/// An idle dashboard draws once per refresh rather than on every animation tick. Each frame
/// wakes the terminal's renderer, so a still screen that kept drawing cost the terminal CPU for
/// nothing.
#[test]
fn idle_dashboard_draws_once_per_refresh() {
    let mut d = Dashboard::new("idle_frames", &[]);
    d.start();
    let screen = d.capture("idle");
    assert!(screen.contains("no sessions here"), "{screen}");
    let frames = frames_during(&d, Duration::from_secs(4));
    // A tick-driven dashboard drew 40 frames in 4 seconds; a refresh a second draws about 4.
    let report = format!(
        "idle, 4 s: 1 to 8 frames: {}\n",
        if (1..=8).contains(&frames) {
            "yes"
        } else {
            "no"
        }
    );
    fs::write(d.artifact.join("frames.txt"), &report).unwrap();
    assert!(!report.contains(": no"), "{report}counted {frames}");
    d.quit();
}
