//! PTY-backed viewers rendered through vt100 into the dashboard. Viewer output never
//! reaches the real terminal directly.
//!
//! The vendored vt100 patch lets a scroll region beginning at row zero contribute
//! history while a fixed prompt occupies the rows below it. Interior regions and
//! alternate screens add no history. Unscrolled cell access also lets dashboard
//! layout inspect the live input box without moving the user's history view.
use crate::graphics::{self, Graphics};
use ratatui::{
    buffer::{Buffer, CellDiffOption},
    crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind},
    layout::Rect,
    style::{Color, Modifier, Style},
};
use std::{
    fs::File,
    io::{self, Read, Write},
    num::NonZeroU16,
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd},
        unix::process::{CommandExt, ExitStatusExt},
    },
    path::Path,
    process::{Child, ChildStderr, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};
pub use vt100::MouseProtocolMode;

/// Tell a Claude Code client that images work here, since a launch hides the outer
/// `TERM_PROGRAM`. A value the owner exported stays.
pub(crate) fn show_images(command: &mut Command) {
    let set = std::env::var_os(graphics::CLAUDE_FORCE).is_some()
        || command
            .get_envs()
            .any(|(key, _)| key == graphics::CLAUDE_FORCE);
    if graphics::supported() && !set {
        command.env(graphics::CLAUDE_FORCE, "1");
    }
}

const STDERR_TAIL: usize = 16 * 1024;
/// Input the viewer has not read yet; beyond this it is not reading at all.
const INPUT_CAP: usize = 8 * 1024 * 1024;
/// Bound pump time so output floods cannot block input. Once output arrives, wait briefly
/// between reads to collect macOS's 1 KiB PTY chunks into a frame.
const PUMP_MAX: Duration = Duration::from_millis(50);
const PUMP_WAIT: Duration = Duration::from_millis(1);
const SCROLLBACK: usize = 1000;
/// Draw an unfinished synchronized update after this timeout to avoid freezing the pane.
const SYNC_MAX: Duration = Duration::from_millis(150);

/// Real terminal colors in xterm `rgb:RRRR/GGGG/BBBB` form.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Colors {
    pub fg: String,
    pub bg: String,
}

impl Default for Colors {
    fn default() -> Self {
        Self {
            fg: "rgb:e4e4/e4e4/e4e4".into(),
            bg: "rgb:1414/1414/1414".into(),
        }
    }
}

/// Probe OSC 10/11 after entering raw mode, before crossterm can treat replies as keys.
/// Keep defaults on timeout; unrelated input read during the probe is dropped.
///
/// The probe also asks kitty-protocol terminals (Ghostty, kitty, WezTerm, iTerm2) to
/// disambiguate keys, or they send shift+enter as a bare return; teardown pops it with `[<u`.
/// The flags they then report come back for the log, `None` from a terminal that ignored it.
/// Its reply precedes the colors', so waiting for those collects it too.
pub fn probe_terminal(timeout: Duration) -> (Colors, Option<u16>) {
    let mut out = io::stdout().lock();
    if out
        .write_all(b"\x1b[>1u\x1b[?u")
        .and_then(|()| {
            // Ahead of the colors, so waiting for those collects its answer too.
            if graphics::known_terminal() {
                out.write_all(graphics::QUERY)?;
            }
            out.write_all(b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\")
        })
        .and_then(|()| out.flush())
        .is_err()
    {
        return (Colors::default(), None);
    }
    let mut deadline = Instant::now() + timeout;
    let mut extended = false;
    let mut bytes = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let mut fd = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut fd, 1, left.as_millis() as libc::c_int) };
        if ready < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if ready <= 0 {
            break;
        }
        let mut chunk = [0u8; 256];
        let n = unsafe { libc::read(0, chunk.as_mut_ptr().cast(), chunk.len()) };
        if n <= 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..n as usize]);
        let (fg, bg) = parse_color_replies(&bytes);
        if fg.is_some() && bg.is_some() {
            break;
        }
        // A reply under way is worth one more wait: cut short, its rest would land as keys.
        if !extended && bytes.windows(2).any(|w| w == b"\x1b]") {
            extended = true;
            deadline = Instant::now() + timeout;
        }
    }
    graphics::probed(&bytes);
    let (fg, bg) = parse_color_replies(&bytes);
    let defaults = Colors::default();
    let colors = Colors {
        fg: fg.unwrap_or(defaults.fg),
        bg: bg.unwrap_or(defaults.bg),
    };
    (colors, parse_keyboard_flags(&bytes))
}

/// The kitty keyboard reply `CSI ? flags u`.
fn parse_keyboard_flags(bytes: &[u8]) -> Option<u16> {
    let start = bytes.windows(3).position(|w| w == b"\x1b[?")? + 3;
    let rest = &bytes[start..];
    let end = rest.iter().position(|b| !b.is_ascii_digit())?;
    (rest.get(end) == Some(&b'u'))
        .then(|| std::str::from_utf8(&rest[..end]).ok()?.parse().ok())
        .flatten()
}

fn parse_color_replies(bytes: &[u8]) -> (Option<String>, Option<String>) {
    let find = |code: &[u8]| -> Option<String> {
        let start = bytes.windows(code.len()).position(|w| w == code)? + code.len();
        let rest = &bytes[start..];
        let end = rest
            .iter()
            .position(|&b| b == 0x07 || b == 0x1b)
            .unwrap_or(rest.len());
        let value = std::str::from_utf8(&rest[..end]).ok()?;
        value.starts_with("rgb:").then(|| value.to_owned())
    };
    (find(b"]10;"), find(b"]11;"))
}

/// Answer terminal queries vt100 delegates. Leave kitty keyboard queries unanswered
/// because input uses classic encoding; DA1 lets clients stop waiting.
#[derive(Default)]
pub(crate) struct Replies {
    pub(crate) out: Vec<u8>,
    colors: Colors,
    title: Option<String>,
    return_to_list: bool,
    /// Pre-update screen held until synchronized output ends or times out.
    frozen: Option<(Instant, vt100::Screen)>,
}

impl Replies {
    pub(crate) fn new(colors: Colors) -> Self {
        Self {
            out: Vec::new(),
            colors,
            title: None,
            return_to_list: false,
            frozen: None,
        }
    }

    fn shown<'a>(&'a self, live: &'a vt100::Screen) -> &'a vt100::Screen {
        match &self.frozen {
            Some((since, screen)) if since.elapsed() < SYNC_MAX => screen,
            _ => live,
        }
    }
}

impl vt100::Callbacks for Replies {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        match (i1, i2, params, c) {
            (None, None, _, 'c') => self.out.extend_from_slice(b"\x1b[?62;22c"),
            (None, None, [[6]], 'n') => {
                let (row, col) = screen.cursor_position();
                self.out
                    .extend_from_slice(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
            }
            (Some(b'>'), None, [[0]], 'q') => self.out.extend_from_slice(
                format!("\x1bP>|cones {}\x1b\\", env!("CARGO_PKG_VERSION")).as_bytes(),
            ),
            (Some(b'?'), None, [[2026]], 'h') => {
                if self.frozen.is_none() {
                    self.frozen = Some((Instant::now(), screen.clone()));
                }
            }
            (Some(b'?'), None, [[2026]], 'l') => self.frozen = None,
            _ => {}
        }
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        let reply = match params {
            [b"777", b"cones", b"return"] => {
                self.return_to_list = true;
                return;
            }
            [b"10", b"?"] => format!("\x1b]10;{}\x1b\\", self.colors.fg),
            [b"11", b"?"] => format!("\x1b]11;{}\x1b\\", self.colors.bg),
            _ => return,
        };
        self.out.extend_from_slice(reply.as_bytes());
    }

    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = Some(String::from_utf8_lossy(title).into_owned());
    }
}

pub struct Viewer {
    child: Option<Child>,
    reaped: bool,
    master: File,
    master_open: bool,
    stderr: Option<ChildStderr>,
    errors: Vec<u8>,
    parser: vt100::Parser<Replies>,
    graphics: Graphics,
    /// The tail of the last read that ended inside a UTF-8 sequence, fed first next time.
    partial: Vec<u8>,
    pending_input: Vec<u8>,
    spawned: Instant,
    first_paint: Option<Duration>,
    status: Option<ExitStatus>,
    opencode: Option<crate::opencode::reporting::Reporter>,
    pi: Option<crate::pi::reporting::Reporter>,
    remote: Option<Remote>,
}

struct Remote {
    record: crate::terminal_host::Record,
    input: Vec<u8>,
    display: Option<vt100::Parser>,
    report: Option<NativeReport>,
    report_at: Instant,
}

#[derive(Clone)]
pub(crate) enum NativeReport {
    OpenCode(crate::opencode::reporting::Report),
    Pi(crate::pi::reporting::Report),
}

impl NativeReport {
    fn parse(harness: &str, value: serde_json::Value, pid: u32) -> Option<Self> {
        let bytes = serde_json::to_vec(&value).ok()?;
        match harness {
            "opencode" => {
                crate::opencode::reporting::Report::parse(&bytes, pid).map(Self::OpenCode)
            }
            "pi" => crate::pi::reporting::Report::parse(&bytes, pid).map(Self::Pi),
            _ => None,
        }
    }

    pub(crate) fn apply(&self, row: &mut crate::fleet::Session) {
        match self {
            Self::OpenCode(report) => report.apply(row),
            Self::Pi(report) => report.apply(row),
        }
    }

    fn value(self) -> serde_json::Value {
        match self {
            Self::OpenCode(report) => report.0,
            Self::Pi(report) => report.0,
        }
    }
}

