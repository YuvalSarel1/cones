//! One detached PTY owner per interactive terminal. It runs no agent tools and
//! makes no permission decisions; attached dashboards send native terminal input.
use crate::{
    fleet::Session,
    viewer::{Colors, Viewer},
};
use fs2::FileExt;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const VERSION: u32 = 1;
const CAP: usize = 8 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Record {
    pub id: String,
    pub socket: PathBuf,
    pub session: Session,
    pub what: String,
    /// Where the reporter loaded into this client takes notes; absent without one.
    #[serde(default)]
    pub notes: Option<PathBuf>,
}

impl Record {
    /// Discovery can replace a launch id with a process or native conversation id.
    /// Only the same harness and its owned client can bind that row back to this host.
    /// The id `ls` prints for the record itself matches too, so a client discovery has not
    /// seen yet, such as one still starting, can be stopped by the id it was listed under.
    pub(crate) fn matches_session(&self, id: &str, session: Option<&Session>) -> bool {
        let mut listed = self.session.clone();
        crate::fleet::identify(&mut listed);
        self.session.session_id == id
            || listed.session_id == id
            || session.is_some_and(|session| {
                session.harness == self.session.harness
                    && session.pid.is_some()
                    && session.pid == self.session.pid
            })
    }
}

#[derive(Serialize, Deserialize)]
struct Launch {
    program: Vec<u8>,
    args: Vec<Vec<u8>>,
    env: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    cwd: PathBuf,
    rows: u16,
    cols: u16,
    colors: Colors,
    shell: bool,
    record: Record,
    state: PathBuf,
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Request {
    Attach {
        version: u32,
        id: String,
    },
    Input(Vec<u8>),
    Resize(u16, u16),
    Scroll(i32),
    Update(Box<Session>),
    Stop {
        id: String,
    },
    /// Read the screen without attaching: it works beside an attached dashboard and changes
    /// nothing the client or that dashboard can observe.
    Text {
        id: String,
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Reply {
    Attached(Box<Record>),
    Screen(Box<Snapshot>),
    Error(String),
    Stopped,
    Text(Box<Text>),
}

/// What the terminal shows as plain text. This is a screen, not a conversation: a client
/// that repaints leaves whatever it last drew, and nothing here says who wrote which line.
#[derive(Serialize, Deserialize)]
pub struct Text {
    pub rows: u16,
    pub cols: u16,
    /// The client is on its alternate screen, which keeps no scrollback.
    pub alternate: bool,
    /// Lines that scrolled off the top, oldest first.
    pub scrollback: Vec<String>,
    pub screen: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Snapshot {
    pub rows: u16,
    pub cols: u16,
    pub bytes: Vec<u8>,
    /// Images the client sent since the last snapshot, as graphics commands.
    #[serde(default)]
    pub graphics: String,
    pub reset: bool,
    pub alternate: bool,
    pub scrolled: Option<Vec<u8>>,
    pub title: Option<String>,
    pub return_to_list: bool,
    pub report: Option<serde_json::Value>,
    pub stderr: Vec<u8>,
    pub exit: Option<i32>,
}

pub(crate) fn frame(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    if bytes.len() > CAP {
        return Err(io::Error::other("terminal message exceeds 8 MiB"));
    }
    let mut frame = (bytes.len() as u32).to_be_bytes().to_vec();
    frame.extend(bytes);
    Ok(frame)
}

pub(crate) fn decode<T: DeserializeOwned>(buffer: &mut Vec<u8>) -> io::Result<Option<T>> {
    let Some(length) = buffer.get(..4) else {
        return Ok(None);
    };
    let length = u32::from_be_bytes(length.try_into().unwrap()) as usize;
    if length > CAP {
        return Err(io::Error::other("terminal message exceeds 8 MiB"));
    }
    if buffer.len() < length + 4 {
        return Ok(None);
    }
    let value = serde_json::from_slice(&buffer[4..length + 4]).map_err(io::Error::other)?;
    buffer.drain(..length + 4);
    Ok(Some(value))
}

fn read_one<T: DeserializeOwned>(stream: &mut impl Read) -> io::Result<T> {
    let mut header = [0; 4];
    stream.read_exact(&mut header)?;
    let len = u32::from_be_bytes(header) as usize;
    if len > CAP {
        return Err(io::Error::other("terminal message exceeds 8 MiB"));
    }
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

fn directory(state: &Path) -> PathBuf {
    state.join("terminals")
}
fn record_path(state: &Path, id: &str) -> PathBuf {
    directory(state).join(format!("{id}.json"))
}
fn lock_path(state: &Path, id: &str) -> PathBuf {
    directory(state).join(format!("{id}.lock"))
}

fn save(state: &Path, record: &Record) -> io::Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(directory(state))?;
    temp.write_all(&serde_json::to_vec(record).map_err(io::Error::other)?)?;
    temp.flush()?;
    temp.persist(record_path(state, &record.id))
        .map_err(io::Error::other)?;
    Ok(())
}

/// A held host lock establishes ownership; stale JSON and reused PIDs never do.
pub(crate) fn records(state: &Path) -> Vec<Record> {
    let Ok(entries) = fs::read_dir(directory(state)) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if path.extension()? != "json" {
                return None;
            }
            let mut bytes = Vec::new();
            let file = File::open(path).ok()?;
            let fresh =
                file.metadata().ok()?.modified().ok()?.elapsed().ok()? < Duration::from_secs(5);
            file.take(256 * 1024).read_to_end(&mut bytes).ok()?;
            let mut record: Record = serde_json::from_slice(&bytes).ok()?;
            if !fresh && matches!(record.session.harness.as_str(), "pi" | "opencode") {
                record.session.state = "-".into();
            }
            if uuid::Uuid::parse_str(&record.id).is_err() {
                return None;
            }
            // A shared probe, so dashboards probing at once never read each other as the host.
            let file = File::open(lock_path(state, &record.id)).ok()?;
            match FileExt::try_lock_shared(&file) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Some(record),
                _ => None,
            }
        })
        .collect()
}

pub(crate) fn connect(record: &Record) -> io::Result<UnixStream> {
    let mut stream = UnixStream::connect(&record.socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(&frame(&Request::Attach {
        version: VERSION,
        id: record.id.clone(),
    })?)?;
    match read_one::<Reply>(&mut stream)? {
        Reply::Attached(found)
            if found.id == record.id && found.session.pid == record.session.pid => {}
        Reply::Error(error) => return Err(io::Error::other(error)),
        _ => return Err(io::Error::other("terminal host identity changed")),
    }
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    stream.set_nonblocking(true)?;
    Ok(stream)
}

pub(crate) fn stop(record: &Record) -> io::Result<()> {
    let mut stream = UnixStream::connect(&record.socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    stream.write_all(&frame(&Request::Stop {
        id: record.id.clone(),
    })?)?;
    match read_one::<Reply>(&mut stream)? {
        Reply::Stopped => Ok(()),
        Reply::Error(error) => Err(io::Error::other(error)),
        _ => Err(io::Error::other("terminal host did not confirm stop")),
    }
}

/// The screen and scrollback the host holds for `record`. Opens no viewer and sends no input.
pub(crate) fn text(record: &Record) -> io::Result<Text> {
    let mut stream = UnixStream::connect(&record.socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    stream.write_all(&frame(&Request::Text {
        id: record.id.clone(),
    })?)?;
    match read_one::<Reply>(&mut stream)? {
        Reply::Text(text) => Ok(*text),
        Reply::Error(error) => Err(io::Error::other(error)),
        _ => Err(io::Error::other("terminal host did not send its screen")),
    }
}

fn screen_text(screen: &vt100::Screen) -> Text {
    // A copy, so reading never moves what an attached dashboard has scrolled to.
    let mut screen = screen.clone();
    let (rows, cols) = screen.size();
    let line = |screen: &vt100::Screen| screen.rows(0, cols).next().unwrap_or_default();
    screen.set_scrollback(usize::MAX);
    let mut scrollback = Vec::new();
    while screen.scrollback() > 0 {
        scrollback.push(line(&screen).trim_end().to_owned());
        screen.set_scrollback(screen.scrollback() - 1);
    }
    Text {
        rows,
        cols,
        alternate: screen.alternate_screen(),
        scrollback,
        screen: screen
            .rows(0, cols)
            .map(|row| row.trim_end().to_owned())
            .collect(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn launch(
    exe: &Path,
    state: &Path,
    command: &Command,
    session: Session,
    what: &str,
    rows: u16,
    cols: u16,
    colors: Colors,
    shell: bool,
) -> io::Result<Record> {
    crate::private_dir(&directory(state)).map_err(io::Error::other)?;
    // macOS Unix socket paths are short. The state directory can be arbitrarily
    // deep; only this private endpoint lives in the system temporary directory.
    let sockets = PathBuf::from(format!("/tmp/cones-terminals-{}", unsafe {
        libc::geteuid()
    }));
    crate::private_dir(&sockets).map_err(io::Error::other)?;
    let id = uuid::Uuid::new_v4().to_string();
    let record = Record {
        socket: sockets.join(&id),
        id,
        session,
        what: what.into(),
        notes: None,
    };
    // The host has no terminal of its own to ask, so the dashboard's answer goes along.
    let images = (crate::graphics::supported()
        && std::env::var_os(crate::graphics::CLAUDE_FORCE).is_none())
    .then(|| {
        (
            crate::graphics::CLAUDE_FORCE.as_bytes().to_vec(),
            Some(b"1".to_vec()),
        )
    });
    let launch = Launch {
        program: command.get_program().as_bytes().to_vec(),
        args: command.get_args().map(|a| a.as_bytes().to_vec()).collect(),
        env: command
            .get_envs()
            .map(|(k, v)| (k.as_bytes().to_vec(), v.map(|v| v.as_bytes().to_vec())))
            .chain(images)
            .collect(),
        cwd: command
            .get_current_dir()
            .map(Path::to_owned)
            .unwrap_or(std::env::current_dir()?),
        rows,
        cols,
        colors,
        shell,
        record,
        state: state.to_owned(),
    };
    let mut host = Command::new(exe);
    host.arg("__terminal-host")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    unsafe {
        host.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            // The host outlives whoever started it. A pipe leaked to it, as macOS lets happen
            // when a caller starts several at once, would keep that caller reading forever.
            for fd in 3..libc::getdtablesize().min(4096) {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            Ok(())
        });
    }
    // The dashboard re-executes its own binary, which an install or cleanup may have removed.
    let mut child = host.spawn().map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => io::Error::new(
            e.kind(),
            format!("{} is gone, restart cones", exe.display()),
        ),
        _ => e,
    })?;
    let result = (|| {
        child.stdin.take().unwrap().write_all(&frame(&launch)?)?;
        // Startup has no model calls and returns as soon as the native process
        // exists. Poll the readiness pipe so failed startup cannot freeze the UI.
        let mut output = child.stdout.take().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            use std::os::fd::AsRawFd;
            let mut fd = libc::pollfd {
                fd: output.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            if unsafe { libc::poll(&mut fd, 1, 20) } > 0 {
                let reply: Result<Record, String> = read_one(&mut output)?;
                return reply.map_err(io::Error::other);
            }
            if Instant::now() >= deadline || child.try_wait()?.is_some() {
                return Err(io::Error::other("terminal host did not start"));
            }
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    } else {
        // Reap when it eventually exits without holding up dashboard shutdown.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
    result
}

/// The cones terminal that holds the session `id` names, shown in this one until its client
/// exits. Ending this leaves the client running, as closing a dashboard does. `None` when no
/// cones terminal holds it.
pub fn client(state: &Path, id: &str, session: Option<&Session>) -> Option<io::Result<i32>> {
    records(state)
        .into_iter()
        .find(|r| r.matches_session(id, session))
        .map(open_here)
}

fn open_here(record: Record) -> io::Result<i32> {
    use std::io::IsTerminal;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other(
            "a cones terminal opens only in a terminal",
        ));
    }
    let mut viewer = Viewer::attach(record, Colors::default())?;
    ratatui::crossterm::terminal::enable_raw_mode()?;
    let result = show(&mut viewer);
    let mut out = io::stdout().lock();
    let _ = out.write_all(b"\x1bc\x1b[?1049l\x1b[?25h");
    let _ = out.flush();
    let _ = ratatui::crossterm::terminal::disable_raw_mode();
    result
}

fn show(viewer: &mut Viewer) -> io::Result<i32> {
    let mut out = io::stdout().lock();
    let mut drawn: Option<vt100::Screen> = None;
    loop {
        let (cols, rows) = ratatui::crossterm::terminal::size()?;
        viewer.resize(rows, cols);
        let mut ready = [0, viewer.wakes()].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        // The timeout also notices a new terminal size.
        unsafe { libc::poll(ready.as_mut_ptr(), 2, 100) };
        if ready[0].revents != 0 {
            let mut bytes = [0; 4096];
            // SAFETY: reads at most the buffer's length. Not `io::stdin`, whose buffer would
            // hide bytes from the next poll.
            match unsafe { libc::read(0, bytes.as_mut_ptr().cast(), bytes.len()) } {
                n if n > 0 => viewer.write(&bytes[..n as usize]),
                0 => return Ok(0),
                _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
                _ => return Err(io::Error::last_os_error()),
            }
        }
        let changed = viewer.pump()?;
        if changed {
            let screen = viewer.display_screen().clone();
            let same = drawn.as_ref().filter(|d| {
                d.size() == screen.size() && d.alternate_screen() == screen.alternate_screen()
            });
            match same {
                Some(before) => out.write_all(&screen.state_diff(before))?,
                None => {
                    out.write_all(b"\x1bc")?;
                    if screen.alternate_screen() {
                        out.write_all(b"\x1b[?1049h")?;
                    }
                    out.write_all(&screen.state_formatted())?;
                }
            }
            out.flush()?;
            drawn = Some(screen);
        }
        if let Some(status) = viewer.exited() {
            return Ok(status.code().unwrap_or(1));
        }
    }
}

/// Where a dashboard's connection is: a new one gets two seconds to attach, and a closing one
/// is dropped once its last reply is flushed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Link {
    Waiting,
    Attached,
    Closing,
}

struct Peer {
    stream: UnixStream,
    input: Vec<u8>,
    output: Vec<u8>,
    link: Link,
    /// Owes a `Stopped` reply once the child exits.
    stop_pending: bool,
    since: Instant,
}

impl Peer {
    fn queue(&mut self, reply: &Reply) -> io::Result<()> {
        let bytes = frame(reply)?;
        if self.output.len() + bytes.len() > CAP {
            return Err(io::Error::other("terminal client is not reading"));
        }
        self.output.extend(bytes);
        Ok(())
    }

    fn read(&mut self) -> io::Result<()> {
        let mut bytes = [0; 65536];
        match self.stream.read(&mut bytes) {
            Ok(0) => Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) if self.input.len() + n <= CAP + 4 => {
                self.input.extend_from_slice(&bytes[..n]);
                Ok(())
            }
            Ok(_) => Err(io::Error::other("terminal input exceeds 8 MiB")),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.output.is_empty() {
            match self
                .stream
                .write(&self.output[..self.output.len().min(65536)])
            {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.output.drain(..n);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// Hidden binary entry point. Commands arrive through an anonymous pipe; their
/// arguments, environment and prompts are never persisted in the host registry.
pub fn serve() -> io::Result<i32> {
    let launch: Launch = read_one(&mut io::stdin().lock())?;
    let state = launch.state.clone();
    let mut record = launch.record.clone();
    let prepared = (|| {
        let lock = crate::private_file(&lock_path(&state, &record.id)).map_err(io::Error::other)?;
        lock.try_lock_exclusive()?;
        let listener = UnixListener::bind(&record.socket)?;
        fs::set_permissions(&record.socket, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let mut command = Command::new(OsString::from_vec(launch.program));
        command
            .args(launch.args.into_iter().map(OsString::from_vec))
            .current_dir(launch.cwd);
        for (key, value) in launch.env {
            let key = OsString::from_vec(key);
            if let Some(value) = value {
                command.env(key, OsString::from_vec(value));
            } else {
                command.env_remove(key);
            }
        }
        let startup = if launch.shell {
            command
                .get_envs()
                .find(|(key, _)| *key == "ZDOTDIR")
                .and_then(|(_, value)| value)
                .map(PathBuf::from)
                .filter(|path| {
                    path.file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with("cones-shell-"))
                })
                .map(|source| {
                    let copy = tempfile::Builder::new()
                        .prefix("shell-")
                        .tempdir_in(directory(&state))?;
                    fs::copy(source.join(".zshenv"), copy.path().join(".zshenv"))?;
                    command.env("ZDOTDIR", copy.path());
                    Ok::<_, io::Error>(copy)
                })
                .transpose()?
        } else {
            None
        };
        let spawn = if launch.shell {
            Viewer::spawn_terminal
        } else {
            Viewer::spawn
        };
        let viewer = spawn(command, launch.rows, launch.cols, None, launch.colors)?;
        record.session.pid = Some(viewer.pid());
        record.notes = viewer.notes();
        save(&state, &record)?;
        Ok::<_, io::Error>((lock, listener, viewer, startup))
    })();
    match prepared {
        Err(error) => {
            let mut ready = io::stdout().lock();
            let _ = ready.write_all(&frame(&Err::<Record, _>(error.to_string()))?);
            let _ = ready.flush();
            let _ = fs::remove_file(&record.socket);
            Err(error)
        }
        Ok((_lock, listener, mut viewer, _startup)) => {
            let mut ready = io::stdout().lock();
            if ready
                .write_all(&frame(&Ok::<_, String>(&record))?)
                .and_then(|_| ready.flush())
                .is_err()
            {
                let _ = fs::remove_file(record_path(&state, &record.id));
                let _ = fs::remove_file(&record.socket);
                return Ok(1);
            }
            drop(ready);
            let result = host_loop(&listener, &mut viewer, &state, &mut record);
            drop(viewer);
            let _ = fs::remove_file(record_path(&state, &record.id));
            let _ = fs::remove_file(&record.socket);
            let _ = fs::remove_file(lock_path(&state, &record.id));
            result
        }
    }
}

fn host_loop(
    listener: &UnixListener,
    viewer: &mut Viewer,
    state: &Path,
    record: &mut Record,
) -> io::Result<i32> {
    let mut peers: Vec<Peer> = Vec::new();
    let mut previous = None;
    let mut images_sent = 0;
    let mut last_report = Instant::now() - Duration::from_secs(1);
    let mut stopped = None;
    let mut ending = false;
    let mut retired = false;
    loop {
        while let Ok((stream, _)) = listener.accept() {
            if peers.len() >= 8 {
                continue;
            }
            stream.set_nonblocking(true)?;
            peers.push(Peer {
                stream,
                input: Vec::new(),
                output: Vec::new(),
                link: Link::Waiting,
                stop_pending: false,
                since: Instant::now(),
            });
        }
        let mut dirty = viewer.pump()?;
        peers.retain_mut(|peer| peer.read().is_ok());
        let mut attached = peers.iter().any(|peer| peer.link == Link::Attached);
        for peer in &mut peers {
            let result = (|| {
                while let Some(request) = decode::<Request>(&mut peer.input)? {
                    match request {
                        Request::Stop { id } if id == record.id => {
                            viewer.terminate();
                            peer.stop_pending = true;
                            ending = true;
                        }
                        Request::Text { id } if id == record.id => {
                            peer.queue(&Reply::Text(Box::new(screen_text(viewer.screen()))))?;
                            peer.link = Link::Closing;
                        }
                        Request::Attach { version, id }
                            if peer.link == Link::Waiting
                                && !attached
                                && !ending
                                && version == VERSION
                                && id == record.id =>
                        {
                            peer.link = Link::Attached;
                            attached = true;
                            viewer.scroll(-i32::MAX);
                            previous = None;
                            images_sent = 0;
                            dirty = true;
                            peer.queue(&Reply::Attached(Box::new(record.clone())))?;
                        }
                        Request::Attach { .. } => {
                            peer.queue(&Reply::Error("terminal is already open in another dashboard, or the host protocol differs".into()))?;
                            peer.link = Link::Closing;
                        }
                        Request::Input(bytes) if peer.link == Link::Attached => {
                            viewer.write(&bytes)
                        }
                        Request::Resize(rows, cols) if peer.link == Link::Attached => {
                            viewer.resize(rows.min(512), cols.min(1024));
                            previous = None;
                            dirty = true;
                        }
                        Request::Scroll(lines) if peer.link == Link::Attached => {
                            dirty |= viewer.scroll(lines);
                        }
                        Request::Update(session)
                            if peer.link == Link::Attached
                                && !ending
                                && !retired
                                && session.pid == record.session.pid =>
                        {
                            record.session = *session;
                            if let Some(report) = viewer.native_report() {
                                report.apply(&mut record.session);
                            } else if matches!(record.session.harness.as_str(), "pi" | "opencode") {
                                record.session.state = "-".into();
                            }
                            save(state, record)?;
                        }
                        // Another process's row, such as the background session a hosted
                        // `claude attach` shows, never replaces the record or ends the view.
                        Request::Update(_) if peer.link == Link::Attached => {}
                        _ => return Err(io::Error::other("invalid terminal request")),
                    }
                }
                peer.flush()
            })();
            if result.is_err() {
                peer.link = Link::Closing;
                peer.output.clear();
            }
        }
        if viewer.exited().is_some() {
            if !retired {
                fs::remove_file(record_path(state, &record.id))?;
                retired = true;
                stopped = Some(Instant::now());
            }
            for peer in &mut peers {
                if std::mem::take(&mut peer.stop_pending) {
                    peer.queue(&Reply::Stopped)?;
                }
            }
        }
        if !ending && !retired && last_report.elapsed() >= Duration::from_secs(1) {
            if let Some(report) = viewer.native_report() {
                let previous_id = record.session.session_id.clone();
                report.apply(&mut record.session);
                if record.session.session_id != previous_id
                    && (previous_id.starts_with("ses_")
                        || uuid::Uuid::parse_str(&previous_id).is_ok())
                {
                    record.session.forked_from = None;
                }
                // A failed observation write must not end the native terminal.
                // Readers withdraw expired state until publication recovers.
                let _ = save(state, record);
            } else if matches!(record.session.harness.as_str(), "pi" | "opencode")
                && record.session.state != crate::fleet::State::Unknown
            {
                record.session.state = "-".into();
                let _ = save(state, record);
            }
            dirty = true;
            last_report = Instant::now();
        }
        if dirty || viewer.exited().is_some() {
            if let Some(peer) = peers.iter_mut().find(|p| p.link == Link::Attached) {
                let (snapshot, live) = viewer.snapshot(previous.as_ref(), &mut images_sent);
                previous = Some(live);
                if peer.queue(&Reply::Screen(Box::new(snapshot))).is_err() {
                    peer.link = Link::Closing;
                    peer.output.clear();
                }
            }
            if viewer.exited().is_some() {
                stopped.get_or_insert_with(Instant::now);
            }
        }
        peers.retain_mut(|peer| {
            peer.flush().is_ok()
                && match peer.link {
                    Link::Waiting => peer.since.elapsed() < Duration::from_secs(2),
                    Link::Attached => true,
                    Link::Closing => !peer.output.is_empty(),
                }
        });
        if stopped.is_some_and(|at| at.elapsed() >= Duration::from_millis(300)) {
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