fn nonblocking(fd: i32) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Do not let later harness children inherit PTY descriptors and keep viewers alive.
fn cloexec(fd: i32) -> io::Result<()> {
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn winsize(rows: u16, cols: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows.max(1),
        ws_col: cols.max(2),
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

impl Viewer {
    /// Spawn with shell termios and default signals. Capture stderr separately from the screen.
    pub fn spawn(
        command: Command,
        rows: u16,
        cols: u16,
        normal: Option<&libc::termios>,
        colors: Colors,
    ) -> io::Result<Viewer> {
        Self::spawn_pty(command, rows, cols, normal, colors, false)
    }

    /// Shell prompts and command errors belong on the same terminal as stdout.
    pub fn spawn_terminal(
        command: Command,
        rows: u16,
        cols: u16,
        normal: Option<&libc::termios>,
        colors: Colors,
    ) -> io::Result<Viewer> {
        Self::spawn_pty(command, rows, cols, normal, colors, true)
    }

    fn spawn_pty(
        mut command: Command,
        rows: u16,
        cols: u16,
        normal: Option<&libc::termios>,
        colors: Colors,
        terminal: bool,
    ) -> io::Result<Viewer> {
        let pi = crate::pi::reporting::Reporter::prepare(&mut command)?;
        let mut command = crate::harness::restore_stdin_prompt(command)?;
        // Grok draws its whole screen on stderr; a pipe there leaves the pane blank.
        let terminal = terminal || crate::harness::screen_on_stderr(command.get_program());
        let opencode = crate::opencode::reporting::Reporter::prepare(&mut command)?;
        // A launch drops TERM_PROGRAM, which is how Claude Code and Codex decide a terminal
        // takes OSC 8 links; the pane carries them, so say so unless someone already chose.
        if std::env::var_os("FORCE_HYPERLINK").is_none()
            && !command.get_envs().any(|(key, _)| key == "FORCE_HYPERLINK")
        {
            command.env("FORCE_HYPERLINK", "1");
        }
        // Started over ssh or by a service there is no terminal to inherit these from, and a
        // client that finds none draws without color. The pane is a terminal of its own.
        let term = command
            .get_envs()
            .find(|(key, _)| *key == "TERM")
            .map_or_else(|| std::env::var_os("TERM"), |(_, v)| v.map(Into::into));
        if term.is_none_or(|t| t.is_empty() || t == "dumb") {
            command
                .env("TERM", "xterm-256color")
                .env("COLORTERM", "truecolor");
        }
        show_images(&mut command);
        let (mut master, mut slave) = (-1, -1);
        let mut size = winsize(rows, cols);
        let mut normal = normal.copied();
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                normal.as_mut().map_or(std::ptr::null_mut(), |t| t),
                // macOS takes `*mut winsize`, Linux `*const`; a raw pointer suits both.
                &raw mut size,
            )
        };
        if opened < 0 {
            return Err(io::Error::last_os_error());
        }
        let master = unsafe { File::from_raw_fd(master) };
        let slave = unsafe { File::from_raw_fd(slave) };
        cloexec(master.as_raw_fd())?;
        cloexec(slave.as_raw_fd())?;
        command
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(if terminal {
                Stdio::from(slave.try_clone()?)
            } else {
                Stdio::piped()
            });
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(1, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                for sig in [libc::SIGINT, libc::SIGTSTP, libc::SIGTTOU, libc::SIGTTIN] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                Ok(())
            });
        }
        let spawned = Instant::now();
        let mut child = command.spawn()?;
        drop(slave);
        nonblocking(master.as_raw_fd())?;
        let stderr = child.stderr.take();
        if let Some(stderr) = &stderr {
            nonblocking(stderr.as_raw_fd())?;
        }
        Ok(Viewer {
            child: Some(child),
            reaped: false,
            master,
            master_open: true,
            stderr,
            errors: Vec::new(),
            parser: vt100::Parser::new_with_callbacks(
                size.ws_row,
                size.ws_col,
                SCROLLBACK,
                Replies::new(colors),
            ),
            graphics: Graphics::default(),
            partial: Vec::new(),
            pending_input: Vec::new(),
            spawned,
            first_paint: None,
            status: None,
            opencode,
            pi,
            remote: None,
        })
    }

    pub fn pid(&self) -> u32 {
        self.remote
            .as_ref()
            .and_then(|r| r.record.session.pid)
            .unwrap_or_else(|| self.child.as_ref().unwrap().id())
    }

    pub(crate) fn native_report(&self) -> Option<NativeReport> {
        if let Some(remote) = &self.remote {
            return (remote.report_at.elapsed() < Duration::from_secs(5))
                .then(|| remote.report.clone())
                .flatten();
        }
        self.opencode
            .as_ref()
            .and_then(|r| r.read(self.pid()))
            .map(NativeReport::OpenCode)
            .or_else(|| self.pi.as_ref()?.read(self.pid()).map(NativeReport::Pi))
    }

    /// The note inbox of the reporter this viewer loaded into its own client.
    pub(crate) fn notes(&self) -> Option<std::path::PathBuf> {
        let report = match (&self.opencode, &self.pi) {
            (Some(reporter), _) => &reporter.report,
            (_, Some(reporter)) => &reporter.report,
            _ => return None,
        };
        Some(report.with_file_name("notes"))
    }

    fn kill(&mut self) {
        if !self.reaped
            && let Some(child) = &mut self.child
        {
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.kill();
        }
    }

    pub(crate) fn terminate(&mut self) {
        self.kill();
    }

    /// Readable when a hosted terminal has something to say.
    pub(crate) fn wakes(&self) -> std::os::fd::RawFd {
        self.master.as_raw_fd()
    }

    pub(crate) fn host(&self) -> Option<&crate::terminal_host::Record> {
        self.remote.as_ref().map(|r| &r.record)
    }

    pub(crate) fn attach(record: crate::terminal_host::Record, colors: Colors) -> io::Result<Self> {
        let stream = crate::terminal_host::connect(&record)?;
        let master = unsafe { File::from_raw_fd(stream.into_raw_fd()) };
        Ok(Self {
            child: None,
            reaped: false,
            master,
            master_open: true,
            stderr: None,
            errors: Vec::new(),
            parser: vt100::Parser::new_with_callbacks(24, 80, SCROLLBACK, Replies::new(colors)),
            graphics: Graphics::default(),
            partial: Vec::new(),
            pending_input: Vec::new(),
            spawned: Instant::now(),
            first_paint: None,
            status: None,
            opencode: None,
            pi: None,
            remote: Some(Remote {
                record,
                input: Vec::new(),
                display: None,
                report: None,
                report_at: Instant::now(),
            }),
        })
    }

    pub(crate) fn update_host(&mut self, session: &crate::fleet::Session) {
        // A hosted `claude attach` shows its background session, whose row carries the daemon's
        // pid. The host drops a connection that sends it another process's session.
        if self
            .remote
            .as_ref()
            .is_some_and(|remote| remote.record.session.pid == session.pid)
        {
            self.send(&crate::terminal_host::Request::Update(Box::new(
                session.clone(),
            )));
        }
    }

    fn send(&mut self, request: &crate::terminal_host::Request) {
        match crate::terminal_host::frame(request) {
            Ok(bytes) => {
                self.pending_input.extend(bytes);
                self.flush();
            }
            Err(error) => {
                self.errors.extend(error.to_string().bytes());
                self.master_open = false;
            }
        }
    }

    fn pump_remote(&mut self) -> io::Result<bool> {
        use crate::terminal_host::{Reply, Snapshot};
        if !self.master_open {
            return Err(io::Error::other("terminal connection is unavailable"));
        }
        self.flush();
        let mut bytes = [0; 65536];
        match self.master.read(&mut bytes) {
            Ok(0) if self.status.is_none() => {
                return Err(io::Error::other(
                    "terminal connection closed; work may still be running",
                ));
            }
            Ok(n) => self
                .remote
                .as_mut()
                .unwrap()
                .input
                .extend_from_slice(&bytes[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e),
        }
        let mut dirty = false;
        while let Some(reply) =
            crate::terminal_host::decode::<Reply>(&mut self.remote.as_mut().unwrap().input)?
        {
            match reply {
                Reply::Screen(snapshot) => {
                    let Snapshot {
                        rows,
                        cols,
                        bytes,
                        graphics,
                        reset,
                        alternate,
                        scrolled,
                        title,
                        return_to_list,
                        report,
                        stderr,
                        exit,
                    } = *snapshot;
                    if reset {
                        self.parser.process(b"\x1bc");
                        self.partial.clear();
                    }
                    self.parser.screen_mut().set_size(rows, cols);
                    if self.parser.screen().alternate_screen() != alternate {
                        self.parser.process(if alternate {
                            b"\x1b[?1049h"
                        } else {
                            b"\x1b[?1049l"
                        });
                    }
                    self.graphics.filter(graphics.as_bytes());
                    self.parser.process(&bytes);
                    self.parser.callbacks_mut().out.clear();
                    self.parser.callbacks_mut().title = title;
                    self.parser.callbacks_mut().return_to_list |= return_to_list;
                    if self.first_paint.is_none() && has_text(&bytes) {
                        self.first_paint = Some(self.spawned.elapsed());
                    }
                    self.errors = stderr;
                    self.status = exit.map(ExitStatus::from_raw);
                    let remote = self.remote.as_mut().unwrap();
                    remote.report = report.and_then(|r| {
                        NativeReport::parse(
                            &remote.record.session.harness,
                            r,
                            remote.record.session.pid?,
                        )
                    });
                    remote.report_at = Instant::now();
                    remote.display = scrolled.map(|bytes| {
                        let mut parser = vt100::Parser::new(rows, cols, 0);
                        parser.process(&bytes);
                        parser
                    });
                    dirty = true;
                }
                Reply::Error(error) => return Err(io::Error::other(error)),
                _ => {}
            }
        }
        Ok(dirty)
    }

    pub(crate) fn display_screen(&self) -> &vt100::Screen {
        self.remote
            .as_ref()
            .and_then(|r| r.display.as_ref())
            .map_or_else(|| self.screen(), |p| p.screen())
    }

    /// Image data the displayed screen needs and the terminal around cones does not hold.
    pub(crate) fn missing_images(
        &self,
        loaded: &mut std::collections::HashMap<u32, u64>,
    ) -> Vec<u8> {
        self.graphics.missing(self.display_screen(), loaded)
    }

    pub(crate) fn scrolled(&self) -> bool {
        self.screen().scrollback() != 0 || self.remote.as_ref().is_some_and(|r| r.display.is_some())
    }

    pub(crate) fn snapshot(
        &mut self,
        previous: Option<&vt100::Screen>,
        images_sent: &mut u64,
    ) -> (crate::terminal_host::Snapshot, vt100::Screen) {
        let scrolled = (self.screen().scrollback() > 0).then(|| self.screen().state_formatted());
        let mut live = self.screen().clone();
        live.set_scrollback(0);
        let (rows, cols) = live.size();
        let previous = previous
            .filter(|p| p.size() == live.size() && p.alternate_screen() == live.alternate_screen());
        let bytes = previous.map_or_else(|| live.state_formatted(), |p| live.state_diff(p));
        let snapshot = crate::terminal_host::Snapshot {
            rows,
            cols,
            bytes,
            graphics: self.graphics.since(images_sent),
            reset: previous.is_none(),
            alternate: live.alternate_screen(),
            scrolled,
            title: self.title().map(str::to_owned),
            return_to_list: self.take_return_to_list(),
            report: self.native_report().map(NativeReport::value),
            stderr: self.errors.clone(),
            exit: self.status.map(ExitStatus::into_raw),
        };
        (snapshot, live)
    }

    /// Pump output, replies and queued input; return whether the screen changed.
    /// Kill stopped clients without affecting the daemon-owned agent.
    pub fn pump(&mut self) -> io::Result<bool> {
        if self.remote.is_some() {
            return self.pump_remote();
        }
        if self.status.is_none() {
            let mut status = 0;
            let waited = unsafe {
                libc::waitpid(
                    self.child.as_ref().unwrap().id() as i32,
                    &mut status,
                    libc::WNOHANG | libc::WUNTRACED,
                )
            };
            if waited < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            } else if waited > 0 {
                if libc::WIFSTOPPED(status) {
                    self.kill();
                } else {
                    self.reaped = true;
                    self.status = Some(ExitStatus::from_raw(status));
                }
            }
        }
        let mut dirty = false;
        let mut bytes = [0u8; 8192];
        let started = Instant::now();
        while self.master_open {
            match self.master.read(&mut bytes) {
                Ok(0) => self.master_open = false,
                Ok(n) => {
                    self.ingest(&bytes[..n]);
                    dirty = true;
                    if started.elapsed() >= PUMP_MAX {
                        break;
                    }
                }
                Err(e) if e.raw_os_error() == Some(libc::EIO) => self.master_open = false,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // Only output already arriving is worth waiting for; an idle viewer
                    // returns at once, or every loop turn would cost a millisecond per viewer.
                    if !dirty
                        || started.elapsed() >= PUMP_MAX
                        || !readable(self.master.as_raw_fd(), PUMP_WAIT)
                    {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        // After the exit, drain what is there and stop: a descendant that inherited stderr
        // is not waited for.
        while let Some(stderr) = &mut self.stderr {
            match stderr.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) => {
                    self.errors.extend_from_slice(&bytes[..n]);
                    if self.errors.len() > STDERR_TAIL {
                        let extra = self.errors.len() - STDERR_TAIL;
                        self.errors.drain(..extra);
                        if self.status.is_some() {
                            break;
                        }
                    }
                    if started.elapsed() >= PUMP_MAX {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        self.flush();
        Ok(dirty && self.parser.callbacks().frozen.is_none())
    }

    /// Feed complete UTF-8 code points: splitting a two-byte character across vte calls
    /// can discard the following ASCII byte.
    fn ingest(&mut self, read: &[u8]) {
        let mut chunk = std::mem::take(&mut self.partial);
        chunk.extend(self.graphics.filter(read));
        let keep = utf8_tail(&chunk);
        self.partial = chunk.split_off(chunk.len() - keep);
        if chunk.is_empty() {
            return;
        }
        if self.first_paint.is_none() && has_text(&chunk) {
            self.first_paint = Some(self.spawned.elapsed());
        }
        self.parser.process(&chunk);
        let replies = std::mem::take(&mut self.parser.callbacks_mut().out);
        self.pending_input.extend_from_slice(&replies);
    }

    fn drain(&mut self) {
        while !self.pending_input.is_empty() && self.master_open && self.status.is_none() {
            match self.master.write(&self.pending_input) {
                Ok(0) => break,
                Ok(n) => {
                    self.pending_input.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }

    /// Queue input; terminate a viewer that exceeds `INPUT_CAP` without consuming it.
    pub fn write(&mut self, bytes: &[u8]) {
        if self.remote.is_some() {
            self.send(&crate::terminal_host::Request::Input(bytes.to_vec()));
            return;
        }
        self.parser.screen_mut().set_scrollback(0);
        self.pending_input.extend_from_slice(bytes);
        self.flush();
    }

    /// A shell widget requests navigation only after checking its live editor buffer.
    pub fn take_return_to_list(&mut self) -> bool {
        std::mem::take(&mut self.parser.callbacks_mut().return_to_list)
    }

    /// Write queued input, and stop a viewer that has let it pile past `INPUT_CAP`,
    /// whether the queue is user keys or the parser's replies to the client's queries.
    fn flush(&mut self) {
        self.drain();
        if self.pending_input.len() > INPUT_CAP {
            self.pending_input.clear();
            self.errors
                .extend_from_slice(b"\nviewer input queue exceeded 8 MiB\n");
            self.kill();
            if self.remote.is_some() {
                self.master_open = false;
            }
        }
    }

    /// Scroll back by `lines` (negative moves forward); return whether the view moved.
    pub fn scroll(&mut self, lines: i32) -> bool {
        if self.remote.is_some() {
            self.send(&crate::terminal_host::Request::Scroll(lines));
            return lines != 0;
        }
        let before = self.parser.screen().scrollback();
        let after = (before as i64 + i64::from(lines)).clamp(0, SCROLLBACK as i64);
        self.parser.screen_mut().set_scrollback(after as usize);
        self.parser.screen().scrollback() != before
    }

    /// Resize both emulator and PTY, sending SIGWINCH only when the size changes.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        let size = winsize(rows, cols);
        if self.parser.screen().size() == (size.ws_row, size.ws_col) {
            return;
        }
        self.parser.screen_mut().set_size(size.ws_row, size.ws_col);
        if self.remote.is_some() {
            self.send(&crate::terminal_host::Request::Resize(
                size.ws_row,
                size.ws_col,
            ));
            return;
        }
        unsafe {
            libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size);
        }
    }

    pub fn screen(&self) -> &vt100::Screen {
        self.parser.callbacks().shown(self.parser.screen())
    }

    pub fn exited(&self) -> Option<ExitStatus> {
        self.status
    }

    pub fn stderr_tail(&self) -> &[u8] {
        &self.errors
    }

    pub fn first_paint(&self) -> Option<Duration> {
        self.first_paint
    }

    pub fn title(&self) -> Option<&str> {
        self.parser.callbacks().title.as_deref()
    }
}

const REAP: Duration = Duration::from_secs(2);

impl Drop for Viewer {
    /// Drain the PTY while reaping: macOS can keep a killed leader in exit state
    /// until its unread output is consumed, blocking a plain wait.
    fn drop(&mut self) {
        if self.remote.is_some() {
            return;
        }
        if self.reaped {
            return;
        }
        self.kill();
        let pid = self.child.as_ref().unwrap().id() as i32;
        let deadline = Instant::now() + REAP;
        let mut bytes = [0u8; 8192];
        loop {
            let mut status = 0;
            let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            let interrupted =
                waited < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted;
            if waited != 0 && !interrupted {
                return;
            }
            while self.master_open {
                match self.master.read(&mut bytes) {
                    Ok(0) => self.master_open = false,
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => self.master_open = false,
                }
            }
            if let Some(stderr) = &mut self.stderr {
                while let Ok(n) = stderr.read(&mut bytes) {
                    if n == 0 {
                        break;
                    }
                }
            }
            if Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn readable(fd: i32, timeout: Duration) -> bool {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut poll, 1, timeout.as_millis() as libc::c_int) > 0 }
}

fn utf8_tail(bytes: &[u8]) -> usize {
    for back in 1..=3.min(bytes.len()) {
        let b = bytes[bytes.len() - back];
        if b & 0xc0 == 0x80 {
            continue;
        }
        let need = match b {
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            _ => return 0,
        };
        return if back < need { back } else { 0 };
    }
    0
}

/// Approximate first text for timing; a split escape sequence may count one read early.
fn has_text(chunk: &[u8]) -> bool {
    let mut i = 0;
    while i < chunk.len() {
        let b = chunk[i];
        if b == 0x1b {
            i += 1;
            match chunk.get(i) {
                Some(b'[') => {
                    i += 1;
                    while i < chunk.len() && !(0x40..=0x7e).contains(&chunk[i]) {
                        i += 1;
                    }
                }
                Some(b']' | b'P' | b'_' | b'^') => {
                    i += 1;
                    while i < chunk.len() && chunk[i] != 0x07 && chunk[i] != 0x1b {
                        i += 1;
                    }
                    if chunk.get(i) == Some(&0x1b) {
                        i += 1;
                    }
                }
                // ESC, intermediates, one final byte: charset designations and the like.
                Some(_) => {
                    while i < chunk.len() && (0x20..=0x2f).contains(&chunk[i]) {
                        i += 1;
                    }
                }
                None => return false,
            }
            i += 1;
        } else if b >= 0x20 && b != 0x7f {
            return true;
        } else {
            i += 1;
        }
    }
    false
}

fn color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// Render clipped cells; the caller draws the real terminal cursor. A narrow cell inside an
/// OSC 8 link carries the link's escapes around its text, with its width forced to one so
/// ratatui does not count the target, and the terminal around cones opens it on its own
/// link click. Wide cells are drawn without their link. A path printed as plain text that
/// names an existing file or folder, from `base` when relative, is drawn as a `file://` link.
pub fn render(screen: &vt100::Screen, area: Rect, buf: &mut Buffer, base: &Path) {
    let (rows, cols) = screen.size();
    for row in 0..rows.min(area.height) {
        let paths = path_links(screen, row, cols.min(area.width), base);
        for col in 0..cols.min(area.width) {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            let Some(target) = buf.cell_mut((area.x + col, area.y + row)) else {
                continue;
            };
            let mut style = Style::reset()
                .fg(color(cell.fgcolor()))
                .bg(color(cell.bgcolor()));
            for (on, modifier) in [
                (cell.bold(), Modifier::BOLD),
                (cell.dim(), Modifier::DIM),
                (cell.italic(), Modifier::ITALIC),
                (cell.underline(), Modifier::UNDERLINED),
                (cell.inverse(), Modifier::REVERSED),
            ] {
                if on {
                    style = style.add_modifier(modifier);
                }
            }
            target.set_style(style);
            target.set_diff_option(CellDiffOption::None);
            if cell.is_wide_continuation() {
                target.set_symbol("");
            } else if cell.contents().starts_with(graphics::PLACEHOLDER) && !graphics::supported() {
                // Without images the cell is a missing glyph.
                target.set_symbol(" ");
            } else if let Some(url) = (cell.has_contents() && !cell.is_wide())
                .then(|| {
                    screen
                        .link(cell.link())
                        .map(|url| url.to_string())
                        .or_else(|| paths[usize::from(col)].clone())
                })
                .flatten()
            {
                target.set_symbol(&format!(
                    "\x1b]8;;{url}\x1b\\{}\x1b]8;;\x1b\\",
                    cell.contents()
                ));
                target.set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::MIN));
            } else if cell.has_contents() {
                target.set_symbol(cell.contents());
            } else {
                target.set_symbol(" ");
            }
        }
    }
}

/// Each column's `file://` target for the plain-text paths on one row. A word of path
/// characters with a `/` or a dotted name is a path when it names something that exists;
/// trailing punctuation and a `:line` or `:line:col` suffix stay out of the lookup, and the
/// suffix stays inside the link. Cells already in an OSC 8 link, and paths wrapped onto the
/// next row, are left alone.
// ponytail: one stat per candidate per drawn frame; cache by path if a busy pane shows it.
fn path_links(screen: &vt100::Screen, row: u16, cols: u16, base: &Path) -> Vec<Option<String>> {
    let mut links = vec![None; usize::from(cols)];
    let word = |c: char| c.is_ascii_alphanumeric() || "/._~+@%=:#-".contains(c);
    let mut col = 0;
    while col < cols {
        let char_at = |col: u16| {
            screen
                .cell(row, col)
                .filter(|c| c.link() == 0 && !c.is_wide() && !c.is_wide_continuation())
                .and_then(|c| c.contents().chars().next())
                .filter(|&c| word(c))
        };
        if char_at(col).is_none() {
            col += 1;
            continue;
        }
        let start = col;
        let mut text = String::new();
        while col < cols
            && let Some(c) = char_at(col)
        {
            text.push(c);
            col += 1;
        }
        let shown = text.trim_end_matches(['.', ',', ':', ';']);
        let mut path = shown;
        for _ in 0..2 {
            if let Some((head, n)) = path.rsplit_once(':')
                && !n.is_empty()
                && n.bytes().all(|b| b.is_ascii_digit())
            {
                path = head;
            }
        }
        let dotted = path
            .rsplit('/')
            .next()
            .and_then(|name| name.rsplit_once('.'))
            .is_some_and(|(stem, ext)| {
                !stem.is_empty() && ext.bytes().any(|b| b.is_ascii_alphabetic())
            });
        if path.contains("://") || path.contains(':') || !(path.contains('/') || dotted) {
            continue;
        }
        let full = match path.strip_prefix("~/") {
            Some(rest) => dirs::home_dir().map(|home| home.join(rest)),
            None => Some(base.join(path)),
        };
        let Some(full) = full.filter(|full| full.exists()) else {
            continue;
        };
        let url = file_url(&full);
        for c in start..start + shown.len() as u16 {
            links[usize::from(c)] = Some(url.clone());
        }
    }
    links
}

/// `file://` with every byte outside the unreserved set and `/` percent-encoded.
fn file_url(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut url = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            url.push(b as char);
        } else {
            url.push_str(&format!("%{b:02X}"));
        }
    }
    url
}

/// The text between two cells of the displayed screen, inclusive, with trailing blanks
/// dropped from every row. Wide continuations are skipped so a wide glyph is copied once.
pub fn selected_text(screen: &vt100::Screen, from: (u16, u16), to: (u16, u16)) -> String {
    let (start, end) = if (from.0, from.1) <= (to.0, to.1) {
        (from, to)
    } else {
        (to, from)
    };
    let (rows, cols) = screen.size();
    let mut out: Vec<String> = Vec::new();
    for row in start.0..=end.0.min(rows.saturating_sub(1)) {
        let first = if row == start.0 { start.1 } else { 0 };
        let last = if row == end.0 {
            end.1
        } else {
            cols.saturating_sub(1)
        };
        let mut line = String::new();
        for col in first..=last.min(cols.saturating_sub(1)) {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            if cell.has_contents() && !cell.contents().starts_with(graphics::PLACEHOLDER) {
                line.push_str(cell.contents());
            } else {
                line.push(' ');
            }
        }
        out.push(line.trim_end().to_owned());
    }
    out.join("\n")
}

/// The xterm modifier parameter: 1 plus shift, alt and control bits.
fn modifier_param(mods: KeyModifiers) -> u8 {
    1 + u8::from(mods.contains(KeyModifiers::SHIFT))
        + 2 * u8::from(mods.contains(KeyModifiers::ALT))
        + 4 * u8::from(mods.contains(KeyModifiers::CONTROL))
}

/// True when the caret sits at an empty prompt: nothing to its left on that row
/// but box art, a prompt marker and blanks. A client with text typed, or drawing
/// a full-screen view, fails the test and keeps the key.
pub fn at_empty_prompt(screen: &vt100::Screen, input: &crate::harness::spec::Input) -> bool {
    use crate::harness::spec::EmptyPrompt;
    match input.empty_prompt {
        EmptyPrompt::Bordered => return at_empty_bordered_prompt(screen),
        EmptyPrompt::Opencode => return at_empty_opencode_prompt(screen),
        EmptyPrompt::Marker => {}
    }
    // Claude's fullscreen renderer hides the terminal cursor behind its own caret.
    let Some((row, col)) = command_cursor(screen) else {
        return false;
    };
    let left = screen.contents_between(row, 0, row, col);
    // Codex sprinkles braille dots around its composer as an ambient animation; one
    // can land between the marker and the caret, so they count as blanks.
    let mut marks = left
        .chars()
        .filter(|c| {
            !c.is_whitespace() && !(input.ignore_braille && ('\u{2800}'..='\u{28ff}').contains(c))
        })
        .peekable();
    // ponytail: a marker has to be there, so a full-screen client parking the caret
    // on blank space keeps its key. Add a client's marker here when one is missing.
    marks.peek().is_some() && marks.all(|c| input.markers.contains(c))
}

/// Claude's fullscreen client draws an inverse software caret with the terminal
/// cursor hidden. Codex uses the terminal cursor.
pub fn command_cursor(screen: &vt100::Screen) -> Option<(u16, u16)> {
    if screen.scrollback() != 0 {
        return None;
    }
    if !screen.hide_cursor() {
        return Some(screen.cursor_position());
    }
    let (height, width) = screen.size();
    let mut candidates = (0..height).flat_map(|row| {
        (0..width).filter_map(move |col| {
            let cell = screen.cell(row, col)?;
            (cell.inverse()
                && (0..=row)
                    .rev()
                    .map(|r| screen.contents_between(r, 0, r, width))
                    .take_while(|line| !line.trim_start().starts_with('─'))
                    .any(|line| line.trim_start().starts_with('❯')))
            .then_some((row, col))
        })
    });
    let cursor = candidates.next()?;
    candidates.next().is_none().then_some(cursor)
}

/// Command injection also checks the right of the caret and continuation rows.
/// Navigation's left-of-caret check alone would accept Home in a populated draft.
/// Native placeholder and footer text are dim or coloured; draft text is plain.
pub fn at_empty_command_prompt(
    screen: &vt100::Screen,
    input: &crate::harness::spec::Input,
) -> bool {
    let Some((row, col)) = command_cursor(screen) else {
        return false;
    };
    let left = screen.contents_between(row, 0, row, col);
    let marks: Vec<_> = left
        .chars()
        .filter(|c| {
            !c.is_whitespace() && !(input.ignore_braille && ('\u{2800}'..='\u{28ff}').contains(c))
        })
        .collect();
    if marks.is_empty() || !marks.iter().all(|c| input.markers.contains(*c)) {
        return false;
    }
    let (height, width) = screen.size();
    if row + 1 >= height {
        return false;
    }
    let empty = |c: char| {
        c.is_whitespace() || (input.ignore_braille && ('\u{2800}'..='\u{28ff}').contains(&c))
    };
    let next = screen.contents_between(row + 1, 0, row + 1, width);
    if !next.chars().all(|c| empty(c) || c == '─') {
        return false;
    }
    let blank = |cell: &vt100::Cell| cell.contents().chars().all(empty);
    (col..width).all(|c| {
        screen
            .cell(row, c)
            .is_none_or(|cell| blank(cell) || cell.dim())
    }) && (row + 1..height).all(|r| {
        (0..width).all(|c| {
            screen.cell(r, c).is_none_or(|cell| {
                blank(cell) || cell.dim() || cell.fgcolor() != vt100::Color::Default
            })
        })
    })
}

/// True once the native editor echoes `command` as typed, so pressing return submits it.
/// Native editors indent wrapped lines. Whitespace in the echo can differ at those wraps;
/// the bytes submitted remain the caller's.
pub fn echoes_command(
    screen: &vt100::Screen,
    command: &str,
    input: &crate::harness::spec::Input,
) -> bool {
    let Some((row, col)) = command_cursor(screen) else {
        return false;
    };
    let echoed = (0..=row).rev().find_map(|start| {
        let first = screen.contents_between(start, 0, start, screen.size().1);
        if !first.trim_start().starts_with(['❯', '›']) {
            return None;
        }
        Some(
            (start..=row)
                .map(|r| {
                    screen.contents_between(r, 0, r, if r == row { col } else { screen.size().1 })
                })
                .collect::<Vec<_>>()
                .join("")
                .trim_start_matches(|c: char| {
                    c.is_whitespace()
                        || matches!(c, '❯' | '›')
                        || (input.ignore_braille && ('\u{2800}'..='\u{28ff}').contains(&c))
                })
                .to_owned(),
        )
    });
    echoed.is_some_and(|text| {
        text.chars()
            .filter(|c| !c.is_whitespace())
            .eq(command.chars().filter(|c| !c.is_whitespace()))
    })
}

/// Type one slash command into a native client opened only for it, the way the dashboard
/// hands a rename to a client it shows: wait for the empty editor, type, wait for the echo,
/// submit. `done` reports when the harness has applied it, which it has `apply_within` of the
/// submission to do; the client closes either way.
pub fn submit_command(
    client: Command,
    command: &str,
    input: &crate::harness::spec::Input,
    mut done: impl FnMut() -> bool,
    apply_within: Duration,
) -> io::Result<()> {
    let mut viewer = Viewer::spawn(client, 40, 160, None, Colors::default())?;
    let mut deadline = Instant::now() + Duration::from_secs(20);
    let mut typed = false;
    let mut submitted = false;
    loop {
        viewer.pump()?;
        if submitted && done() {
            return Ok(());
        }
        if let Some(status) = viewer.exited() {
            return Err(io::Error::other(format!(
                "the native client exited ({status}) before taking the command: {}",
                String::from_utf8_lossy(viewer.stderr_tail()).trim()
            )));
        }
        if Instant::now() > deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                if submitted {
                    format!(
                        "the native client took the command and did not apply it within {}s",
                        apply_within.as_secs()
                    )
                } else {
                    "the native client showed no empty editor to take the command within 20s"
                        .to_owned()
                },
            ));
        }
        let screen = viewer.screen();
        if !typed && at_empty_command_prompt(screen, input) {
            viewer.write(command.as_bytes());
            typed = true;
        } else if typed && !submitted && echoes_command(screen, command, input) {
            viewer.write(b"\r");
            submitted = true;
            deadline = Instant::now() + apply_within;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// OpenCode's standard session editor has a left bar, one padding row above and
/// below the input, a model row, and a block underline. Check the whole input row
/// so moving to the start of a draft cannot turn Left into dashboard navigation.
fn at_empty_opencode_prompt(screen: &vt100::Screen) -> bool {
    let (row, col) = screen.cursor_position();
    let (height, width) = screen.size();
    let Some(border) = col.checked_sub(3) else {
        return false;
    };
    if screen.hide_cursor() || screen.scrollback() != 0 || row < 2 || row + 3 >= height {
        return false;
    }
    let is = |r, c, text| {
        screen
            .cell(r, c)
            .is_some_and(|cell| cell.contents() == text)
    };
    if is(row - 2, border, "┃") || !is(row + 3, border, "╹") {
        return false;
    }
    let mut end = border + 1;
    while end < width && is(row + 3, end, "▀") {
        end += 1;
    }
    // Stop at the editor's edge when OpenCode also displays its native sidebar.
    end > col + 2
        && [row - 1, row, row + 1].into_iter().all(|r| {
            is(r, border, "┃")
                && screen
                    .contents_between(r, border + 1, r, end)
                    .trim()
                    .is_empty()
        })
        && is(row + 2, border, "┃")
        && !screen
            .contents_between(row + 2, col, row + 2, end)
            .trim()
            .is_empty()
}

/// A definition owns which native keys return to cones and the screen condition for each.
pub fn returns_to_list(
    screen: &vt100::Screen,
    input: &crate::harness::spec::Input,
    code: KeyCode,
    mods: KeyModifiers,
) -> bool {
    use crate::harness::spec::{ReturnKey, ReturnWhen};
    input.return_to_list.iter().any(|binding| {
        let matches = match binding.key {
            ReturnKey::CtrlZ => code == KeyCode::Char('z') && mods == KeyModifiers::CONTROL,
            ReturnKey::Tab => code == KeyCode::Tab && mods.is_empty(),
            ReturnKey::Left => code == KeyCode::Left && mods.is_empty(),
        };
        matches
            && match binding.when {
                ReturnWhen::Always => true,
                ReturnWhen::EmptyPrompt => at_empty_prompt(screen, input),
            }
    })
}

/// pi's standard editor has horizontal borders, no prompt marker, and an inverse-video
/// software caret. Its terminal cursor is positioned there even when hidden.
fn at_empty_bordered_prompt(screen: &vt100::Screen) -> bool {
    let (row, col) = screen.cursor_position();
    let (height, width) = screen.size();
    if screen.scrollback() != 0 || row == 0 || row + 1 >= height {
        return false;
    }
    let line = |r| screen.contents_between(r, 0, r, width);
    let top = line(row - 1);
    let bottom = line(row + 1);
    // One empty editor line only. A wrapped/multiline draft, completion menu or another
    // component keeps Left; a hidden hardware caret alone is not an input report.
    top.starts_with("──")
        && top.ends_with('─')
        && bottom.chars().count() == usize::from(width)
        && bottom.chars().all(|c| c == '─')
        && line(row).trim().is_empty()
        && screen
            .cell(row, col)
            .is_some_and(|c| c.inverse() && c.contents().trim().is_empty())
}

/// Classic xterm encoding. DECCKM selects SS3 arrows/Home/End; control digits follow
/// xterm's table, matching crossterm's decoding of bytes 0x1c to 0x1f.
pub fn encode_key(code: KeyCode, mods: KeyModifiers, app_cursor: bool) -> Vec<u8> {
    let alt = mods.contains(KeyModifiers::ALT);
    let ctrl = mods.contains(KeyModifiers::CONTROL);
    let m = modifier_param(mods);
    let with_alt = |mut bytes: Vec<u8>| {
        if alt {
            bytes.insert(0, 0x1b);
        }
        bytes
    };
    let csi = |plain: &str, number: u8, final_byte: char| -> Vec<u8> {
        if m == 1 {
            plain.as_bytes().to_vec()
        } else {
            format!("\x1b[{number};{m}{final_byte}").into_bytes()
        }
    };
    let cursor = |letter: char| -> Vec<u8> {
        if m > 1 {
            format!("\x1b[1;{m}{letter}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{letter}").into_bytes()
        } else {
            format!("\x1b[{letter}").into_bytes()
        }
    };
    match code {
        KeyCode::Char(c) if ctrl => {
            let byte = match c.to_ascii_lowercase() {
                l @ 'a'..='z' => l as u8 - b'a' + 1,
                '@' | ' ' | '2' => 0,
                '[' | '3' => 27,
                '\\' | '4' => 28,
                ']' | '5' => 29,
                '^' | '6' => 30,
                '_' | '7' | '/' => 31,
                '?' | '8' => 127,
                other => return with_alt(other.to_string().into_bytes()),
            };
            with_alt(vec![byte])
        }
        KeyCode::Char(c) => with_alt(c.to_string().into_bytes()),
        // Every client takes ESC CR as a line break; the pane speaks no kitty protocol, so
        // shift+enter travels the way `/terminal-setup` teaches outer terminals to send it.
        KeyCode::Enter if mods.contains(KeyModifiers::SHIFT) => b"\x1b\r".to_vec(),
        KeyCode::Enter => with_alt(b"\r".to_vec()),
        KeyCode::Tab => with_alt(b"\t".to_vec()),
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Backspace => with_alt(vec![0x7f]),
        KeyCode::Esc => with_alt(vec![0x1b]),
        KeyCode::Delete => csi("\x1b[3~", 3, '~'),
        KeyCode::Insert => csi("\x1b[2~", 2, '~'),
        KeyCode::PageUp => csi("\x1b[5~", 5, '~'),
        KeyCode::PageDown => csi("\x1b[6~", 6, '~'),
        KeyCode::Home => cursor('H'),
        KeyCode::End => cursor('F'),
        KeyCode::Up => cursor('A'),
        KeyCode::Down => cursor('B'),
        KeyCode::Right => cursor('C'),
        KeyCode::Left => cursor('D'),
        KeyCode::F(n @ 1..=4) => {
            let letter = (b'P' + n - 1) as char;
            if m == 1 {
                format!("\x1bO{letter}").into_bytes()
            } else {
                format!("\x1b[1;{m}{letter}").into_bytes()
            }
        }
        KeyCode::F(n @ 5..=12) => {
            let number = match n {
                5 => 15,
                6 => 17,
                7 => 18,
                8 => 19,
                9 => 20,
                10 => 21,
                11 => 23,
                _ => 24,
            };
            csi(&format!("\x1b[{number}~"), number, '~')
        }
        _ => Vec::new(),
    }
}

/// SGR mouse encoding with 1-based coordinates relative to `origin`, filtered by reporting mode.
pub fn encode_mouse(ev: MouseEvent, origin: (u16, u16), mode: MouseProtocolMode) -> Vec<u8> {
    use MouseProtocolMode as M;
    if mode == M::None {
        return Vec::new();
    }
    let button = |b: MouseButton| match b {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    let (code, release) = match ev.kind {
        MouseEventKind::Down(b) => (button(b), false),
        MouseEventKind::Up(b) if mode != M::Press => (button(b), true),
        MouseEventKind::Drag(b) if matches!(mode, M::ButtonMotion | M::AnyMotion) => {
            (button(b) + 32, false)
        }
        MouseEventKind::Moved if mode == M::AnyMotion => (3 + 32, false),
        MouseEventKind::ScrollUp if mode != M::Press => (64, false),
        MouseEventKind::ScrollDown if mode != M::Press => (65, false),
        MouseEventKind::ScrollLeft if mode != M::Press => (66, false),
        MouseEventKind::ScrollRight if mode != M::Press => (67, false),
        _ => return Vec::new(),
    };
    let mods = 4 * u8::from(ev.modifiers.contains(KeyModifiers::SHIFT))
        + 8 * u8::from(ev.modifiers.contains(KeyModifiers::ALT))
        + 16 * u8::from(ev.modifiers.contains(KeyModifiers::CONTROL));
    let x = ev.column.saturating_sub(origin.0) + 1;
    let y = ev.row.saturating_sub(origin.1) + 1;
    format!(
        "\x1b[<{};{x};{y}{}",
        code + mods,
        if release { 'm' } else { 'M' }
    )
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_terminal_has_three_tty_streams_and_displays_stderr_in_order() {
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "test -t 0 && test -t 1 && test -t 2 || exit 1; printf 'out-'; printf 'err-' >&2; printf 'end'",
        ]);
        let mut viewer = Viewer::spawn_terminal(command, 4, 80, None, Colors::default()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while viewer.exited().is_none() {
            viewer.pump().unwrap();
            assert!(Instant::now() < deadline, "terminal did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(viewer.exited().unwrap().success());
        assert!(viewer.screen().contents().contains("out-err-end"));
        assert!(viewer.stderr_tail().is_empty());
    }

    fn text(screen: &vt100::Screen, row: u16) -> String {
        let (_, cols) = screen.size();
        (0..cols)
            .filter_map(|c| screen.cell(row, c))
            .map(|c| c.contents())
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    #[test]
    fn a_pty_nobody_sized_wraps_without_panicking() {
        // A zero-size pty clamps to one row, and then every wrap scrolls the row
        // being written off the top, leaving none to mark as wrapped.
        let mut c = Command::new("/bin/sh");
        c.args(["-c", "printf 'aaaaaaaaaa'; sleep 0.2"]);
        let mut v = Viewer::spawn(c, 0, 0, None, Colors::default()).unwrap();
        assert_eq!(v.screen().size(), (1, 2), "one row is the clamped floor");
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            v.pump().unwrap();
            if v.screen().contents().contains('a') {
                return;
            }
        }
        panic!("the child never drew");
    }

    #[test]
    fn closing_an_unpumped_flood_reaps_the_child() {
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        let mut c = Command::new("/bin/sh");
        c.args([
            "-c",
            "touch \"$1\"; while :; do printf 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'; done",
            "flood-fixture",
        ])
        .arg(&ready);
        let v = Viewer::spawn(c, 4, 20, None, Colors::default()).unwrap();
        let pid = v.pid();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "child did not start");
            std::thread::sleep(Duration::from_millis(1));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(v);
            tx.send(()).unwrap();
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("drop did not return");
        assert_ne!(
            unsafe { libc::kill(pid as i32, 0) },
            0,
            "child was not reaped"
        );
    }

    #[test]
    fn replies_answer_cursor_position_device_attributes_version_and_colors_but_not_kitty() {
        let mut p = vt100::Parser::new_with_callbacks(4, 20, 0, Replies::new(Colors::default()));
        p.process(b"ab\x1b[6n");
        assert_eq!(p.callbacks().out, b"\x1b[1;3R");
        p.callbacks_mut().out.clear();
        p.process(b"\x1b[c\x1b[?u\x1b[>0q");
        let out = String::from_utf8(p.callbacks().out.clone()).unwrap();
        assert!(out.starts_with("\x1b[?62;22c"), "{out:?}");
        assert!(out.ends_with("\x1b\\"), "{out:?}");
        assert!(out.contains("\x1bP>|cones "), "{out:?}");
        assert!(
            !out.contains("u"),
            "the kitty query is left unanswered: {out:?}"
        );
        p.callbacks_mut().out.clear();
        p.process(b"\x1b]10;?\x1b\\\x1b]11;?\x07\x1b]2;a title\x07");
        assert_eq!(
            String::from_utf8(p.callbacks().out.clone()).unwrap(),
            "\x1b]10;rgb:e4e4/e4e4/e4e4\x1b\\\x1b]11;rgb:1414/1414/1414\x1b\\"
        );
        assert_eq!(p.callbacks().title.as_deref(), Some("a title"));
    }

    #[test]
    fn render_keeps_wide_continuations_empty_and_carries_color_and_weight() {
        let mut p = vt100::Parser::new(2, 10, 0);
        p.process(b"a\xe4\xb8\xadb \x1b[1;31mR");
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 2));
        render(p.screen(), buf.area, &mut buf, Path::new("/"));
        assert_eq!(buf.cell((0, 0)).unwrap().symbol(), "a");
        assert_eq!(buf.cell((1, 0)).unwrap().symbol(), "中");
        assert_eq!(buf.cell((2, 0)).unwrap().symbol(), "");
        assert_eq!(buf.cell((3, 0)).unwrap().symbol(), "b");
        let r = buf.cell((5, 0)).unwrap();
        assert_eq!(r.symbol(), "R");
        assert_eq!(r.fg, Color::Indexed(1));
        assert!(r.modifier.contains(Modifier::BOLD));
        assert_eq!(buf.cell((6, 0)).unwrap().symbol(), " ");
    }

    #[test]
    fn keys_are_encoded_as_a_classic_xterm_sends_them() {
        use KeyModifiers as K;
        let plain = |code| encode_key(code, K::NONE, false);
        assert_eq!(plain(KeyCode::Char('a')), b"a");
        assert_eq!(plain(KeyCode::Char('é')), "é".as_bytes());
        assert_eq!(encode_key(KeyCode::Char('c'), K::CONTROL, false), [3]);
        assert_eq!(encode_key(KeyCode::Char('z'), K::CONTROL, false), [26]);
        assert_eq!(encode_key(KeyCode::Char(' '), K::CONTROL, false), [0]);
        assert_eq!(encode_key(KeyCode::Char('?'), K::CONTROL, false), [127]);
        assert_eq!(encode_key(KeyCode::Char('['), K::CONTROL, false), [27]);
        assert_eq!(encode_key(KeyCode::Char('4'), K::CONTROL, false), [28]);
        assert_eq!(encode_key(KeyCode::Char('7'), K::CONTROL, false), [31]);
        assert_eq!(encode_key(KeyCode::Char('/'), K::CONTROL, false), [31]);
        assert_eq!(encode_key(KeyCode::Char('8'), K::CONTROL, false), [127]);
        assert_eq!(encode_key(KeyCode::Char('9'), K::CONTROL, false), b"9");
        assert_eq!(encode_key(KeyCode::Char('x'), K::ALT, false), b"\x1bx");
        assert_eq!(plain(KeyCode::Enter), b"\r");
        assert_eq!(encode_key(KeyCode::Enter, K::ALT, false), b"\x1b\r");
        assert_eq!(encode_key(KeyCode::Enter, K::SHIFT, false), b"\x1b\r");
        assert_eq!(plain(KeyCode::Tab), b"\t");
        assert_eq!(encode_key(KeyCode::Tab, K::ALT, false), b"\x1b\t");
        assert_eq!(plain(KeyCode::BackTab), b"\x1b[Z");
        assert_eq!(plain(KeyCode::Backspace), [0x7f]);
        assert_eq!(plain(KeyCode::Esc), [0x1b]);
        assert_eq!(encode_key(KeyCode::Esc, K::ALT, false), b"\x1b\x1b");
        assert_eq!(plain(KeyCode::Delete), b"\x1b[3~");
        assert_eq!(encode_key(KeyCode::Delete, K::SHIFT, false), b"\x1b[3;2~");
        assert_eq!(plain(KeyCode::Up), b"\x1b[A");
        assert_eq!(encode_key(KeyCode::Up, K::NONE, true), b"\x1bOA");
        assert_eq!(encode_key(KeyCode::Left, K::CONTROL, true), b"\x1b[1;5D");
        assert_eq!(
            encode_key(KeyCode::Right, K::CONTROL | K::SHIFT | K::ALT, false),
            b"\x1b[1;8C"
        );
        assert_eq!(plain(KeyCode::Home), b"\x1b[H");
        assert_eq!(encode_key(KeyCode::End, K::NONE, true), b"\x1bOF");
        assert_eq!(plain(KeyCode::PageDown), b"\x1b[6~");
        assert_eq!(plain(KeyCode::F(1)), b"\x1bOP");
        assert_eq!(encode_key(KeyCode::F(4), K::SHIFT, false), b"\x1b[1;2S");
        assert_eq!(plain(KeyCode::F(5)), b"\x1b[15~");
        assert_eq!(plain(KeyCode::F(11)), b"\x1b[23~");
        assert_eq!(encode_key(KeyCode::F(12), K::CONTROL, false), b"\x1b[24;5~");
        assert!(plain(KeyCode::Null).is_empty());
        assert!(plain(KeyCode::Menu).is_empty());
    }

    #[test]
    fn mouse_reports_take_the_sgr_form_and_follow_what_the_viewer_asked_for() {
        let at = |kind, column, row, modifiers| MouseEvent {
            kind,
            column,
            row,
            modifiers,
        };
        let click = at(
            MouseEventKind::Down(MouseButton::Left),
            4,
            2,
            KeyModifiers::NONE,
        );
        assert_eq!(
            encode_mouse(click, (0, 0), MouseProtocolMode::PressRelease),
            b"\x1b[<0;5;3M"
        );
        assert_eq!(
            encode_mouse(click, (2, 1), MouseProtocolMode::Press),
            b"\x1b[<0;3;2M",
            "relative to the pane"
        );
        assert!(encode_mouse(click, (0, 0), MouseProtocolMode::None).is_empty());
        let release = at(
            MouseEventKind::Up(MouseButton::Right),
            0,
            0,
            KeyModifiers::CONTROL,
        );
        assert_eq!(
            encode_mouse(release, (0, 0), MouseProtocolMode::PressRelease),
            b"\x1b[<18;1;1m"
        );
        assert!(encode_mouse(release, (0, 0), MouseProtocolMode::Press).is_empty());
        let wheel = at(MouseEventKind::ScrollDown, 9, 9, KeyModifiers::SHIFT);
        assert_eq!(
            encode_mouse(wheel, (0, 0), MouseProtocolMode::ButtonMotion),
            b"\x1b[<69;10;10M"
        );
        let drag = at(
            MouseEventKind::Drag(MouseButton::Left),
            1,
            1,
            KeyModifiers::NONE,
        );
        assert!(encode_mouse(drag, (0, 0), MouseProtocolMode::PressRelease).is_empty());
        assert_eq!(
            encode_mouse(drag, (0, 0), MouseProtocolMode::ButtonMotion),
            b"\x1b[<32;2;2M"
        );
        let moved = at(MouseEventKind::Moved, 1, 1, KeyModifiers::NONE);
        assert!(encode_mouse(moved, (0, 0), MouseProtocolMode::ButtonMotion).is_empty());
        assert_eq!(
            encode_mouse(moved, (0, 0), MouseProtocolMode::AnyMotion),
            b"\x1b[<35;2;2M"
        );
    }

    #[test]
    fn color_replies_parse_with_bel_or_st_and_missing_ones_stay_default() {
        let (fg, bg) =
            parse_color_replies(b"\x1b]10;rgb:ffff/ffff/ffff\x07\x1b]11;rgb:0000/0000/1111\x1b\\");
        assert_eq!(fg.as_deref(), Some("rgb:ffff/ffff/ffff"));
        assert_eq!(bg.as_deref(), Some("rgb:0000/0000/1111"));
        let (fg, bg) = parse_color_replies(b"junk\x1b]11;rgb:1/2/3\x07");
        assert_eq!(fg, None);
        assert_eq!(bg.as_deref(), Some("rgb:1/2/3"));
        assert_eq!(parse_color_replies(b"\x1b]10;#ffffff\x07"), (None, None));
    }

    #[test]
    fn keyboard_flags_come_from_the_kitty_reply_only() {
        let replies = b"\x1b[?1u\x1b]10;rgb:ffff/ffff/ffff\x07";
        assert_eq!(parse_keyboard_flags(replies), Some(1));
        assert_eq!(parse_keyboard_flags(b"\x1b[?0u"), Some(0));
        // Primary device attributes share the prefix and are not a keyboard answer.
        assert_eq!(parse_keyboard_flags(b"\x1b[?1;2c"), None);
        assert_eq!(parse_keyboard_flags(b"\x1b]11;rgb:1/2/3\x07"), None);
    }

    #[test]
    fn a_read_that_ends_inside_a_code_point_keeps_its_tail_for_the_next_one() {
        assert_eq!(utf8_tail(b"abc"), 0);
        assert_eq!(utf8_tail(b"ab\xc2"), 1);
        assert_eq!(utf8_tail(b"ab\xc2\xb7"), 0);
        assert_eq!(utf8_tail(b"\xe2\x86"), 2);
        assert_eq!(utf8_tail(b"\xf0\x9f\x98"), 3);
        assert_eq!(utf8_tail(b"\xf0\x9f\x98\x80"), 0);
        assert_eq!(
            utf8_tail(b"\x80\x80\x80\x80"),
            0,
            "malformed bytes are not held"
        );
        assert_eq!(utf8_tail(b""), 0);
        // Regression: splitting a two-byte character can drop the next ASCII byte in vte.
        let mut broken = vt100::Parser::new(1, 10, 0);
        broken.process(b"\xc2");
        broken.process(b"\xb7 \xe2\x86\x90");
        let mut whole = vt100::Parser::new(1, 10, 0);
        whole.process(b"\xc2\xb7 \xe2\x86\x90");
        assert_eq!(text(whole.screen(), 0), "· ←");
        if text(broken.screen(), 0) == "· ←" {
            eprintln!("vte no longer splits code points; utf8_tail can go");
        }
    }

    #[test]
    fn a_synchronized_update_is_shown_whole_and_not_while_it_is_drawn() {
        let mut p = vt100::Parser::new_with_callbacks(12, 20, 0, Replies::default());
        p.process(b"one\x1b[?2026h\x1b[H\x1b[2Ktwo\x1b[10;10H");
        let frozen = &p.callbacks().frozen.as_ref().unwrap().1;
        assert_eq!(text(frozen, 0), "one");
        assert_eq!(frozen.cursor_position(), (0, 3));
        assert_eq!(text(p.screen(), 0), "two");
        p.process(b"\x1b[1;4H\x1b[?2026l");
        assert!(p.callbacks().frozen.is_none());
        assert_eq!(text(p.callbacks().shown(p.screen()), 0), "two");
        assert_eq!(p.screen().cursor_position(), (0, 3));
    }

    #[test]
    fn a_large_burst_drains_in_order_and_keeps_bounded_scrollback() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("burst");
        let lines: String = (1..=20000).map(|n| format!("L{n}\n")).collect();
        std::fs::write(&file, lines).unwrap();
        let mut c = Command::new("/bin/cat");
        c.arg(file);
        let mut v = Viewer::spawn(c, 12, 20, None, Colors::default()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while text(v.screen(), 10) != "L20000" {
            v.pump().unwrap();
            assert!(Instant::now() < deadline, "{:?}", v.screen().contents());
            std::thread::sleep(Duration::from_millis(1));
        }
        for row in 0..11 {
            assert_eq!(text(v.screen(), row), format!("L{}", 19990 + row));
        }
        v.scroll(i32::MAX);
        assert_eq!(v.screen().scrollback(), SCROLLBACK);
    }

    #[test]
    fn a_synchronized_update_that_never_ends_is_drawn_after_sync_max() {
        let mut p = vt100::Parser::new_with_callbacks(4, 20, 0, Replies::new(Colors::default()));
        p.process(b"one\x1b[?2026h\x1b[H\x1b[2Ktwo");
        assert_eq!(text(p.callbacks().shown(p.screen()), 0), "one");
        p.callbacks_mut().frozen.as_mut().unwrap().0 = Instant::now() - SYNC_MAX;
        assert_eq!(text(p.callbacks().shown(p.screen()), 0), "two");
    }

    #[test]
    fn the_wheel_scrolls_back_through_what_left_the_top_and_input_comes_back_down() {
        let mut c = Command::new("/bin/sh");
        c.args([
            "-c",
            "for i in 1 2 3 4 5 6 7 8; do echo line$i; done; sleep 1",
        ]);
        let mut v = Viewer::spawn(c, 4, 20, None, Colors::default()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while text(v.screen(), 2) != "line8" {
            v.pump().unwrap();
            assert!(Instant::now() < deadline, "{:?}", v.screen().contents());
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(v.scroll(2));
        assert_eq!(text(v.screen(), 0), "line4");
        assert!(v.scroll(100), "clamped to the five lines kept");
        assert_eq!(text(v.screen(), 0), "line1");
        assert!(!v.scroll(1), "nothing further back");
        assert!(v.scroll(-1));
        assert_eq!(text(v.screen(), 0), "line2");
        v.write(b"x");
        assert_eq!(v.screen().scrollback(), 0);
        assert_eq!(text(v.screen(), 2), "line8");
        assert!(!v.scroll(-1), "already at the bottom");
    }

    #[test]
    fn history_above_a_fixed_prompt_stays_in_scrollback() {
        for (alternate, top, expected) in [(false, 1, 2), (true, 1, 0), (false, 2, 0)] {
            let mut p = vt100::Parser::new(4, 20, 10);
            if alternate {
                p.process(b"\x1b[?1049h");
            }
            p.process(b"\x1b[31mline1\x1b[m\r\nline2\r\nline3\r\nPROMPT");
            // Codex writes history in a region starting at the top, leaving its prompt
            // below the region. Only lines leaving the normal screen's top are history.
            p.process(format!("\x1b[{top};3r\x1b[3;1H\r\nline4\r\nline5\x1b[r").as_bytes());
            assert_eq!(text(p.screen(), 3), "PROMPT");
            p.screen_mut().set_scrollback(10);
            assert_eq!(
                p.screen().scrollback(),
                expected,
                "alternate={alternate}, top={top}"
            );
            if expected > 0 {
                assert_eq!(text(p.screen(), 0), "line1");
                assert_eq!(text(p.screen(), 1), "line2");
                assert_eq!(
                    p.screen().cell(0, 0).unwrap().fgcolor(),
                    vt100::Color::Idx(1)
                );
                p.screen_mut().set_scrollback(0);
                assert_eq!(text(p.screen(), 0), "line3");
                assert_eq!(text(p.screen(), 3), "PROMPT");
            }
        }
    }

    #[test]
    fn empty_prompt_is_the_caret_behind_box_art_and_a_marker_only() {
        let at = |bytes: &[u8]| {
            let mut p = vt100::Parser::new(3, 20, 0);
            p.process(bytes);
            at_empty_prompt(
                p.screen(),
                &crate::harness::spec(crate::config::HarnessKind::Claude).input,
            )
        };
        assert!(at("\u{2502} > ".as_bytes()));
        assert!(at(b"$ "));
        assert!(!at("\u{2502} > hi".as_bytes()));
        // Codex's ambient braille sparkle drifting over the composer row.
        assert!(at("\u{203a}\u{2801} \u{2808}\x1b[2G".as_bytes()));
        assert!(!at(b"\x1b[?25l$ "));
        assert!(!at(b"> hi\x1b[H"));
        // A full-screen client parks the caret mid-screen, not behind a marker.
        assert!(!at(b"\x1b[2J\x1b[Hlines here\x1b[2;4H"));

        let input = &crate::harness::spec(crate::config::HarnessKind::Claude).input;
        let mut p = vt100::Parser::new(3, 20, 10);
        p.process(b"history\r\n> \r\n> \r\n> ");
        assert!(at_empty_prompt(p.screen(), input));
        p.screen_mut().set_scrollback(1);
        assert!(
            !at_empty_prompt(p.screen(), input),
            "a historical prompt cannot return focus"
        );
    }

    #[test]
    fn rename_command_requires_an_empty_editor_including_text_after_the_caret() {
        let input = &crate::harness::spec(crate::config::HarnessKind::Codex).input;
        let at = |text: &str| {
            let mut p = vt100::Parser::new(8, 80, 0);
            p.process(text.as_bytes());
            at_empty_command_prompt(p.screen(), input)
        };
        assert!(at("› "));
        assert!(at("› \x1b[2mAsk Codex to do anything\x1b[0m\x1b[1;3H"));
        assert!(at("› \r\n\r\n\x1b[2mdefault · folder\x1b[0m\x1b[1;3H"));
        assert!(at("›⠁ \r\n ⠄ ⢀\r\n\x1b[2mdefault · folder\x1b[0m\x1b[1;3H"));
        assert!(!at("› draft"));
        assert!(!at("› draft\x1b[1;3H"), "Home does not erase a draft");
        assert!(
            !at("› \r\n  draft\x1b[1;3H"),
            "a continuation is still input"
        );
        assert!(
            !at("› \r\n\r\n  draft\x1b[1;3H"),
            "blank draft lines are input"
        );
        assert!(!at("› \x1b[?25l"), "a hidden caret is not a ready editor");
        assert!(at("❯ \x1b[7m \x1b[0m\x1b[?25l"));
        assert!(!at("❯ \x1b[7md\x1b[0mraft\x1b[?25l"));
        assert!(!at("❯ draft\x1b[7m \x1b[0m\x1b[?25l"));
        assert!(!at("› \r\n  \x1b[36m@draft\x1b[0m\x1b[1;3H"));
    }

    #[test]
    fn pi_empty_editor_uses_its_software_cursor_and_borders() {
        let input = &crate::harness::spec(crate::config::HarnessKind::Pi).input;
        // pi-tui Editor.render: full-width horizontal rules, no marker or side borders,
        // inverse space at the caret. MainScreenTUI positions a usually-hidden hardware cursor.
        let rule = "─".repeat(20);
        let at = |text: &str, col: u16, hidden: bool| {
            let mut p = vt100::Parser::new(8, 20, 0);
            p.process(
                format!(
                    "\x1b[2;1H{rule}\x1b[3;1H{text}\x1b[4;1H{rule}\x1b[3;{col}H{}",
                    if hidden { "\x1b[?25l" } else { "\x1b[?25h" }
                )
                .as_bytes(),
            );
            at_empty_prompt(p.screen(), input)
        };
        assert!(at("\x1b[7m \x1b[0m", 1, true));
        assert!(at(" \x1b[7m \x1b[0m", 2, true), "editor padding");
        assert!(at(" \x1b[7m \x1b[0m", 2, false), "hardware cursor enabled");
        assert!(
            !at(" \x1b[7mx\x1b[0m", 2, true),
            "cursor at start of a draft"
        );
        assert!(
            !at(" hello\x1b[7m \x1b[0m", 7, true),
            "cursor at end of a draft"
        );
        assert!(
            !at(" \x1b[7m \x1b[0m hidden text", 2, true),
            "text after cursor"
        );
        assert!(!at("  ", 2, true), "blank content without the native caret");

        let mut p = vt100::Parser::new(8, 20, 0);
        p.process(
            format!(
                "\x1b[2;1H{rule}\x1b[3;1Hdraft\x1b[4;1H\x1b[7m \x1b[0m\x1b[5;1H{rule}\x1b[4;1H"
            )
            .as_bytes(),
        );
        assert!(
            !at_empty_prompt(p.screen(), input),
            "multiline draft keeps Left"
        );
        p.process(b"\x1b[2J\x1b[4;1H\x1b[7m \x1b[0m\x1b[4;1H");
        assert!(
            !at_empty_prompt(p.screen(), input),
            "a fullscreen view is not an editor"
        );
    }

    #[test]
    fn opencode_left_requires_an_empty_native_session_editor() {
        let input = &crate::harness::spec(crate::config::HarnessKind::Opencode).input;
        // OpenCode 1.18.31's prompt: left bar, two columns of padding, one
        // input row between padding rows, model metadata and a block underline.
        let editor = |draft: &str, cursor: &str| {
            let mut p = vt100::Parser::new(12, 80, 20);
            let bottom = "▀".repeat(57);
            p.process(format!(
                "\x1b[2;3H┃\x1b[3;3H┃  {draft}\x1b[4;3H┃\x1b[5;3H┃  Build · Fixture\x1b[6;3H╹{bottom}\x1b[3;6H{cursor}\x1b[?25h"
            ).as_bytes());
            p
        };
        let left = |p: &vt100::Parser| {
            returns_to_list(p.screen(), input, KeyCode::Left, KeyModifiers::NONE)
        };
        let mut empty = editor("", "");
        assert!(left(&empty));
        assert!(!returns_to_list(
            empty.screen(),
            input,
            KeyCode::Tab,
            KeyModifiers::NONE
        ));
        for draft in ["draft", "  draft", "/models", "Ask anything… \"example\""] {
            assert!(!left(&editor(draft, "")), "text after the caret: {draft}");
            assert!(!left(&editor(draft, "\x1b[3;8H")), "caret inside a draft");
        }
        empty.process(b"\x1b[3;65Hsidebar\x1b[3;6H");
        assert!(left(&empty), "the native sidebar is outside the editor");
        empty.process(b"\x1b[?25l");
        assert!(!left(&empty), "an unfocused editor keeps Left");

        let mut multiline = editor("", "");
        multiline.process("\x1b[1;3H┃  previous line\x1b[3;6H".as_bytes());
        assert!(!left(&multiline), "a blank last line is still a draft");
        multiline.process("\x1b[1;3H┃               \x1b[3;6H".as_bytes());
        assert!(!left(&multiline), "blank multiline input keeps Left");

        let mut menu = editor("", "");
        menu.process(b"\x1b[1;20HSearch\x1b[1;20H");
        assert!(!left(&menu), "native menu input keeps Left");
        menu.process(b"\x1b[2J\x1b[3;6H");
        assert!(!left(&menu), "a blank screen is not an editor");
        let mut history = editor("", "");
        history.process(b"\x1b[12;1H\r\n\r\n\x1b[2;6H");
        history.screen_mut().set_scrollback(2);
        assert!(!left(&history), "historical editors keep Left");
    }

    #[test]
    fn return_keys_and_their_conditions_come_from_the_harness_definition() {
        use crate::harness::spec::{HarnessSpec, ReturnKey, ReturnWhen};
        let mut definition =
            HarnessSpec::parse(include_str!("../assets/harnesses/claude.yaml")).unwrap();
        let mut screen = vt100::Parser::new(3, 40, 0);
        screen.process(b"> draft");
        let check = |input: &crate::harness::spec::Input, code, mods| {
            returns_to_list(screen.screen(), input, code, mods)
        };
        assert!(!check(&definition.input, KeyCode::Tab, KeyModifiers::NONE));
        assert!(check(
            &definition.input,
            KeyCode::Char('z'),
            KeyModifiers::CONTROL
        ));
        assert!(!check(&definition.input, KeyCode::Left, KeyModifiers::NONE));
        // A definition can opt into returning on Tab even while its input is populated.
        definition
            .input
            .return_to_list
            .iter_mut()
            .find(|b| b.key == ReturnKey::Tab)
            .unwrap()
            .when = ReturnWhen::Always;
        definition.validate().unwrap();
        assert!(check(&definition.input, KeyCode::Tab, KeyModifiers::NONE));
        assert!(check(
            &definition.input,
            KeyCode::Char('z'),
            KeyModifiers::CONTROL
        ));
        // Omitting a key leaves it to the client even on an otherwise-recognized prompt.
        definition
            .input
            .return_to_list
            .retain(|b| b.key != ReturnKey::Left);
        screen.process(b"\x1b[2J\x1b[H> ");
        assert!(!returns_to_list(
            screen.screen(),
            &definition.input,
            KeyCode::Left,
            KeyModifiers::NONE
        ));
        assert!(returns_to_list(
            screen.screen(),
            &definition.input,
            KeyCode::Tab,
            KeyModifiers::NONE
        ));
        assert!(!returns_to_list(
            screen.screen(),
            &definition.input,
            KeyCode::BackTab,
            KeyModifiers::SHIFT
        ));
    }

    #[test]
    fn first_paint_ignores_setup_sequences_and_finds_the_first_text() {
        assert!(!has_text(b"\x1b[?1049h\x1b[2J\x1b[H\x1b]10;?\x07\x1b[?25l"));
        assert!(!has_text(b"\x1bP>|q\x1b\\\x1b(B"));
        assert!(has_text(b"\x1b[2J\x1b[HReady"));
        assert!(has_text(b"x"));
    }
}
