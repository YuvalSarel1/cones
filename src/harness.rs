pub mod spec;
pub use spec::{by_name, known, launchable, spec};

use crate::config::{HarnessKind, Policy, ResolvedJob};
use crate::folder::{
    Delivery::{self, NotSent, Unclear},
    Sender,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Invocation {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
    pub timeout_s: f64,
    /// The harness the worker starts. Absent in an invocation from before Codex jobs: Claude.
    #[serde(default)]
    pub harness: Option<HarnessKind>,
    /// The run's state directory, which a daemon worker names its session through.
    #[serde(default)]
    pub state: Option<PathBuf>,
    /// The Codex provider whose daemon runs the job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

pub trait Harness {
    fn compile(&self, job: &ResolvedJob) -> Result<Invocation>;
    /// `policy` says whether the resumed session skips permission prompts, as a new one would.
    fn resume(
        &self,
        session_id: &str,
        cwd: &Path,
        policy: &Policy,
    ) -> Result<std::process::Command>;
    /// Open a session that is still running elsewhere in this terminal; resume would refuse it.
    fn attach(&self, session_id: &str, cwd: &Path) -> Result<std::process::Command>;
    fn transcript(&self, session_id: &str, cwd: &Path) -> Result<PathBuf>;
}

pub struct Claude;
pub fn adapter(kind: HarnessKind) -> Result<Box<dyn Harness>> {
    match (
        kind,
        spec(kind).execution.enforcement,
        spec(kind).execution.result,
    ) {
        (HarnessKind::Claude, spec::Support::Supported, spec::Support::Supported) => {
            Ok(Box::new(Claude))
        }
        (HarnessKind::Codex, spec::Support::Supported, spec::Support::Supported) => {
            Ok(Box::new(Codex))
        }
        _ => bail!("{kind} has no execution adapter in v0.1. Use harness: claude"),
    }
}

/// Whether cones can supervise a run on this harness. `adapter` remains the one place that
/// decides, so a job the config accepts is a job the installer and the runner can carry.
pub fn executes(kind: HarnessKind) -> bool {
    adapter(kind).is_ok()
}

/// Every harness a job may name, for a message that offers the answer with the refusal.
pub fn executing() -> Vec<HarnessKind> {
    known().iter().copied().filter(|k| executes(*k)).collect()
}

/// Native session launch with harness-owned permissions and lifetime.
/// Background commands return after launch; foreground commands are daemon clients.
/// See docs/harness.md and docs/dashboard.md for the ownership boundary.
pub enum Start {
    Background(std::process::Command),
    Foreground(std::process::Command),
}

/// `title` goes to the harness's own launch flag; a harness without one gets `None` here and
/// is renamed by the caller once the session has an id.
pub fn start(
    kind: HarnessKind,
    dir: &Path,
    prompt: &str,
    title: Option<&str>,
    policy: &Policy,
) -> Result<Start> {
    let launch = spec(kind)
        .launch
        .as_ref()
        .context("harness has no launch operation")?;
    let name = kind.to_string();
    // Dropping the instruction would start a session that looks like the one asked for.
    ensure!(
        prompt.is_empty() || !launch.prompt.is_empty(),
        "{name} cannot open an interactive session with an instruction; start it without \
         one and type the instruction there"
    );
    let path = executable(&name, &launch_path())
        .ok_or_else(|| anyhow::anyhow!("{name} not found on the launch PATH"))?;
    let path = native_executable(kind, path);
    leave_and_return(kind)?;
    let named: Vec<OsString> = match title {
        Some(title) => {
            let flag = launch
                .name
                .as_ref()
                .with_context(|| format!("{name} has no launch flag for a session name"))?;
            vec![flag.into(), title.into()]
        }
        None => Vec::new(),
    };
    let mut start = match launch.handler {
        spec::LaunchHandler::ClaudeBackground => {
            // `--bg` refuses a folder Claude has not trusted, having no screen to ask on. A
            // config cones cannot write leaves that refusal, which the dashboard answers by
            // asking in the pane.
            let _ = trust_claude(&crate::fleet::claude_dir()?, dir);
            let mut c = std::process::Command::new(path);
            c.args(&named)
                .args(session_args(kind, None, prompt, policy)?)
                .current_dir(dir);
            Start::Background(c)
        }
        spec::LaunchHandler::CodexRemote => {
            let home = crate::codex::provider_home(
                &crate::codex::home(&crate::fleet::claude_dir()?),
                policy.provider_for(kind),
            )?;
            let (path, remote) = codex_remote(&path, &home)?;
            // A detached launch has no screen to answer Codex's trust question on. A daemon
            // that refuses the write leaves the question to the client, as before.
            let _ = crate::codex::control::trust(&home, dir);
            let mut c = std::process::Command::new(path);
            c.args(&named)
                .args(session_args(kind, Some((&remote, dir)), prompt, policy)?)
                .current_dir(dir);
            spec(kind).home.set_command_home(&mut c, &home);
            Start::Foreground(c)
        }
        spec::LaunchHandler::Terminal => {
            let mut c = std::process::Command::new(&path);
            // ponytail: 512 bytes is below the roughly 1,000 at which a node process was
            // SIGKILLed on the owner's Mac, cause outside cones and unidentified.
            let on_command_line = kind != HarnessKind::Pi || prompt.len() <= 512;
            let native_args = if on_command_line {
                session_args(kind, None, prompt, policy)?
            } else {
                c.env("CONES_PI_PROMPT", prompt);
                let mut args = session_args(kind, None, "", policy)?;
                args.truncate(args.len() - launch.prompt.len());
                args
            };
            let native_args = if kind == HarnessKind::Opencode {
                opencode_session(&mut c, &path, native_args)?
            } else {
                native_args
            };
            c.args(&named).args(native_args).current_dir(dir);
            if kind == HarnessKind::Opencode {
                c.env(crate::opencode::reporting::ENABLE, "1");
            } else if kind == HarnessKind::Pi {
                c.env(crate::pi::reporting::ENABLE, "1");
            }
            Start::Foreground(c)
        }
    };
    let (Start::Background(c) | Start::Foreground(c)) = &mut start;
    provider_env(
        c,
        launch,
        policy.bedrock,
        policy.aws_profile.as_deref(),
        policy.aws_region.as_deref(),
    );
    folder_env(c);
    drop_host_identity(c);
    if launch.stdin_prompt && !prompt.is_empty() {
        let Start::Foreground(command) = start else {
            bail!("stdin prompts require a terminal harness");
        };
        return Ok(Start::Foreground(stdin_prompt(command, prompt)?));
    }
    Ok(start)
}

/// Accept Claude's trust dialog for `dir` the way answering it does: its `projects` entry in
/// Claude's `.claude.json` gets `hasTrustDialogAccepted`. Only that folder's entry changes, and
/// nothing is written when the folder or a folder above it is already trusted, or when there is
/// no config to add to. The file is replaced whole, so a Claude saving its own copy at the same
/// moment can drop the entry; that launch then meets the trust question as before.
pub fn trust_claude(claude: &Path, dir: &Path) -> Result<()> {
    let file =
        if std::env::var_os(&spec(HarnessKind::Claude).home.env).is_some_and(|d| !d.is_empty()) {
            claude.join(".claude.json")
        } else {
            claude.with_file_name(".claude.json")
        };
    let mut config: Value = serde_json::from_slice(&std::fs::read(&file)?)?;
    let dir = dir.canonicalize()?;
    let projects = config["projects"].as_object();
    if dir.ancestors().any(|d| {
        projects
            .and_then(|p| p.get(d.to_str()?))
            .is_some_and(|p| p["hasTrustDialogAccepted"] == true)
    }) {
        return Ok(());
    }
    let key = dir.to_str().context("folder path is not UTF-8")?;
    let projects = config
        .as_object_mut()
        .context("Claude's config is not an object")?
        .entry("projects")
        .or_insert_with(|| serde_json::json!({}));
    let entry = projects
        .as_object_mut()
        .context("Claude's projects are not an object")?
        .entry(key)
        .or_insert_with(|| serde_json::json!({}));
    entry
        .as_object_mut()
        .context("Claude's project entry is not an object")?
        .insert("hasTrustDialogAccepted".into(), true.into());
    let pending = file.with_extension(format!("json.cones-{}", std::process::id()));
    std::fs::write(&pending, serde_json::to_vec_pretty(&config)?)?;
    std::fs::set_permissions(&pending, std::fs::metadata(&file)?.permissions())?;
    std::fs::rename(&pending, &file)?;
    Ok(())
}

/// What Claude prints when `--bg` meets a folder the owner has not trusted yet. A background
/// session has no screen to ask on, so it refuses instead of showing its trust dialog.
pub const UNTRUSTED_WORKSPACE: &str = "Workspace not trusted";

/// The refused background start, run in the foreground so Claude asks its own trust question in
/// the pane. Trust stays the harness's decision; cones only gives it a screen.
pub fn foreground(background: &std::process::Command) -> std::process::Command {
    let mut command = std::process::Command::new(background.get_program());
    let mut options = true;
    for arg in background.get_args() {
        options &= arg != "--";
        if !(options && arg == "--bg") {
            command.arg(arg);
        }
    }
    if let Some(dir) = background.get_current_dir() {
        command.current_dir(dir);
    }
    for (name, value) in background.get_envs() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command
}

/// Copilot's npm shim waits on a native child. Spawn that same packaged binary so
/// the viewer PID is the client PID; arbitrary user wrappers keep their behavior.
fn native_executable(kind: HarnessKind, path: PathBuf) -> PathBuf {
    if kind != HarnessKind::Copilot {
        return path;
    }
    let Some(loader) = path
        .canonicalize()
        .ok()
        .filter(|p| p.ends_with("@github/copilot/npm-loader.js"))
    else {
        return path;
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        _ => return path,
    };
    let Some(package) = loader.parent() else {
        return path;
    };
    // npm puts the platform package beside the loader's package or nests it inside,
    // depending on the Copilot release.
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os => os,
    };
    let platform = format!("copilot-{os}-{arch}");
    [
        package.with_file_name(&platform),
        package.join("node_modules/@github").join(&platform),
    ]
    .iter()
    .find_map(|dir| executable("copilot", &dir.to_string_lossy()))
    .unwrap_or(path)
}

fn stdin_prompt(mut command: std::process::Command, prompt: &str) -> Result<std::process::Command> {
    command.env("CONES_LAUNCH_STDIN", prompt);
    bind_stdin_prompt(command, prompt)
}

/// Whether a fork names its child: cones picks the new conversation's id and passes it.
pub fn fork_names_child(kind: HarnessKind) -> bool {
    spec(kind)
        .operations
        .fork
        .as_ref()
        .is_some_and(|fork| fork.args.iter().any(|a| a == "{new_id}"))
}

/// Whether the program a pane runs is a harness that draws its screen on stderr.
pub(crate) fn screen_on_stderr(program: &std::ffi::OsStr) -> bool {
    Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(by_name)
        .is_some_and(|spec| spec.viewer.screen_on_stderr)
}

/// Restore the anonymous stdin binding when a command crosses the terminal-host
/// boundary. Remove the transport marker before executing the native harness.
#[doc(hidden)]
pub fn restore_stdin_prompt(
    mut command: std::process::Command,
) -> std::io::Result<std::process::Command> {
    let prompt = command
        .get_envs()
        .find(|(key, _)| *key == "CONES_LAUNCH_STDIN")
        .and_then(|(_, value)| value)
        .map(|value| value.to_string_lossy().into_owned());
    command.env_remove("CONES_LAUNCH_STDIN");
    match prompt {
        Some(prompt) => bind_stdin_prompt(command, &prompt).map_err(std::io::Error::other),
        None => Ok(command),
    }
}

fn bind_stdin_prompt(
    mut command: std::process::Command,
    prompt: &str,
) -> Result<std::process::Command> {
    use std::{
        io::{Seek, Write},
        os::{fd::AsRawFd, unix::process::CommandExt},
    };
    let mut input = tempfile::tempfile()?;
    input.write_all(prompt.as_bytes())?;
    input.rewind()?;
    // The captured anonymous file is dropped if launch is cancelled. In the child,
    // only async-signal-safe descriptor operations run before exec.
    unsafe {
        command.pre_exec(move || {
            if libc::lseek(input.as_raw_fd(), 0, libc::SEEK_SET) < 0
                || libc::dup2(input.as_raw_fd(), libc::STDIN_FILENO) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(command)
}

/// Fork through the native CLI. No transcript copying and no synthetic user turn.
pub fn fork(entry: &crate::history::Entry, new_id: Option<&str>, policy: &Policy) -> Result<Start> {
    crate::t3::refuse(&entry.key.session_id)?;
    let mut entry = entry.clone();
    if entry.key.harness == "opencode" {
        entry.transcript = crate::opencode::session_database(
            &entry.key.home,
            &entry.key.session_id,
            &entry.cwd,
            (!entry.transcript.as_os_str().is_empty()).then_some(entry.transcript.as_path()),
        )?;
    }
    ensure!(entry.cwd.is_dir(), "the session folder no longer exists");
    ensure!(
        entry.transcript.is_file(),
        "the source transcript no longer exists"
    );
    ensure!(
        !entry.archived,
        "resume an archived session before forking it"
    );
    let spec = by_name(&entry.key.harness).context("unknown fork harness")?;
    check_operation(spec, &spec.operations.fork, "fork")?;
    if fork_names_child(spec.kind) {
        ensure!(
            new_id.is_some_and(|id| uuid::Uuid::parse_str(id).is_ok()),
            "{} fork requires an exact new session UUID",
            spec.kind
        );
    }
    let template = with_flags(
        &spec.operations.fork.as_ref().expect("checked fork").args,
        &start_flags(spec.kind, policy),
    );
    let path = executable(&spec.name, &launch_path())
        .with_context(|| format!("{} not found", spec.name))?;
    let mut command = if spec.kind == HarnessKind::Codex {
        // The daemon makes the fork, with the permissions a remote `codex fork` refuses to pass,
        // and the client joins it as it joins any thread the daemon holds.
        let forked = codex_fork(&entry, policy)?;
        codex_client(
            &entry.key.home,
            &forked,
            &entry.cwd,
            &spec.commands.attach,
            false,
        )?
    } else {
        let mut command = std::process::Command::new(path);
        command
            .args(spec::args(
                &template,
                &[
                    ("id", entry.key.session_id.as_ref()),
                    ("transcript", entry.transcript.as_os_str()),
                    ("new_id", new_id.unwrap_or("").as_ref()),
                ],
            )?)
            .current_dir(&entry.cwd);
        if spec.kind == HarnessKind::Opencode {
            crate::opencode::require_session(&entry.transcript, &entry.key.session_id)?;
            command
                .env("OPENCODE_DB", &entry.transcript)
                .env(crate::opencode::reporting::ENABLE, "1");
        }
        command
    };
    spec.home.set_command_home(&mut command, &entry.key.home);
    if spec.kind == HarnessKind::Pi {
        command.env(crate::pi::reporting::ENABLE, "1");
    }
    if let Some(launch) = &spec.launch {
        provider_env(
            &mut command,
            launch,
            policy.bedrock,
            policy.aws_profile.as_deref(),
            policy.aws_region.as_deref(),
        );
    }
    folder_env(&mut command);
    drop_host_identity(&mut command);
    Ok(Start::Foreground(command))
}

/// The environment of the terminal cones was started from names that terminal and, when cones
/// itself was launched from inside an agent, that agent's live session: its IDE socket, its
/// messaging socket and its identifiers. A pane is neither, so passing those on makes a session
/// report a host it does not run in. A provider switch is not identity: a shell or directory rule
/// that exports `CLAUDE_CODE_USE_BEDROCK` means the user's sessions there run on Bedrock, so it
/// stays, and a value cones set on this command is this launch's own policy and always wins.
const HOST_IDENTITY: [&str; 15] = [
    "CONES_PI_REPORT",
    "AI_AGENT",
    "CLAUDECODE",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_SSE_PORT",
    "CLAUDE_EFFORT",
    "CLAUDE_JOB_DIR",
    "CLAUDE_PID",
    "CODEX_THREAD_ID",
];

/// `TERM_PROGRAM` decides which terminal a native CLI adapts its keys to, and the viewer answers
/// for none of them: it sends shift+enter as ESC CR rather than a kitty sequence, so an inherited
/// name makes a CLI expect key encodings the pane never produces.
const HOST_TERMINAL: [&str; 2] = ["TERM_PROGRAM", "TERM_PROGRAM_VERSION"];

/// A `claude` typed in a terminal opened on `dir` sees whatever the user's login shell exports
/// there: rc files, `chpwd` hooks and direnv can all pick the provider, profile or region per
/// folder. A launch takes each such value that differs from cones' own environment. A value cones
/// set on the command is this launch's policy and still wins, and host identity stays out.
/// Aliases and functions are not run, but the variables an alias of the harness's own name sets
/// before its command, as in `alias claude='CLAUDE_CODE_USE_BEDROCK=1 claude'`, are taken too.
fn folder_env(command: &mut std::process::Command) {
    let (Some(dir), Some(shell)) = (
        command.get_current_dir().map(Path::to_owned),
        std::env::var_os("SHELL").filter(|shell| !shell.is_empty()),
    ) else {
        return;
    };
    let name = Path::new(command.get_program())
        .file_name()
        .map(OsStr::to_owned);
    let env = shell_env(&shell, &dir, name.as_deref());
    apply_folder_env(command, env);
}

fn apply_folder_env(command: &mut std::process::Command, env: Vec<(OsString, OsString)>) {
    let ours: Vec<OsString> = command
        .get_envs()
        .map(|(name, _)| name.to_owned())
        .collect();
    for (name, value) in env {
        let skip = ours.contains(&name)
            || std::env::var_os(&name).as_ref() == Some(&value)
            || name.to_str().is_some_and(|name| {
                SHELL_BOOKKEEPING.contains(&name)
                    || name.starts_with("CONES_FOLDER_")
                    || HOST_IDENTITY.contains(&name)
                    || HOST_TERMINAL.contains(&name)
            });
        if !skip {
            command.env(name, value);
        }
    }
}

const SHELL_BOOKKEEPING: [&str; 4] = ["PWD", "OLDPWD", "SHLVL", "_"];

/// Run the login shell as `-l -i` in `dir` and read its exported environment, then the
/// assignments `alias` leads with, which win as they would on a typed command. The shell gets its own session
/// so an interactive rc cannot take the dashboard's terminal, writes to a file so a daemon an rc
/// leaves behind cannot hold the read open, and is killed after five seconds. Any failure means
/// no folder environment, never a failed launch.
// ponytail: one shell per launch, about 0.3s; cache per folder if launches get hot.
fn shell_env(shell: &OsStr, dir: &Path, alias: Option<&OsStr>) -> Vec<(OsString, OsString)> {
    use std::os::unix::{ffi::OsStrExt, process::CommandExt};
    let (Ok(out), Ok(aliases)) = (
        tempfile::NamedTempFile::new(),
        tempfile::NamedTempFile::new(),
    ) else {
        return Vec::new();
    };
    let mut c = std::process::Command::new(shell);
    // Quoted `$NAME`, `&&` and `;` read the same in sh, bash, zsh and fish. A missing alias
    // fails `alias`, which must not fail the read, so `true` ends the command.
    c.args([
        "-l",
        "-i",
        "-c",
        r#"cd -- "$CONES_FOLDER_DIR" && env -0 > "$CONES_FOLDER_ENV" && alias "$CONES_FOLDER_ALIAS" > "$CONES_FOLDER_ALIASES" 2>/dev/null; true"#,
    ])
    .env("CONES_FOLDER_DIR", dir)
    .env("CONES_FOLDER_ENV", out.path())
    .env("CONES_FOLDER_ALIAS", alias.unwrap_or_default())
    .env("CONES_FOLDER_ALIASES", aliases.path())
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null());
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let Ok(mut child) = c.spawn() else {
        return Vec::new();
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            _ => break None,
        }
    };
    if !status.is_some_and(|status| status.success()) {
        // SAFETY: the child leads its own process group, so this reaches only its shell.
        unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
        let _ = child.wait();
        return Vec::new();
    }
    let bytes = std::fs::read(out.path()).unwrap_or_default();
    let exported = bytes.split(|&b| b == 0).filter_map(|entry| {
        let at = entry.iter().position(|&b| b == b'=').filter(|&at| at > 0)?;
        Some((
            OsStr::from_bytes(&entry[..at]).to_owned(),
            OsStr::from_bytes(&entry[at + 1..]).to_owned(),
        ))
    });
    let aliased = alias_env(&std::fs::read_to_string(aliases.path()).unwrap_or_default());
    // A map, so an alias's value replaces the exported one of the same name.
    exported
        .chain(aliased)
        .collect::<BTreeMap<_, _>>()
        .into_iter()
        .collect()
}

/// The `NAME=value` words an alias definition starts with, as `alias NAME` prints it in zsh
/// (`claude='A=1 claude'`) or bash (`alias claude='A=1 claude'`). Flags and the command are
/// not taken: they would change what the launch runs, not where it runs.
// ponytail: stops at a value needing expansion (`$`, backticks); evaluate it in the shell if wrappers need it.
fn alias_env(printed: &str) -> Vec<(OsString, OsString)> {
    let line = printed.trim_end();
    let line = line.strip_prefix("alias ").unwrap_or(line);
    let Some((_, body)) = line.split_once('=') else {
        return Vec::new();
    };
    let name = |n: &str| {
        n.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    shell_words(&shell_words(body).concat())
        .into_iter()
        .map_while(|word| {
            let (n, v) = word.split_once('=')?;
            (name(n) && !v.contains(['$', '`'])).then(|| (n.into(), v.into()))
        })
        .collect()
}

/// Split shell text into words, removing single quotes, double quotes and backslashes.
fn shell_words(text: &str) -> Vec<String> {
    let (mut words, mut word) = (Vec::new(), None::<String>);
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' => words.extend(word.take()),
            '\'' => {
                let w = word.get_or_insert_default();
                w.extend(chars.by_ref().take_while(|&c| c != '\''));
            }
            '"' => {
                let w = word.get_or_insert_default();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => w.extend(chars.next()),
                        c => w.push(c),
                    }
                }
            }
            '\\' => word.get_or_insert_default().extend(chars.next()),
            c => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}

fn drop_host_identity(command: &mut std::process::Command) {
    let ours: Vec<OsString> = command
        .get_envs()
        .map(|(name, _)| name.to_owned())
        .collect();
    for name in HOST_IDENTITY.iter().chain(&HOST_TERMINAL) {
        if !ours.iter().any(|ours| ours == OsStr::new(name)) {
            command.env_remove(name);
        }
    }
}

/// AWS_PROFILE and AWS_REGION go to every harness: each resolves AWS through the same
/// chain, so a profile and region are credentials, not a Claude setting. Only the
/// Bedrock switch belongs to one harness, and only a definition that names one gets it;
/// a harness without one refuses `bedrock` in validation instead of ignoring it.
/// A native settings file can still override the switch cones passes.
fn provider_env(
    c: &mut std::process::Command,
    launch: &spec::Launch,
    bedrock: Option<bool>,
    profile: Option<&str>,
    region: Option<&str>,
) {
    for (key, set) in [("AWS_PROFILE", profile), ("AWS_REGION", region)] {
        if let Some(v) = set {
            c.env(key, v);
        }
    }
    if let Some(switch) = &launch.bedrock {
        match bedrock {
            Some(true) => {
                c.env(switch, "1");
            }
            // An explicit "0" outranks a folder shell's export; a removal would let it back in.
            Some(false) => {
                c.env(switch, "0");
            }
            None => {}
        }
    }
}

/// The harness's own no-prompt flag when the owner's settings ask for it. Every way cones
/// starts a session, a launch, fork, resume or coordinator, takes it from here.
pub fn skip_permissions(kind: HarnessKind, policy: &Policy) -> &'static [String] {
    match &spec(kind).launch {
        Some(launch) if policy.skip_permissions_for(kind) => &launch.skip_permissions,
        _ => &[],
    }
}

/// The permission flag, and the image flags when the terminal around cones draws images.
fn start_flags(kind: HarnessKind, policy: &Policy) -> Vec<String> {
    let mut flags = skip_permissions(kind, policy).to_vec();
    if let Some(launch) = &spec(kind).launch
        && crate::graphics::supported()
    {
        flags.extend_from_slice(&launch.images);
    }
    flags
}

pub(crate) const OPENCODE_STANDALONE: &str = "--standalone";

/// OpenCode 2 clients share a background service by default, which holds its own database and
/// config and ignores the client's. Each cones client keeps its own server, so the native home,
/// `OPENCODE_DB` and the reporter work as on 1.x, which has no such flag.
pub(crate) fn opencode_standalone(path: &Path) -> bool {
    crate::fleet::probe(std::process::Command::new(path).arg("--help")).is_ok_and(|output| {
        [output.stdout, output.stderr]
            .concat()
            .windows(OPENCODE_STANDALONE.len())
            .any(|word| word == OPENCODE_STANDALONE.as_bytes())
    })
}

/// The interactive client lost `--model` in OpenCode 2, so on that version the model goes
/// through inline config, merged over any the owner already exports.
fn opencode_session(
    command: &mut std::process::Command,
    path: &Path,
    args: Vec<OsString>,
) -> Result<Vec<OsString>> {
    if !opencode_standalone(path) {
        return Ok(args);
    }
    let mut out = vec![OsString::from(OPENCODE_STANDALONE)];
    let mut words = args.into_iter();
    while let Some(word) = words.next() {
        if word != "--model" {
            out.push(word);
            continue;
        }
        let model = words.next().context("--model has no value")?;
        let inherited = std::env::var("OPENCODE_CONFIG_CONTENT").unwrap_or_default();
        let mut config: Value = if inherited.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(&inherited).context("OPENCODE_CONFIG_CONTENT is not JSON")?
        };
        config
            .as_object_mut()
            .context("OPENCODE_CONFIG_CONTENT is not a JSON object")?
            .insert("model".into(), model.to_string_lossy().into());
        command.env("OPENCODE_CONFIG_CONTENT", config.to_string());
    }
    Ok(out)
}

/// `template` with `flags` before its `--`, after which the words are positional.
fn with_flags(template: &[String], flags: &[String]) -> Vec<String> {
    let at = template
        .iter()
        .position(|a| a == "--")
        .unwrap_or(template.len());
    [&template[..at], flags, &template[at..]].concat()
}

/// Model, provider and effort overrides for native sessions; Claude selects its provider
/// through env.
pub fn session_args(
    kind: HarnessKind,
    remote: Option<(&str, &Path)>,
    prompt: &str,
    policy: &Policy,
) -> Result<Vec<OsString>> {
    let launch = spec(kind)
        .launch
        .as_ref()
        .context("harness has no launch operation")?;
    let mut args: Vec<OsString> = launch.prefix.iter().map(OsString::from).collect();
    if let Some((remote, dir)) = remote {
        args.extend(
            spec::args(
                &launch.remote,
                &[("remote", remote.as_ref()), ("cwd", dir.as_os_str())],
            )
            .expect("validated remote template"),
        );
    }
    for (flag, value) in [
        (&launch.model, policy.model_for(kind)),
        (&launch.provider, policy.provider_for(kind)),
        (&launch.effort, policy.effort_for(kind)),
    ] {
        if let (Some(flag), Some(value)) = (flag, value) {
            args.extend([OsString::from(flag), value.into()]);
        }
    }
    args.extend(start_flags(kind, policy).into_iter().map(OsString::from));
    if prompt.is_empty() && (kind.terminal_only() || kind == HarnessKind::Grok) {
        return Ok(args);
    }
    if launch.stdin_prompt {
        // This payload is attached to stdin after constructing the native command.
    } else if let Some(flag) = &launch.prompt_flag {
        args.push(format!("{flag}={prompt}").into());
    } else if kind == HarnessKind::Opencode {
        // OpenCode's positional argument is a project. Assignment also keeps a
        // prompt beginning with "--" from being interpreted as another option.
        args.push(format!("--prompt={prompt}").into());
    } else {
        args.extend(
            spec::args(&launch.prompt, &[("prompt", prompt.as_ref())])
                .expect("validated prompt template"),
        );
    }
    Ok(args)
}

/// Check that the installed harness can run a session the dashboard starts, and
/// say how long that session lives once its viewer is gone.
/// Never add `--bg` to a Claude help probe: it takes precedence over `--help`
/// and starts a real background session.
pub fn leave_and_return(kind: HarnessKind) -> Result<String> {
    let probe = &spec(kind)
        .launch
        .as_ref()
        .context("harness has no launch operation")?
        .probe;
    probe_harness(kind, probe)
}

fn probe_harness(kind: HarnessKind, probe: &spec::Probe) -> Result<String> {
    let name = kind.to_string();
    let path = executable(&name, &launch_path())
        .ok_or_else(|| anyhow::anyhow!("{name} not found on the launch PATH"))?;
    let output = crate::fleet::probe(std::process::Command::new(&path).args(&probe.args))
        .with_context(|| format!("{name} {}", probe.args.join(" ")))?;
    let shown = match probe.output {
        spec::ProbeOutput::Stdout => output.stdout,
        spec::ProbeOutput::Stderr => output.stderr,
        spec::ProbeOutput::Any => [output.stdout, output.stderr].concat(),
    };
    probe.report(output.status.success(), &String::from_utf8_lossy(&shown))
}

/// Resume a thread against the daemon of the home that holds it, not the ambient one:
/// a home pinned to another provider region keeps its own daemon and its own socket.
/// A client resuming thread `id` through its home's daemon. It passes no permission flags: a
/// remote client refuses them ("Permission overrides are not supported when resuming a remote
/// task", Codex 0.154 to 0.163), and the thread keeps the settings it was started or forked with.
pub fn codex_resume(home: &Path, id: &str, cwd: &Path) -> Result<std::process::Command> {
    let definition = spec(HarnessKind::Codex);
    check_operation(definition, &definition.operations.resume, "resume")?;
    codex_client(home, id, cwd, &definition.commands.resume, false)
}

/// Fork the Codex thread `entry` names through its home's daemon, starting the daemon if it is
/// not running, and return the new thread's id. The fork skips approvals and the sandbox when
/// the skip-permissions setting is on, as a launch does.
pub fn codex_fork(entry: &crate::history::Entry, policy: &Policy) -> Result<String> {
    crate::t3::refuse(&entry.key.session_id)?;
    let definition = spec(HarnessKind::Codex);
    check_operation(definition, &definition.operations.fork, "fork")?;
    let path = executable("codex", &launch_path())
        .ok_or_else(|| anyhow::anyhow!("codex not found on the launch PATH"))?;
    codex_remote(&path, &entry.key.home)?;
    crate::codex::control::fork(
        &entry.key.home,
        &entry.key.session_id,
        &entry.cwd,
        policy.skip_permissions_for(HarnessKind::Codex),
    )
    .with_context(|| {
        format!(
            "forking codex thread {} through the daemon in {}",
            entry.key.session_id,
            entry.key.home.display()
        )
    })
}

fn codex_client(
    home: &Path,
    id: &str,
    cwd: &Path,
    template: &[String],
    existing_only: bool,
) -> Result<std::process::Command> {
    let path = executable("codex", &launch_path())
        .ok_or_else(|| anyhow::anyhow!("codex not found on the launch PATH"))?;
    if existing_only {
        // Preserve the native liveness guard used by hover before resolving its address.
        ensure!(
            crate::codex::daemon_pid(home).is_some(),
            "Codex daemon is no longer running"
        );
    }
    let (path, remote) = codex_remote(&path, home)?;
    let mut c = std::process::Command::new(path);
    let spec = spec(HarnessKind::Codex);
    c.env(&spec.home.env, home);
    c.args(spec::args(
        template,
        &[("remote", remote.as_ref()), ("id", id.as_ref())],
    )?)
    .current_dir(cwd);
    Ok(c)
}

/// The native home a row was discovered in. A Codex thread names its own through the rollout
/// it writes, because a home pinned to another provider region keeps its own daemon.
pub fn home_of(session: &crate::fleet::Session, claude: &Path) -> PathBuf {
    by_name(&session.harness).map_or_else(
        || claude.to_owned(),
        |spec| spec.session_home(claude, session),
    )
}

/// One note to a live session, through the delivery its harness declares.
///
/// A harness with no `message` operation cannot be written to from here and says so. Faking it
/// by typing into the session's terminal would put words in the owner's input line, which is
/// not a message from a peer and is not cones' to do.
/// `sender` is the listed session the note comes from, when cones could place it.
pub fn message(
    session: &crate::fleet::Session,
    home: &Path,
    state: &Path,
    text: &str,
    sender: Option<&crate::fleet::Session>,
) -> Result<String> {
    message_from(session, home, state, text, Origin::Plain(sender)).map_err(delivery_error)
}

pub(crate) enum Origin<'a> {
    Plain(Option<&'a crate::fleet::Session>),
    Folder(&'a Sender),
}

fn delivery_error(error: Delivery) -> anyhow::Error {
    match error {
        NotSent(e) | Unclear(e) => e,
    }
}

pub(crate) fn message_from(
    session: &crate::fleet::Session,
    home: &Path,
    state: &Path,
    text: &str,
    sender: Origin<'_>,
) -> Result<String, Delivery> {
    if session.is_t3() {
        return crate::t3::send(&session.session_id, text).map(|_| String::new());
    }
    use std::io::Write;
    let spec = by_name(&session.harness)
        .context("unknown session harness")
        .map_err(NotSent)?;
    let operation = spec
        .operations
        .message
        .as_ref()
        .with_context(|| {
            format!(
                "{} has no message operation, so a note cannot reach it",
                spec.name
            )
        })
        .map_err(NotSent)?;
    match operation {
        spec::Message::PeerInbox { peer_inbox } => {
            let body = envelope(text, sender).map_err(NotSent)?;
            let (mut stream, frames) =
                open_peer_inbox(session, home, &body, &peer_inbox.protocols).map_err(NotSent)?;
            // A failed write_all can have written a prefix. Only the first write can
            // establish that no bytes left.
            let n = stream
                .write(frames.as_bytes())
                .context("writing to Claude's inbox")
                .map_err(NotSent)?;
            if n == 0 {
                return Err(NotSent(anyhow::anyhow!(
                    "Claude's inbox closed before the note"
                )));
            }
            stream
                .write_all(&frames.as_bytes()[n..])
                .and_then(|()| stream.shutdown(std::net::Shutdown::Write))
                .context("finishing the note to Claude")
                .map_err(Unclear)
                .map(|()| String::new())
        }
        spec::Message::Reporter { .. } => {
            let mut body = serde_json::json!({"text": text});
            if matches!(sender, Origin::Folder(_)) && session.pid.is_some() {
                let native = session
                    .native_id
                    .as_ref()
                    .context("the client has not identified a conversation")
                    .map_err(NotSent)?;
                body["session"] = serde_json::json!(native);
            }
            reporter_send(session, state, body, std::time::Duration::ZERO).map(|()| String::new())
        }
        spec::Message::Unavailable { unavailable } => Err(NotSent(anyhow::anyhow!(
            "a note cannot reach {}: {unavailable}",
            spec.name
        ))),
        spec::Message::Command(operation) => {
            // A busy Codex thread takes the note into its running turn, as its TUI does when the
            // owner types mid-turn; only an idle thread or a turn that refuses it is queued.
            let mut notice = String::new();
            // A folder note keeps its queue: the queue carries the sender and the folder's
            // delivery checks, which a steer would skip.
            if spec.kind == HarnessKind::Codex && matches!(sender, Origin::Plain(_)) {
                use crate::codex::control::{Steer, steer};
                // ponytail: an unreachable daemon falls back to the queue, which reports its own failure
                match steer(home, &session.session_id, text).unwrap_or(Steer::Idle) {
                    Steer::Steered => return Ok(notice),
                    Steer::Idle => {}
                    Steer::Refused(reason) => {
                        notice = format!(
                            "queued: the running turn did not take the note ({reason}), \
                             so it runs when that turn ends\n"
                        )
                    }
                }
            }
            if let Origin::Folder(from) = sender
                && spec.kind == HarnessKind::Codex
            {
                if session.kind.as_deref() != Some("daemon") {
                    return Err(NotSent(anyhow::anyhow!(
                        "a standalone Codex terminal cannot receive notes"
                    )));
                }
                return crate::codex::control::queue(home, &session.session_id, text, from)
                    .map(|()| notice);
            }
            let mut command =
                message_command(session, home, text, spec, operation).map_err(NotSent)?;
            let child = command
                .spawn()
                .with_context(|| format!("delivering to {}", session.session_id))
                .map_err(NotSent)?;
            let out = child
                .wait_with_output()
                .context("waiting for the delivery command")
                .map_err(Unclear)?;
            if !out.status.success() {
                return Err(Unclear(anyhow::anyhow!(
                    "{} refused the note: {}",
                    session.harness,
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
            if spec.kind == HarnessKind::Codex {
                crate::codex::control::deliver(home, &session.session_id)
                    .with_context(|| format!("{} did not take the note", session.session_id))
                    .map_err(Unclear)?;
            }
            Ok(notice)
        }
    }
}

fn message_command(
    session: &crate::fleet::Session,
    home: &Path,
    text: &str,
    spec: &spec::HarnessSpec,
    operation: &spec::Operation,
) -> Result<std::process::Command> {
    use std::process::Stdio;
    if let Some(probe) = &operation.probe {
        probe_harness(spec.kind, probe)?;
    }
    let name = spec.kind.to_string();
    let path = executable(&name, &launch_path())
        .ok_or_else(|| anyhow::anyhow!("{name} not found on the launch PATH"))?;
    // Codex delivery goes to the daemon that owns the thread, the address its resume already
    // uses. Every other harness addresses the session directly and needs no socket.
    let (path, remote) = match spec.kind {
        HarnessKind::Codex => codex_remote(&path, home)?,
        _ => (path, String::new()),
    };
    let mut c = std::process::Command::new(path);
    if !spec.home.env.is_empty() {
        c.env(&spec.home.env, home);
    }
    c.args(spec::args(
        &operation.args,
        &[
            ("remote", remote.as_ref()),
            ("id", session.session_id.as_ref()),
            ("text", text.as_ref()),
        ],
    )?)
    .current_dir(&session.cwd)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    Ok(c)
}

/// Name a session the way its harness's own rename does, as the dashboard's ctrl+n does.
///
/// A Claude background session takes `/rename` in a client opened only for it, so the running
/// session holds the name itself; a Claude session in someone else's terminal gets the
/// `custom-title` record that command writes. Codex names the thread through its daemon, and
/// pi and OpenCode clients cones owns name their conversation through the reporter's extension
/// call. A harness without `operations.rename` keeps no name cones can set and says so.
pub fn rename(
    session: &crate::fleet::Session,
    home: &Path,
    state: &Path,
    name: &str,
) -> Result<()> {
    ensure!(
        !session.is_t3(),
        "T3 Code owns this thread. Use T3 Code for this action."
    );
    let name = name.trim();
    ensure!(!name.is_empty(), "a name is needed");
    ensure!(
        !name.chars().any(char::is_control),
        "a session name must be a single line without control characters"
    );
    let spec = by_name(&session.harness).context("unknown session harness")?;
    ensure!(
        spec.operations.rename,
        "{} keeps no session name cones can set",
        spec.name
    );
    match spec.kind {
        HarnessKind::Claude if spec.session(session.kind.as_deref()).join == spec::Join::Attach => {
            let transcript = session.transcript_path.clone();
            let applied = || {
                transcript
                    .as_deref()
                    .is_some_and(|t| crate::fleet::tail(t, 0).0.as_deref() == Some(name))
            };
            crate::viewer::submit_command(
                join(session, home, false)?,
                &format!("/rename {name}"),
                &spec.input,
                applied,
                std::time::Duration::from_secs(20),
            )
            .with_context(|| format!("renaming {}", session.session_id))
        }
        HarnessKind::Claude => crate::fleet::rename(session, name),
        HarnessKind::Codex => {
            let codex = executable("codex", &launch_path())
                .ok_or_else(|| anyhow::anyhow!("codex not found on the launch PATH"))?;
            // The daemon names stored threads too; starting it is idempotent.
            codex_remote(&codex, home)?;
            crate::codex::control::rename(home, &session.session_id, name)
                .with_context(|| format!("renaming {}", session.session_id))
        }
        _ => reporter_send(
            session,
            state,
            serde_json::json!({"name": name}),
            std::time::Duration::ZERO,
        )
        .map_err(delivery_error),
    }
}

/// How long a harness has to finish a compaction it has started. A compaction is a model call
/// over the whole conversation; Claude Code took 67 seconds over 220k tokens.
const COMPACT_WITHIN: std::time::Duration = std::time::Duration::from_secs(600);

/// Compact a live session's context the way its harness's own `/compact` does, and return once
/// the harness reports the compaction done.
///
/// A Claude background session takes `/compact` in a client opened only for it, as `rename`
/// does, and is done when its transcript records a `compact_boundary`. Codex compacts the
/// thread through its daemon's `thread/compact/start`. A pi or OpenCode client cones owns
/// compacts through the reporter: pi's `compact`, OpenCode's `session.summarize`. A session
/// whose turn is running is refused, since every harness's own command waits for the turn.
pub fn compact(session: &crate::fleet::Session, home: &Path, state: &Path) -> Result<()> {
    ensure!(
        !session.is_t3(),
        "T3 Code owns this thread. Use T3 Code for this action."
    );
    let spec = by_name(&session.harness).context("unknown session harness")?;
    let id = &session.session_id;
    ensure!(
        spec.operations.compact,
        "{} has no compaction cones can start",
        spec.name
    );
    ensure!(
        !matches!(session.state.as_str(), "working" | "active" | "shell"),
        "{id} is working; compact it once its turn ends, which `cones wait {id}` reports"
    );
    match spec.kind {
        HarnessKind::Claude if spec.session(session.kind.as_deref()).join == spec::Join::Attach => {
            let transcript = session
                .transcript_path
                .clone()
                .context("this Claude session reports no transcript to see the compaction in")?;
            crate::viewer::submit_command(
                join(session, home, false)?,
                "/compact",
                &spec.input,
                crate::fleet::compaction_after(&transcript),
                COMPACT_WITHIN,
            )
            .with_context(|| format!("compacting {id}"))
        }
        HarnessKind::Claude => bail!(
            "{} session {id} runs in a terminal cones cannot join, so only its own /compact \
             can compact it",
            spec.name
        ),
        HarnessKind::Codex => {
            let codex = executable("codex", &launch_path())
                .ok_or_else(|| anyhow::anyhow!("codex not found on the launch PATH"))?;
            codex_remote(&codex, home)?;
            crate::codex::control::compact(home, id, COMPACT_WITHIN)
                .with_context(|| format!("compacting {id}"))
        }
        _ => reporter_send(
            session,
            state,
            serde_json::json!({"compact": true}),
            COMPACT_WITHIN,
        )
        .map_err(delivery_error)
        .with_context(|| format!("compacting {id}")),
    }
}

/// Interrupt an OpenCode session's turn through its own client, leaving its conversation
/// intact, and say whether the client took it. A client whose cones reporter never answers,
/// one started with its plugins disabled, has no turn cones can interrupt: `false`, and
/// closing it is all that is left. A reporter that answers with OpenCode's refusal is an error.
pub fn interrupt_opencode(session: &crate::fleet::Session, state: &Path) -> Result<bool> {
    ensure!(session.harness == "opencode", "not an OpenCode session");
    match reporter_send(
        session,
        state,
        serde_json::json!({"interrupt": true}),
        std::time::Duration::from_secs(10),
    )
    .map_err(delivery_error)
    {
        Ok(()) => Ok(true),
        Err(e) if e.is::<Unanswered>() => Ok(false),
        Err(e) => Err(e),
    }
}

/// A note no cones reporter took: the client has none, or never loaded it.
#[derive(Debug)]
struct Unanswered(String);

impl std::fmt::Display for Unanswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unanswered {}

/// Ask the conversation `entry` names one question in a fork of it, and return the answer, or
/// `None` when `timeout` passed first. The original conversation is never written to.
///
/// The fork is the harness's own, run headless under its own read-only setting: Claude's plan
/// mode, Codex's read-only sandbox, pi's read-only tools and OpenCode's plan agent. cones adds
/// no permission flag of its own and never the owner's skip-permissions one. None of it is
/// kept: Claude and Codex save nothing, pi saves into a directory cones removes, and OpenCode's
/// fork is deleted by the id its own events report.
///
/// A Claude fork runs on the conversation's own model and effort, because the prompt cache is
/// kept per model and, on Bedrock, per effort: on another one the fork reads the whole context
/// uncached. The configured defaults fill in what the conversation does not name, and `model`
/// overrides both.
pub fn btw(
    entry: &crate::history::Entry,
    policy: &Policy,
    question: &str,
    model: Option<&str>,
    timeout: Option<std::time::Duration>,
) -> Result<Option<String>> {
    crate::t3::refuse(&entry.key.session_id)?;
    ensure!(!question.trim().is_empty(), "a question is needed");
    let mut entry = entry.clone();
    if entry.key.harness == "opencode" {
        entry.transcript = crate::opencode::session_database(
            &entry.key.home,
            &entry.key.session_id,
            &entry.cwd,
            (!entry.transcript.as_os_str().is_empty()).then_some(entry.transcript.as_path()),
        )?;
    }
    ensure!(entry.cwd.is_dir(), "the session folder no longer exists");
    ensure!(
        entry.transcript.is_file(),
        "the conversation's transcript no longer exists"
    );
    ensure!(
        !entry.archived,
        "resume an archived session before asking it anything"
    );
    let spec = by_name(&entry.key.harness).context("unknown harness")?;
    let kind = spec.kind;
    let operation = spec.operations.btw.as_ref().with_context(|| {
        format!(
            "{} has no verified read-only fork that keeps nothing, so it cannot be asked a side \
             question",
            spec.name
        )
    })?;
    if let Some(probe) = &operation.probe {
        probe_harness(kind, probe)?;
    }
    let scratch = tempfile::Builder::new().prefix("cones-btw-").tempdir()?;
    let answer = scratch.path().join("answer");
    let (own_model, own_effort) = match kind {
        HarnessKind::Claude => claude_settings(&entry.transcript)?,
        _ => (None, None),
    };
    let model = model
        .or(own_model.as_deref())
        .or_else(|| policy.model_for(kind));
    let effort = own_effort.as_deref().or_else(|| policy.effort_for(kind));
    let mut flags = Vec::new();
    if let Some(launch) = &spec.launch {
        for (flag, value) in [
            (&launch.model, model),
            (&launch.provider, policy.provider_for(kind)),
            (&launch.effort, effort),
        ] {
            if let (Some(flag), Some(value)) = (flag, value) {
                flags.extend([flag.clone(), value.to_owned()]);
            }
        }
    }
    let path = executable(&spec.name, &launch_path())
        .with_context(|| format!("{} not found", spec.name))?;
    if kind == HarnessKind::Opencode && opencode_standalone(&path) {
        flags.push(OPENCODE_STANDALONE.to_owned());
    }
    let mut command = std::process::Command::new(path);
    command
        .args(spec::args(
            &with_flags(&operation.args, &flags),
            &[
                ("id", entry.key.session_id.as_ref()),
                ("transcript", entry.transcript.as_os_str()),
                ("text", question.as_ref()),
                ("scratch", scratch.path().as_os_str()),
                ("answer", answer.as_os_str()),
            ],
        )?)
        .current_dir(&entry.cwd);
    spec.home.set_command_home(&mut command, &entry.key.home);
    if kind == HarnessKind::Opencode {
        crate::opencode::require_session(&entry.transcript, &entry.key.session_id)?;
        command.env("OPENCODE_DB", &entry.transcript);
    }
    if let Some(launch) = &spec.launch {
        provider_env(
            &mut command,
            launch,
            policy.bedrock,
            policy.aws_profile.as_deref(),
            policy.aws_region.as_deref(),
        );
    }
    folder_env(&mut command);
    drop_host_identity(&mut command);
    let (out, finished) =
        bounded(command, timeout).with_context(|| format!("asking {}", spec.name))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let said = || {
        let stderr = String::from_utf8_lossy(&out.stderr);
        match stderr.trim().lines().last() {
            Some(line) => line.to_owned(),
            None => format!("it exited {}", out.status),
        }
    };
    if kind == HarnessKind::Opencode {
        // Deleted first, whatever came back: an answer cones failed to read is still a fork.
        crate::opencode::delete_fork(&entry, &stdout)?;
    }
    if !finished {
        return Ok(None);
    }
    let text = match kind {
        HarnessKind::Claude => {
            let report: Value = serde_json::from_str(stdout.trim())
                .with_context(|| format!("claude reported no answer: {}", said()))?;
            let result = report["result"].as_str().unwrap_or_default().to_owned();
            ensure!(
                report["is_error"] != true && out.status.success(),
                "claude could not answer: {}",
                if result.is_empty() { said() } else { result }
            );
            result
        }
        HarnessKind::Codex => {
            ensure!(out.status.success(), "codex could not answer: {}", said());
            std::fs::read_to_string(&answer).context("codex wrote no answer")?
        }
        HarnessKind::Opencode => {
            ensure!(
                out.status.success(),
                "opencode could not answer: {}",
                said()
            );
            crate::opencode::answer(&stdout)?
        }
        _ => {
            ensure!(
                out.status.success(),
                "{} could not answer: {}",
                spec.name,
                said()
            );
            stdout.into_owned()
        }
    };
    let text = text.trim();
    ensure!(!text.is_empty(), "{} answered with nothing", spec.name);
    Ok(Some(text.to_owned()))
}

/// The model and effort a Claude conversation's last answer ran on, as its transcript records
/// them. Only a `claude-` name is taken: Claude Code accepts it on the Anthropic API and on
/// Bedrock alike, while a provider's own id, which older versions recorded, fails on the other.
fn claude_settings(transcript: &Path) -> Result<(Option<String>, Option<String>)> {
    use std::io::BufRead;
    let mut last = Value::Null;
    for line in std::io::BufReader::new(std::fs::File::open(transcript)?).split(b'\n') {
        // A live session may be part way through writing its last line.
        let Ok(event) = serde_json::from_slice::<Value>(&line?) else {
            continue;
        };
        if event["type"] == "assistant"
            && event["isSidechain"] != true
            && event["message"]["model"] != "<synthetic>"
        {
            last = event;
        }
    }
    Ok((
        last["message"]["model"]
            .as_str()
            .filter(|model| model.starts_with("claude-"))
            .map(str::to_owned),
        last["effort"].as_str().map(str::to_owned),
    ))
}

/// Run `command` to its end, or until `timeout`, and say which. Past the timeout its process
/// group is ended, so a harness's own children go with it, and what it printed is kept.
fn bounded(
    mut command: std::process::Command,
    timeout: Option<std::time::Duration>,
) -> Result<(std::process::Output, bool)> {
    use std::{io::Read, os::unix::process::CommandExt, process::Stdio};
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let drain = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    };
    let stdout = drain(Box::new(child.stdout.take().expect("piped")));
    let stderr = drain(Box::new(child.stderr.take().expect("piped")));
    let deadline = timeout.map(|t| std::time::Instant::now() + t);
    let (status, finished) = loop {
        if let Some(status) = child.try_wait()? {
            break (status, true);
        }
        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            let group = -(child.id() as i32);
            unsafe { libc::kill(group, libc::SIGTERM) };
            let grace = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while child.try_wait()?.is_none() && std::time::Instant::now() < grace {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            unsafe { libc::kill(group, libc::SIGKILL) };
            break (child.wait()?, false);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    // A child the harness left behind would hold the pipes open; the run is over.
    if finished {
        unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) };
    }
    let output = std::process::Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    };
    Ok((output, finished))
}

/// Hand one note to the reporter cones loaded into a pi or OpenCode client it owns, which
/// submits it through the harness's own extension API as a user message, queued behind a
/// running turn. The note goes to the conversation the client shows, since a `client_pid` row
/// is its process. The reporter answers every note, so a client that never loaded it, or that
/// shows no conversation, is an error here and not a note left lying in a directory.
fn reporter_send(
    session: &crate::fleet::Session,
    state: &Path,
    body: Value,
    answer_within: std::time::Duration,
) -> Result<(), Delivery> {
    use std::time::{Duration, Instant};
    let (name, id) = (&session.harness, &session.session_id);
    let note = reporter_post(session, state, &body).map_err(NotSent)?;
    let what = if body["interrupt"] == true {
        "the interrupt"
    } else {
        "the note"
    };
    let reply = note.with_extension("done");
    // The reporter looks four times a second and takes a note by deleting it. It answers once
    // the harness's call returns, which for a compaction is once the compaction is done.
    let started = Instant::now();
    // A debug build takes a shorter pickup from `CONES_TEST_PICKUP_MS`, for a test whose
    // client never loaded the reporter.
    let pickup = std::env::var("CONES_TEST_PICKUP_MS")
        .ok()
        .filter(|_| cfg!(debug_assertions))
        .and_then(|ms| ms.parse().ok())
        .map_or(Duration::from_secs(5), Duration::from_millis);
    let answer: Value = loop {
        if let Ok(bytes) = std::fs::read(&reply) {
            let _ = std::fs::remove_file(&reply);
            break serde_json::from_slice(&bytes)
                .context("reading the reporter reply")
                .map_err(Unclear)?;
        }
        if started.elapsed() >= pickup && note.exists() {
            // Withdrawn, so a reporter that wakes later cannot deliver a note reported as lost.
            if std::fs::remove_file(&note).is_ok() {
                return Err(NotSent(Unanswered(format!(
                    "the cones reporter in {name} session {id} is not answering, so the note was withdrawn"
                ))
                .into()));
            }
        }
        if started.elapsed() >= pickup + answer_within {
            return Err(Unclear(anyhow::anyhow!(
                "the cones reporter in {name} session {id} took the note and did not confirm it \
                 within {}s",
                (pickup + answer_within).as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if let Some(error) = answer["error"].as_str() {
        return Err(Unclear(anyhow::anyhow!("{name} refused {what}: {error}")));
    }
    if !answer.is_object() || !answer["error"].is_null() {
        return Err(Unclear(anyhow::anyhow!("invalid reply from {name}")));
    }
    Ok(())
}

fn reporter_post(session: &crate::fleet::Session, state: &Path, body: &Value) -> Result<PathBuf> {
    let (name, id) = (&session.harness, &session.session_id);
    let records = crate::terminal_host::records(state);
    let record = records
        .iter()
        .find(|r| {
            r.matches_session(id, Some(session))
                && (body["session"].is_null()
                    || (r.session.harness == *name
                        && r.session.native() == session.native()
                        && r.session.pid == session.pid))
        })
        .with_context(|| {
            format!(
                "{name} session {id} runs in a terminal cones does not own, so it has no cones \
                 reporter to take a note"
            )
        })?;
    let inbox = record
        .notes
        .as_ref()
        .filter(|p| p.is_dir())
        .ok_or_else(|| {
            Unanswered(format!(
                "the cones terminal running {id} was started without a note inbox; restart it"
            ))
        })?;
    let note = inbox.join(format!("{}.json", uuid::Uuid::new_v4()));
    let pending = note.with_extension("tmp");
    std::fs::write(&pending, body.to_string())?;
    std::fs::rename(&pending, &note)?;
    Ok(note)
}

/// Claude Code heads everything its inbox receives "Another Claude session sent a message",
/// whoever sent it. Its own envelope names the sender instead, and the session shows that
/// name: `@codex-01a1621a`, or `@cones` for a sender cones could not place. A body that would
/// close the envelope early goes unwrapped for plain send. Folder notes require attribution.
pub(crate) fn envelope(text: &str, sender: Origin) -> Result<String> {
    const TAG: &str = "cross-session-message";
    if text.contains(&format!("</{TAG}")) {
        ensure!(
            matches!(sender, Origin::Plain(_)),
            "message contains Claude's closing envelope tag"
        );
        return Ok(text.to_owned());
    }
    let (from, name) = match sender {
        Origin::Folder(Sender::User) => ("cones:user".into(), "user".into()),
        Origin::Folder(Sender::Other(name)) => ("cones:other".into(), name.clone()),
        Origin::Folder(Sender::Agent {
            number,
            harness,
            session_id,
        }) => (
            format!("cones:{harness}/{session_id}"),
            format!("agent {number}"),
        ),
        Origin::Plain(Some(s)) => (
            format!("cones:{}/{}", s.harness, s.session_id),
            format!(
                "{} {}",
                s.harness,
                s.session_id.chars().take(8).collect::<String>()
            ),
        ),
        Origin::Plain(None) => ("cones".to_owned(), "cones".to_owned()),
    };
    // Claude reads the attributes back only from these characters.
    let from: String = from
        .chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '%' | ':' | '_' | '/' | '.' | '-' => c,
            _ => '-',
        })
        .collect();
    let name = name.replace(['"', '<', '>', '\n', '\r'], "");
    Ok(format!(
        "<{TAG} from=\"{from}\" from-name=\"{name}\">\n{text}\n</{TAG}>"
    ))
}

/// Prepare one note for a Claude Code session's cross-session inbox, framed as its own
/// SendMessage frames it: the auth line with the token the session keeps beside its registry
/// record, then one user message. The session applies its own inbound policy; a sender that
/// attests no permission mode is held for approval in a session that bypasses prompts.
fn open_peer_inbox(
    session: &crate::fleet::Session,
    home: &Path,
    text: &str,
    protocols: &[u64],
) -> Result<(std::os::unix::net::UnixStream, String)> {
    use std::os::unix::fs::FileTypeExt;
    let pid = session.pid.with_context(|| {
        format!(
            "{} has no running process to read a note; `cones resume` reopens it",
            session.session_id
        )
    })?;
    let registry = home.join("sessions");
    let record: Value = serde_json::from_slice(
        &std::fs::read(registry.join(format!("{pid}.json")))
            .with_context(|| format!("this Claude session has no registry record for pid {pid}"))?,
    )?;
    ensure!(
        record["sessionId"] == session.native(),
        "Claude session {} no longer owns pid {pid}",
        session.session_id
    );
    let version = record["version"].as_str().unwrap_or("unknown");
    let socket = record["messagingSocketPath"]
        .as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| {
            format!("this Claude Code session ({version}) publishes no cross-session inbox")
        })?;
    let protocol = record["peerProtocol"].as_u64();
    ensure!(
        protocol.is_some_and(|p| protocols.contains(&p)),
        "this Claude Code session ({version}) speaks peer protocol {}, and cones speaks {protocols:?}",
        protocol.map_or("none".to_owned(), |p| p.to_string())
    );
    let key = registry.join(format!("{pid}.{:x}.key", Sha256::digest(socket.as_bytes())));
    let key: Value = serde_json::from_slice(
        &std::fs::read(&key).context("this Claude Code session published no inbox key")?,
    )?;
    let token = key["peerToken"]
        .as_str()
        .context("the inbox key has no peerToken")?;
    ensure!(
        std::fs::symlink_metadata(socket)?.file_type().is_socket(),
        "{socket} is not a socket"
    );
    let frames = format!(
        "{}\n{}\n",
        serde_json::json!({"type": "auth", "token": token}),
        serde_json::json!({
            "msgV": 1,
            "msg_id": uuid::Uuid::new_v4().to_string(),
            "type": "user",
            "message": {"role": "user", "content": text},
            "priority": "next",
        }),
    );
    // Claude drops a connection whose line passes 1 MiB, silently.
    ensure!(
        frames.len() < 1 << 20,
        "the note is over Claude's 1 MiB line limit"
    );
    let stream = std::os::unix::net::UnixStream::connect(socket)
        .with_context(|| format!("connecting to {socket}"))?;
    stream.set_write_timeout(Some(std::time::Duration::from_secs(5)))?;
    Ok((stream, frames))
}

/// Why a session in its own terminal cannot be opened here, and what its harness's definition
/// says can be done instead: a conversation cones reads can be shown, and resumed once it ends.
pub fn own_terminal(harness: &str) -> String {
    let refusal = format!("{harness} runs in its own terminal and cannot be joined from here");
    match by_name(harness) {
        Some(spec) if spec.transcript.available && spec.operations.resume.is_some() => {
            format!("{refusal} · read it with `cones show`, resume it from history once it ends")
        }
        Some(spec) if spec.transcript.available => format!("{refusal} · read it with `cones show`"),
        _ => format!("{refusal} · it keeps no conversation cones can read, so use that terminal"),
    }
}

/// One native join contract for Enter and hover. Hover is forbidden from launching a session.
pub fn join(
    session: &crate::fleet::Session,
    home: &Path,
    speculative: bool,
) -> Result<std::process::Command> {
    ensure!(
        !session.is_t3(),
        "T3 Code owns this thread. Use T3 Code for this action."
    );
    let spec = by_name(&session.harness).context("unknown session harness")?;
    let mut command = match spec.session(session.kind.as_deref()).join {
        spec::Join::Unavailable => bail!(own_terminal(&spec.name)),
        spec::Join::Attach => Claude
            .attach(&session.session_id, &session.cwd)
            .map(|mut c| {
                spec.home.set_command_home(&mut c, home);
                c
            }),
        spec::Join::CodexRemote => {
            check_operation(spec, &spec.operations.attach, "attach")?;
            codex_client(
                home,
                &session.session_id,
                &session.cwd,
                &spec.commands.attach,
                speculative,
            )
        }
    }?;
    drop_host_identity(&mut command);
    Ok(command)
}

pub fn can_peek(session: &crate::fleet::Session, home: &Path) -> bool {
    let Some(spec) = by_name(&session.harness) else {
        return false;
    };
    if !spec.permits_peek(session) {
        return false;
    }
    match spec.viewer.peek {
        // A settled background session has no process; joining it wakes one, so resting on
        // the row opens it the way enter would.
        spec::Peek::Join => true,
        spec::Peek::ExistingDaemon => crate::codex::daemon_pid(home).is_some(),
        spec::Peek::Unavailable => false,
    }
}

/// Historical resume always carries the entry's canonical native home.
pub fn resume_history(
    entry: &crate::history::Entry,
    policy: &Policy,
) -> Result<std::process::Command> {
    crate::t3::refuse(&entry.key.session_id)?;
    ensure!(
        entry.cwd.is_dir(),
        "session directory no longer exists: {}",
        entry.cwd.display()
    );
    ensure!(
        entry.transcript.is_file(),
        "session transcript no longer exists; reload history"
    );
    let spec = by_name(&entry.key.harness).context("unknown history harness")?;
    let flags = &start_flags(spec.kind, policy);
    let mut command = match spec.commands.resume_handler {
        spec::Resume::BackgroundThenAttach => {
            let mut flags = flags.clone();
            // A conversation started from a phone stays reachable from it.
            if crate::fleet::from_remote_control(&entry.transcript, &entry.key.session_id) {
                let title = entry.title.as_deref().and_then(crate::fleet::headline);
                flags.push(title.map_or_else(
                    || "--remote-control".into(),
                    |t| format!("--remote-control={t}"),
                ));
            }
            claude_resume(&entry.key.home, &entry.key.session_id, &entry.cwd, &flags)?
        }
        spec::Resume::CodexRemote => {
            codex_resume(&entry.key.home, &entry.key.session_id, &entry.cwd)?
        }
        spec::Resume::Transcript => {
            check_operation(spec, &spec.operations.resume, "resume")?;
            let path = executable(&spec.name, &launch_path())
                .with_context(|| format!("{} not found", spec.name))?;
            let mut c = std::process::Command::new(path);
            c.args(spec::args(
                &with_flags(&spec.commands.resume, flags),
                &[("transcript", entry.transcript.as_os_str())],
            )?)
            .current_dir(&entry.cwd);
            c
        }
        spec::Resume::SessionId => {
            check_operation(spec, &spec.operations.resume, "resume")?;
            let path = executable(&spec.name, &launch_path())
                .with_context(|| format!("{} not found", spec.name))?;
            let mut c = std::process::Command::new(&path);
            if spec.kind == HarnessKind::Opencode && opencode_standalone(&path) {
                c.arg(OPENCODE_STANDALONE);
            }
            c.args(spec::args(
                &with_flags(&spec.commands.resume, flags),
                &[("id", entry.key.session_id.as_ref())],
            )?)
            .current_dir(&entry.cwd);
            if spec.kind == HarnessKind::Opencode {
                crate::opencode::require_session(&entry.transcript, &entry.key.session_id)?;
                c.env("OPENCODE_DB", &entry.transcript)
                    .env(crate::opencode::reporting::ENABLE, "1");
            }
            c
        }
    };
    spec.home.set_command_home(&mut command, &entry.key.home);
    if spec.kind == HarnessKind::Pi {
        command.env(crate::pi::reporting::ENABLE, "1");
    }
    folder_env(&mut command);
    drop_host_identity(&mut command);
    if entry.archived && spec.commands.resume_handler != spec::Resume::SessionId {
        check_operation(spec, &spec.operations.unarchive, "unarchive")?;
        ensure!(
            !spec.commands.unarchive.is_empty(),
            "this harness cannot unarchive a session"
        );
        command = then_exec(
            spec::args(
                &spec.commands.unarchive,
                &[("id", entry.key.session_id.as_ref())],
            )?,
            command,
        );
    }
    Ok(command)
}

pub fn check_operation(
    spec: &spec::HarnessSpec,
    operation: &Option<spec::Operation>,
    name: &str,
) -> Result<()> {
    let operation = operation
        .as_ref()
        .with_context(|| format!("{} has no {name} operation", spec.name))?;
    if let Some(probe) = &operation.probe {
        probe_harness(spec.kind, probe)?;
    }
    Ok(())
}

/// Sequence two invocations of one native program. Values are positional shell arguments.
pub(crate) fn then_exec(
    before: Vec<OsString>,
    after: std::process::Command,
) -> std::process::Command {
    let first = before.len();
    let second = after.get_args().len();
    let refs = |from: usize, len: usize| {
        (from..from + len)
            .map(|i| format!("\"${{{i}}}\""))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut c = std::process::Command::new("/bin/sh");
    c.arg("-c")
        .arg(format!(
            "\"$0\" {} >/dev/null && exec \"$0\" {}",
            refs(1, first),
            refs(first + 1, second)
        ))
        .arg(after.get_program())
        .args(before)
        .args(after.get_args());
    if let Some(cwd) = after.get_current_dir() {
        c.current_dir(cwd);
    }
    for (name, value) in after.get_envs() {
        if let Some(value) = value {
            c.env(name, value);
        } else {
            c.env_remove(name);
        }
    }
    c
}

/// Bound the launcher's reply only. A daemon can inherit its output descriptors,
/// so use files and wait for the launcher itself, never for EOF from its children.
pub(crate) fn launch_output(command: &mut std::process::Command) -> Result<std::process::Output> {
    let stdout = tempfile::NamedTempFile::new()?;
    let stderr = tempfile::NamedTempFile::new()?;
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(stdout.reopen()?)
        .stderr(stderr.reopen()?)
        .spawn()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(std::process::Output {
                status,
                stdout: std::fs::read(stdout.path())?,
                stderr: std::fs::read(stderr.path())?,
            });
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("launcher did not answer within 30s; the session may have started");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Start the daemon idempotently and read its `socketPath` response.
pub(crate) fn codex_remote(codex: &Path, home: &Path) -> Result<(PathBuf, String)> {
    // Reuse reported addresses only while their sockets accept connections.
    type Addresses = BTreeMap<(PathBuf, PathBuf), String>;
    static ADDRESSES: std::sync::Mutex<Addresses> = std::sync::Mutex::new(BTreeMap::new());
    let key = (codex.to_owned(), home.to_owned());
    let cached = ADDRESSES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned();
    if let Some(remote) = cached
        && let Some(socket) = remote.strip_prefix("unix://")
        && std::os::unix::net::UnixStream::connect(socket).is_ok()
    {
        return Ok((codex.to_owned(), remote));
    }
    let out = launch_output(
        std::process::Command::new(codex)
            .env(&spec(HarnessKind::Codex).home.env, home)
            .args(["app-server", "daemon", "start"]),
    )
    .map_err(|e| anyhow::anyhow!("codex app-server daemon start: {e}"))?;
    let sock = socket_path(&String::from_utf8_lossy(&out.stdout)).ok_or_else(|| {
        anyhow::anyhow!(
            "codex app-server daemon start gave no socketPath: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )
    })?;
    let remote = format!("unix://{sock}");
    ADDRESSES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, remote.clone());
    Ok((codex.to_owned(), remote))
}

pub fn socket_path(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .find_map(|v| v["socketPath"].as_str().map(str::to_owned))
}

pub fn executable(name: &str, path: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path).map(|d| d.join(name)).find(|p| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

/// Fixed harness PATH, independent of the shell. Tests must install fakes under a
/// temporary HOME; prepending the caller's PATH does not override this lookup.
pub fn launch_path() -> String {
    let home = dirs::home_dir().unwrap_or_default();
    [
        home.join(".local/bin"),
        home.join(".cargo/bin"),
        home.join(".opencode/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/home/linuxbrew/.linuxbrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"),
        PathBuf::from("/usr/sbin"),
        PathBuf::from("/sbin"),
    ]
    .iter()
    .map(|p| p.to_string_lossy())
    .collect::<Vec<_>>()
    .join(":")
}

/// Embedded coordinator plugin, loaded only for the session that starts it. The skill is prose
/// and nothing else: the plumbing it used to ship as shell and Python is `cones coordinator`.
pub const COORDINATOR_SKILL: &str = "start-coordinator";
const COORDINATOR_FILES: [(&str, &str); 3] = [
    (
        ".claude-plugin/plugin.json",
        include_str!("../assets/coordinator/.claude-plugin/plugin.json"),
    ),
    (
        "skills/start-coordinator/SKILL.md",
        include_str!("../assets/coordinator/skills/start-coordinator/SKILL.md"),
    ),
    (
        "skills/cones/SKILL.md",
        include_str!("../assets/coordinator/skills/cones/SKILL.md"),
    ),
];

/// The bundled skills by name, in the order the plugin lists them. Nothing loads a skill into a
/// session that is already running, so an agent already holding a task reads the prose from
/// stdout instead: `cones skill cones`.
pub fn skills() -> impl Iterator<Item = (&'static str, &'static str)> {
    COORDINATOR_FILES.into_iter().filter_map(|(rel, text)| {
        Some((
            rel.strip_prefix("skills/")?.strip_suffix("/SKILL.md")?,
            text,
        ))
    })
}

/// Install the `cones` skill where Claude Code and the harnesses that read `~/.agents/skills`
/// find it, so a session learns cones without being told. The state copy records what was
/// installed: a file still equal to it is cones' to upgrade, and one edited or deleted since is
/// the user's choice. A skill already present before the first install is left alone.
pub fn install_skill(state: &Path, claude: &Path, home: &Path) -> Result<()> {
    let (_, text) = skills().find(|(name, _)| *name == "cones").unwrap();
    let record = state.join("skill/cones/SKILL.md");
    let installed = std::fs::read_to_string(&record).ok();
    if installed.as_deref() == Some(text) {
        return Ok(());
    }
    for dir in [claude.join("skills"), home.join(".agents/skills")] {
        let path = dir.join("cones/SKILL.md");
        let current = std::fs::read_to_string(&path).ok();
        let ours = match (&installed, &current) {
            (None, None) => true,
            (Some(installed), Some(current)) => installed == current,
            _ => false,
        };
        if ours {
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(&path, text)?;
        }
    }
    std::fs::create_dir_all(record.parent().unwrap())?;
    std::fs::write(&record, text)?;
    Ok(())
}

/// The folder's live coordinator record, including one claimed outside cones.
pub fn coordinator_status(state: &Path, dir: &Path) -> Option<Value> {
    crate::coordinator::status(state, dir)
}

/// Rewrite the embedded plugin on each start so upgrades include the current skill.
pub fn coordinator_plugin(state: &Path) -> Result<PathBuf> {
    let plugin = state.join("coordinator/plugin");
    // An upgrade that drops a file must take it away as well: a coordinator loading a plugin
    // directory left with yesterday's helpers would follow instructions this build no longer has.
    let _ = std::fs::remove_dir_all(plugin.join("skills").join(COORDINATOR_SKILL).join("bin"));
    for (rel, text) in COORDINATOR_FILES {
        let path = plugin.join(rel);
        std::fs::create_dir_all(path.parent().unwrap())?;
        // A coordinator may be reading the skill while another folder starts one.
        let temporary = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        std::fs::write(temporary.path(), text)?;
        temporary.persist(&path)?;
    }
    Ok(plugin)
}

/// The skill itself prevents duplicate coordinators for a folder.
pub fn coordinator(dir: &Path, state: &Path, policy: &Policy) -> Result<std::process::Command> {
    let plugin = coordinator_plugin(state)?;
    let path =
        executable("claude", &launch_path()).ok_or_else(|| anyhow::anyhow!("claude not found"))?;
    let mut cmd = std::process::Command::new(path);
    cmd.arg("--bg")
        .args(skip_permissions(HarnessKind::Claude, policy))
        .arg("--plugin-dir")
        .arg(plugin)
        .arg(format!("/cones:{COORDINATOR_SKILL}"))
        .current_dir(dir);
    Ok(cmd)
}

pub fn environment(job: &ResolvedJob) -> Result<BTreeMap<String, String>> {
    let mut env = BTreeMap::new();
    env.insert(
        "HOME".into(),
        dirs::home_dir()
            .ok_or_else(|| anyhow::anyhow!("missing home directory"))?
            .to_string_lossy()
            .into(),
    );
    env.insert("PATH".into(), launch_path());
    env.insert("LANG".into(), "en_US.UTF-8".into());
    if let Ok(user) = std::env::var("USER") {
        env.insert("USER".into(), user);
    }
    if let Ok(tmp) = std::env::var("TMPDIR") {
        env.insert("TMPDIR".into(), tmp);
    }
    for key in &job.env {
        env.insert(
            key.clone(),
            std::env::var(key).map_err(|_| {
                anyhow::anyhow!(
                    "job {} requires environment variable {key}; export it before install/run",
                    job.name
                )
            })?,
        );
    }
    if job.bedrock == Some(true)
        && let Some(switch) = spec(job.harness).bedrock_switch()
    {
        env.insert(switch.into(), "1".into());
    }
    // A configured profile or region is this job's AWS, whichever harness runs it. A run
    // starts from a cleared environment, so inherit the credentials themselves first and
    // let the validated values override them.
    if job.aws_profile.is_some() || job.aws_region.is_some() {
        env.extend(std::env::vars().filter(|(k, _)| k.starts_with("AWS_")));
        for (key, set) in [
            ("AWS_PROFILE", &job.aws_profile),
            ("AWS_REGION", &job.aws_region),
        ] {
            if let Some(v) = set {
                env.insert(key.into(), v.clone());
            }
        }
    }
    env.insert("CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN".into(), "1".into());
    Ok(env)
}

impl Harness for Claude {
    fn compile(&self, job: &ResolvedJob) -> Result<Invocation> {
        ensure!(
            job.harness == HarnessKind::Claude,
            "Claude adapter requires a Claude job"
        );
        // A job is a scheduled launch of the same agent the owner runs by hand: its own
        // settings, its own MCP servers, no prompts to answer and no second permission
        // engine here. timeout_min is the only limit cones puts on the run.
        //
        // It runs as a background session rather than a headless print, so the run is the
        // agent: the dashboard peeks it in a native viewer while it works and enter joins
        // the conversation to steer it, exactly as it does for a session the owner started.
        let mut args: Vec<String> = [
            "--bg",
            "--dangerously-skip-permissions",
            "--name",
            &job.name,
        ]
        .into_iter()
        .map(String::from)
        .collect();
        if let Some(model) = &job.model {
            args.extend(["--model".into(), model.clone()]);
        }
        if let Some(effort) = &job.effort {
            args.extend(["--effort".into(), effort.clone()]);
        }
        args.extend(["--".into(), job.prompt.clone()]);
        // Resolve from the same PATH that launchd will use. Never rely on a shell alias.
        let env = environment(job)?;
        let program = executable("claude", &env["PATH"])
            .ok_or_else(|| anyhow::anyhow!("claude is missing from the scheduler PATH"))?;
        Ok(Invocation {
            program,
            args,
            env,
            cwd: job.cwd.clone(),
            timeout_s: job.timeout_min * 60.0,
            harness: Some(HarnessKind::Claude),
            state: None,
            provider: None,
        })
    }
    fn resume(
        &self,
        session_id: &str,
        cwd: &Path,
        policy: &Policy,
    ) -> Result<std::process::Command> {
        claude_resume(
            &crate::fleet::claude_dir()?,
            session_id,
            cwd,
            &start_flags(HarnessKind::Claude, policy),
        )
    }
    fn attach(&self, session_id: &str, cwd: &Path) -> Result<std::process::Command> {
        uuid::Uuid::parse_str(session_id)?;
        // Claude cannot wake a session whose folder is gone, and reports it as an untrusted one.
        ensure!(
            cwd.is_dir(),
            "session directory no longer exists: {}",
            cwd.display()
        );
        let definition = spec(HarnessKind::Claude);
        check_operation(definition, &definition.operations.attach, "attach")?;
        let path = executable("claude", &launch_path())
            .ok_or_else(|| anyhow::anyhow!("claude not found"))?;
        let mut cmd = std::process::Command::new(path);
        // `claude attach` takes the short id, the first block of the UUID.
        cmd.args(spec::args(
            &spec(HarnessKind::Claude).commands.attach,
            &[
                ("id", session_id.as_ref()),
                ("short_id", session_id[..8].as_ref()),
            ],
        )?)
        .current_dir(cwd);
        Ok(cmd)
    }
    fn transcript(&self, session_id: &str, cwd: &Path) -> Result<PathBuf> {
        let home = dirs::home_dir()
            .context("missing home directory")?
            .join(".claude");
        claude_transcript(&home, session_id, cwd)
    }
}

/// A Codex job is a thread in the app-server daemon, started by a remote client the way
/// `cones launch` starts one. The client only submits the first turn; the daemon runs the
/// agent, in its own environment, and the worker watches the state the daemon's rollout
/// reports.
pub struct Codex;

impl Harness for Codex {
    fn compile(&self, job: &ResolvedJob) -> Result<Invocation> {
        ensure!(
            job.harness == HarnessKind::Codex,
            "Codex adapter requires a Codex job"
        );
        // Unattended means no approval prompt. Codex's one flag for that also lifts its
        // sandbox, so the job has to ask for it rather than get it by default.
        ensure!(
            job.codex_full_access,
            "job {}: a Codex job needs codex_full_access: true. Codex runs unattended only \
             with --dangerously-bypass-approvals-and-sandbox, which also lifts its sandbox; \
             without it the run would wait on approvals nobody answers",
            job.name
        );
        let policy = Policy {
            codex_model: job.model.clone(),
            codex_skip_permissions: Some(true),
            ..Policy::default()
        };
        let args = session_args(HarnessKind::Codex, None, &job.prompt, &policy)?
            .into_iter()
            .map(|a| {
                a.into_string()
                    .map_err(|_| anyhow::anyhow!("non-UTF-8 argument"))
            })
            .collect::<Result<Vec<_>>>()?;
        let env = environment(job)?;
        let program = executable("codex", &env["PATH"])
            .ok_or_else(|| anyhow::anyhow!("codex is missing from the scheduler PATH"))?;
        Ok(Invocation {
            program,
            args,
            env,
            cwd: job.cwd.clone(),
            timeout_s: job.timeout_min * 60.0,
            harness: Some(HarnessKind::Codex),
            state: None,
            provider: job.provider.clone(),
        })
    }
    fn resume(
        &self,
        session_id: &str,
        cwd: &Path,
        _policy: &Policy,
    ) -> Result<std::process::Command> {
        codex_resume(
            &crate::codex::home(&crate::fleet::claude_dir()?),
            session_id,
            cwd,
        )
    }
    fn attach(&self, session_id: &str, cwd: &Path) -> Result<std::process::Command> {
        codex_client(
            &crate::codex::home(&crate::fleet::claude_dir()?),
            session_id,
            cwd,
            &spec(HarnessKind::Codex).commands.attach,
            true,
        )
    }
    fn transcript(&self, session_id: &str, _cwd: &Path) -> Result<PathBuf> {
        codex_rollout(
            &crate::codex::home(&crate::fleet::claude_dir()?),
            session_id,
        )
    }
}

/// The rollout Codex writes for thread `id`, live or archived.
pub fn codex_rollout(home: &Path, id: &str) -> Result<PathBuf> {
    let suffix = format!("-{id}.jsonl");
    // Rollouts sit under `sessions/YYYY/MM/DD` or directly in `archived_sessions`.
    let mut dirs = vec![home.join("sessions"), home.join("archived_sessions")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.to_string_lossy().ends_with(&suffix) {
                return Ok(path);
            }
        }
    }
    bail!("no Codex rollout for thread {id} in {}", home.display())
}

/// The remote client command a compiled Codex job starts: its compiled arguments behind the
/// running daemon's address, which only a running daemon can give, so it is resolved here at
/// run time and not at compile time.
pub fn codex_job_command(invocation: &Invocation) -> Result<std::process::Command> {
    let definition = spec(HarnessKind::Codex);
    let launch = definition
        .launch
        .as_ref()
        .context("codex has no launch operation")?;
    ensure!(
        launch.prefix.is_empty(),
        "codex launch prefix is not supported"
    );
    let home = crate::codex::provider_home(
        &crate::codex::home(&crate::fleet::claude_dir()?),
        invocation.provider.as_deref(),
    )?;
    let (path, remote) = codex_remote(&invocation.program, &home)?;
    // A run has no screen to answer Codex's trust question on.
    let _ = crate::codex::control::trust(&home, &invocation.cwd);
    let mut command = std::process::Command::new(path);
    command
        .args(spec::args(
            &launch.remote,
            &[
                ("remote", remote.as_ref()),
                ("cwd", invocation.cwd.as_os_str()),
            ],
        )?)
        .args(&invocation.args)
        .envs(&invocation.env)
        .current_dir(&invocation.cwd);
    definition.home.set_command_home(&mut command, &home);
    Ok(command)
}

/// Resume in the background so ctrl+z detaches without suspending the agent.
fn claude_resume(
    home: &Path,
    session_id: &str,
    cwd: &Path,
    flags: &[String],
) -> Result<std::process::Command> {
    uuid::Uuid::parse_str(session_id)?;
    // A job Claude still holds keeps its saved options. Claude 2.1.296 answers flags on such a
    // resume with a copy under a new id, and the attach below then revives the original too:
    // two agents on one conversation. Without a record, the flags are the session's only source.
    let held = home
        .join("jobs")
        .join(&session_id[..8])
        .join("state.json")
        .is_file();
    let flags = if held { &[] } else { flags };
    let spec = spec(HarnessKind::Claude);
    check_operation(spec, &spec.operations.resume, "resume")?;
    Ok(then_exec(
        spec::args(
            &with_flags(&spec.commands.resume, flags),
            &[
                ("id", session_id.as_ref()),
                ("short_id", session_id[..8].as_ref()),
            ],
        )?,
        Claude.attach(session_id, cwd)?,
    ))
}

/// Where Claude keeps one session's conversation under a given native home. Separate from
/// the adapter method so a caller that already knows the home, such as a dashboard reading
/// a custom `CLAUDE_CONFIG_DIR`, does not have to assume `~/.claude`.
pub fn claude_transcript(home: &Path, session_id: &str, cwd: &Path) -> Result<PathBuf> {
    uuid::Uuid::parse_str(session_id)?;
    let project: String = cwd
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    Ok(spec(HarnessKind::Claude)
        .transcript
        .live_path(home)
        .join(project)
        .join(format!("{session_id}.jsonl")))
}

pub fn policy_hash(job: &ResolvedJob, invocation: &Invocation) -> Result<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&compiled_policy(job, invocation)?)?)
    ))
}

pub fn compiled_policy(job: &ResolvedJob, invocation: &Invocation) -> Result<Value> {
    // Exclude task text and secret values from the policy hash. The session identity is the
    // harness's own: `--bg` names the conversation, and cones records what it returned.
    let mut args = invocation.args.clone();
    if let Some(i) = args.iter().position(|a| a == "--name") {
        args[i + 1] = "<job-name>".into();
    }
    args.pop(); // The final positional prompt is task content, not policy.
    let policy = serde_json::json!({
        "v":5, "harness":job.harness, "program":invocation.program,
        "enforcement":"native-flags",
        "args":args,
        "cwd":job.cwd,
        "permission_mode":"bypassPermissions",
        "timeout_s":invocation.timeout_s, "overlap":job.overlap,
        "model":job.model, "env_names":job.env,
    });
    Ok(policy)
}

/// How the last result a run reported ended it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    Failed,
    /// The session ended its turn asking for input; it stays up for the answer.
    Input,
    /// The session was stopped or removed by something other than this run.
    Stopped,
}

#[derive(Debug, Default)]
pub struct Outcome {
    /// None until the harness reports a result.
    pub verdict: Option<Verdict>,
    pub permission_denied: bool,
    pub reason: Option<String>,
    pub session_mismatch: bool,
    pub tokens_in: Option<u64>,
    pub tokens_out: Option<u64>,
    pub cost_usd: Option<f64>,
}
impl Outcome {
    pub fn observe(&mut self, line: &str, session_id: &str) -> Result<()> {
        let event: Value = serde_json::from_str(line)?;
        ensure!(event.is_object(), "harness event must be an object");
        if let Some(id) = event.get("session_id").and_then(Value::as_str) {
            self.session_mismatch |= id != session_id;
        }
        if event
            .get("permission_denials")
            .and_then(Value::as_array)
            .is_some_and(|v| !v.is_empty())
        {
            self.permission_denied = true;
        }
        if event["type"] == "system" && event["subtype"] == "permission_denied" {
            self.permission_denied = true;
        }
        // A background session prints no headless result. Its supervisor watches the state
        // the harness reports for the session and says how that session ended.
        if event["type"] == "cones_result" {
            let state = event["state"].as_str().unwrap_or("unreported");
            let verdict = match state {
                "done" => Verdict::Ok,
                "blocked" => Verdict::Input,
                "stopped" => Verdict::Stopped,
                _ => Verdict::Failed,
            };
            self.verdict = Some(verdict);
            self.reason = (verdict == Verdict::Failed).then(|| format!("session_{state}"));
            // A daemon worker reads its session's reported totals on the way out.
            self.tokens_in = self.tokens_in.or(event["tokens_in"].as_u64());
            self.tokens_out = self.tokens_out.or(event["tokens_out"].as_u64());
            self.cost_usd = self.cost_usd.or(event["cost_usd"]
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0));
        }
        if event["type"] == "result" {
            // Claude ends a headless turn with a result and then answers again when a
            // background task of its own completes, so one run can report several. The last
            // result is the run's verdict; the totals are what every result spent together.
            self.session_mismatch |= event["session_id"].as_str() != Some(session_id);
            let failed =
                event["is_error"].as_bool().unwrap_or(true) || event["subtype"] != "success";
            self.reason = event["subtype"]
                .as_str()
                .filter(|s| *s != "success")
                .map(str::to_owned);
            let cost = event["total_cost_usd"]
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0);
            self.verdict = Some(if failed { Verdict::Failed } else { Verdict::Ok });
            if !failed && cost.is_none() {
                self.verdict = Some(Verdict::Failed);
                self.reason = Some("missing_cost".into());
            }
            if let Some(cost) = cost {
                *self.cost_usd.get_or_insert(0.0) += cost;
            }
            let tokens_in = event["usage"]["input_tokens"].as_u64().map(|n| {
                n.saturating_add(
                    event["usage"]["cache_creation_input_tokens"]
                        .as_u64()
                        .unwrap_or(0),
                )
                .saturating_add(
                    event["usage"]["cache_read_input_tokens"]
                        .as_u64()
                        .unwrap_or(0),
                )
            });
            if let Some(tokens) = tokens_in {
                let total = self.tokens_in.get_or_insert(0);
                *total = total.saturating_add(tokens);
            }
            if let Some(tokens) = event["usage"]["output_tokens"].as_u64() {
                let total = self.tokens_out.get_or_insert(0);
                *total = total.saturating_add(tokens);
            }
        }
        Ok(())
    }
}

/// Tested Claude version range, reported on a job that would run an untested Claude.
pub const TESTED_CLAUDE_RANGE: &str = ">=2.1, <3";

/// `None` when the output has no leading version.
pub fn claude_version_tested(output: &str) -> Option<bool> {
    let mut parts = output
        .split_whitespace()
        .next()?
        .split('.')
        .map(|p| p.parse::<u64>().ok());
    let (major, minor) = (parts.next()??, parts.next()??);
    Some((major, minor) >= (2, 1) && major < 3)
}

/// Compiled switches before the prompt delimiter, for the flag probes of the dashboard's
/// doctor panel; the `cones doctor` command they were written for is gone.
pub fn compiled_flags(args: &[String]) -> Vec<&str> {
    args.iter()
        .take_while(|a| *a != "--")
        .filter(|a| a.starts_with("--"))
        .map(String::as_str)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_composer_launch_carries_the_defaults_model_and_provider() {
        let p = Policy {
            model: Some("opus".into()),
            codex_model: Some("gpt-5.6-luna".into()),
            bedrock: Some(true),
            ..Policy::default()
        };
        assert_eq!(
            session_args(HarnessKind::Claude, None, "fix it", &p).unwrap(),
            [
                "--bg",
                "--model",
                "opus",
                "--dangerously-skip-permissions",
                "--",
                "fix it"
            ]
        );
        assert_eq!(
            session_args(
                HarnessKind::Codex,
                Some(("unix:///s.sock", Path::new("/repo"))),
                "fix it",
                &p
            )
            .unwrap(),
            [
                "--remote",
                "unix:///s.sock",
                "-C",
                "/repo",
                "-m",
                "gpt-5.6-luna",
                "--dangerously-bypass-approvals-and-sandbox",
                "--",
                "fix it"
            ]
        );
        assert_eq!(
            session_args(HarnessKind::Claude, None, "x", &Policy::default()).unwrap(),
            ["--bg", "--dangerously-skip-permissions", "--", "x"]
        );
        // The app-server daemon keeps the provider it started with, so cones passes no
        // provider flag: codex_provider picks the daemon's home instead, and config
        // refuses `bedrock` on a Codex job.
        let direct = Policy {
            bedrock: Some(false),
            codex_model: Some("a-model".into()),
            ..Policy::default()
        };
        assert_eq!(
            session_args(HarnessKind::Codex, None, "x", &direct).unwrap(),
            [
                "-m",
                "a-model",
                "--dangerously-bypass-approvals-and-sandbox",
                "--",
                "x"
            ]
        );
        // Each harness receives only its own configured model and provider.
        assert_eq!(
            session_args(HarnessKind::Pi, None, "fix it", &p).unwrap(),
            ["--", "fix it"]
        );
        let pi = Policy {
            pi_model: Some("native-model".into()),
            pi_provider: Some("native-provider".into()),
            ..p
        };
        assert_eq!(
            session_args(HarnessKind::Pi, None, "fix it", &pi).unwrap(),
            [
                "--model",
                "native-model",
                "--provider",
                "native-provider",
                "--",
                "fix it"
            ]
        );
    }

    /// Every `*_skip_permissions` key off: sessions start with the harness's own permissions.
    fn prompting() -> Policy {
        Policy {
            claude_skip_permissions: Some(false),
            codex_skip_permissions: Some(false),
            opencode_skip_permissions: Some(false),
            gemini_skip_permissions: Some(false),
            cursor_skip_permissions: Some(false),
            copilot_skip_permissions: Some(false),
            droid_skip_permissions: Some(false),
            kimi_skip_permissions: Some(false),
            grok_skip_permissions: Some(false),
            ..Policy::default()
        }
    }

    #[test]
    fn a_composer_launch_skips_permissions_with_each_harness_s_own_flag_unless_turned_off() {
        let expected: [(HarnessKind, &[&str]); 11] = [
            (HarnessKind::Claude, &["--dangerously-skip-permissions"]),
            (
                HarnessKind::Codex,
                &["--dangerously-bypass-approvals-and-sandbox"],
            ),
            (HarnessKind::Opencode, &["--auto"]),
            (HarnessKind::Gemini, &["--yolo"]),
            (HarnessKind::Cursor, &["--force"]),
            (HarnessKind::Copilot, &["--allow-all"]),
            (HarnessKind::Droid, &["--auto", "high"]),
            (HarnessKind::Kimi, &["--auto"]),
            (HarnessKind::Grok, &["--always-approve"]),
            // pi has no permission prompts and amp no flag for them, so neither gets one.
            (HarnessKind::Pi, &[]),
            (HarnessKind::Amp, &[]),
        ];
        for (kind, flag) in expected {
            assert_eq!(spec(kind).launch.as_ref().unwrap().skip_permissions, flag);
            assert_eq!(
                Policy::default().skip_permissions_for(kind),
                !flag.is_empty()
            );
            assert!(!prompting().skip_permissions_for(kind));
            let on = session_args(kind, None, "go", &Policy::default()).unwrap();
            let off = session_args(kind, None, "go", &prompting()).unwrap();
            let stripped: Vec<_> = on
                .iter()
                .filter(|a| !flag.contains(&a.to_str().unwrap()))
                .cloned()
                .collect();
            assert_eq!(stripped, off, "{kind}: the flag is the only difference");
            assert_eq!(on.len(), off.len() + flag.len(), "{kind}");
        }
    }

    #[test]
    fn a_bedrock_job_gets_the_switch_and_the_shell_s_aws_variables() {
        let dir = std::env::temp_dir();
        let mut job = crate::config::adhoc(None, "p", &dir).unwrap();
        // SAFETY: a name no other test reads, set before the environment is built.
        unsafe { std::env::set_var("AWS_CONES_TEST_REGION", "us-west-2") };
        let env = environment(&job).unwrap();
        assert!(!env.contains_key("CLAUDE_CODE_USE_BEDROCK"));
        assert!(!env.contains_key("AWS_CONES_TEST_REGION"));
        job.bedrock = Some(true);
        job.aws_profile = Some("claude".into());
        job.aws_region = Some("us-east-1".into());
        let env = environment(&job).unwrap();
        assert_eq!(
            env["CLAUDE_CODE_USE_BEDROCK"], "1",
            "the switch is the one claude.yaml names"
        );
        assert_eq!(env["AWS_CONES_TEST_REGION"], "us-west-2");
        assert_eq!(env["AWS_PROFILE"], "claude");
        assert_eq!(env["AWS_REGION"], "us-east-1");
    }

    #[test]
    fn a_composer_session_carries_aws_to_every_harness_and_the_switch_to_claude_alone() {
        // The definitions alone answer this, so no harness is launched or probed.
        for kind in known() {
            let launch = spec(*kind).launch.as_ref().expect("every harness launches");
            let env = |bedrock| {
                let mut c = std::process::Command::new("true");
                provider_env(&mut c, launch, bedrock, Some("claude"), Some("us-east-1"));
                c.get_envs()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.map(|v| v.to_string_lossy().into_owned()),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            let set = env(Some(true));
            for (key, value) in [("AWS_PROFILE", "claude"), ("AWS_REGION", "us-east-1")] {
                assert!(
                    set.contains(&(key.to_owned(), Some(value.to_owned()))),
                    "{kind} resolves AWS like every other harness: {set:?}"
                );
            }
            let switch = |env: &[(String, Option<String>)]| {
                env.iter()
                    .find(|(k, _)| k == "CLAUDE_CODE_USE_BEDROCK")
                    .map(|(_, v)| v.clone())
            };
            assert_eq!(
                switch(&set),
                (*kind == HarnessKind::Claude).then_some(Some("1".to_owned())),
                "{kind} gets the switch only if its definition names one"
            );
            assert_eq!(
                switch(&env(Some(false))),
                (*kind == HarnessKind::Claude).then_some(Some("0".to_owned())),
                "{kind}: false disables the switch rather than removing it"
            );
            assert_eq!(switch(&env(None)), None, "unset passes no switch at all");
        }
    }

    #[test]
    fn a_launch_takes_what_the_user_s_shell_exports_in_that_folder() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        // A stand-in login shell whose cd hook picks Bedrock in folders marked for it, as a
        // chpwd hook or direnv would.
        let shell = root.path().join("shell");
        std::fs::write(
            &shell,
            "#!/bin/sh\nshift 3\ncd() { command cd \"$@\" && if [ -f .bedrock ]; then \
             export CLAUDE_CODE_USE_BEDROCK=1 AWS_PROFILE=folder CLAUDECODE=1; fi; }\n\
             export CONES_SHELL_RC=loaded\neval \"$1\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (bedrock, plain) = (root.path().join("bedrock"), root.path().join("plain"));
        std::fs::create_dir(&bedrock).unwrap();
        std::fs::create_dir(&plain).unwrap();
        std::fs::write(bedrock.join(".bedrock"), "").unwrap();
        let launch = |dir: &Path| {
            let mut c = std::process::Command::new("true");
            c.current_dir(dir).env("AWS_PROFILE", "configured");
            apply_folder_env(&mut c, shell_env(shell.as_os_str(), dir, None));
            drop_host_identity(&mut c);
            c.get_envs()
                .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v?.to_str()?.to_owned())))
                .collect::<BTreeMap<_, _>>()
        };
        let env = launch(&bedrock);
        assert_eq!(
            env.get("CLAUDE_CODE_USE_BEDROCK").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            env.get("CONES_SHELL_RC").map(String::as_str),
            Some("loaded")
        );
        // The configured profile wins, and identity and shell bookkeeping stay out.
        assert_eq!(env["AWS_PROFILE"], "configured");
        for name in [
            "CLAUDECODE",
            "PWD",
            "SHLVL",
            "CONES_FOLDER_DIR",
            "CONES_FOLDER_ENV",
        ] {
            assert!(!env.contains_key(name), "{name} leaked into {env:?}");
        }
        assert!(!launch(&plain).contains_key("CLAUDE_CODE_USE_BEDROCK"));
        // Configured false holds against the folder's Bedrock; unset lets a folder's own 0 through.
        let switch = |bedrock, folder: &str| {
            let launch = spec(HarnessKind::Claude).launch.as_ref().unwrap();
            let mut c = std::process::Command::new("true");
            provider_env(&mut c, launch, bedrock, None, None);
            let env = vec![("CLAUDE_CODE_USE_BEDROCK".into(), folder.into())];
            apply_folder_env(&mut c, env);
            // What the child sees: the command's own value, else the inherited one.
            match c.get_envs().find(|(k, _)| *k == "CLAUDE_CODE_USE_BEDROCK") {
                Some((_, v)) => v.map(|v| v.to_string_lossy().into_owned()),
                None => std::env::var("CLAUDE_CODE_USE_BEDROCK").ok(),
            }
        };
        assert_eq!(switch(Some(false), "1").as_deref(), Some("0"));
        assert_eq!(switch(None, "0").as_deref(), Some("0"));
        assert_eq!(switch(Some(true), "0").as_deref(), Some("1"));
        // A shell that fails or never finishes gives no folder environment.
        let missing = root.path().join("missing");
        assert!(shell_env(OsStr::new("/usr/bin/false"), &bedrock, None).is_empty());
        assert!(shell_env(OsStr::new("/bin/sh"), &missing, None).is_empty());
    }

    #[test]
    fn the_daemon_socket_comes_from_the_first_json_line() {
        let out = "warning: experimental\n{\"status\":\"alreadyRunning\",\"socketPath\":\"/u/.codex/app-server-control/app-server-control.sock\"}\n";
        assert_eq!(
            socket_path(out).as_deref(),
            Some("/u/.codex/app-server-control/app-server-control.sock")
        );
        assert_eq!(socket_path("not json"), None);
    }

    #[test]
    fn a_live_daemon_address_is_reused_and_a_stale_one_is_rediscovered() {
        use std::{
            fs,
            os::unix::{fs::PermissionsExt, net::UnixListener},
        };
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("codex");
        let first_path = dir.path().join("first.sock");
        let first = UnixListener::bind(&first_path).unwrap();
        let advertise = |socket: &Path| {
            let json = serde_json::json!({"socketPath": socket})
                .to_string()
                .replace('\'', "'\\''");
            fs::write(&program, format!("#!/bin/sh\nprintf '%s\\n' '{json}'\n")).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        };
        advertise(&first_path);
        let home = dir.path().join("home");
        let (_, address) = codex_remote(&program, &home).unwrap();
        fs::write(&program, "#!/bin/sh\nexit 99\n").unwrap();
        assert_eq!(
            codex_remote(&program, &home).unwrap().1,
            address,
            "an existing daemon does not require another CLI startup"
        );
        drop(first);
        fs::remove_file(first_path).unwrap();
        let second_path = dir.path().join("second.sock");
        let _second = UnixListener::bind(&second_path).unwrap();
        advertise(&second_path);
        assert_eq!(
            codex_remote(&program, &home).unwrap().1,
            format!("unix://{}", second_path.display())
        );
    }
    #[test]
    fn stdin_prompt_preserves_literal_bytes_in_an_anonymous_file() {
        let prompt = "--model fake\n$(touch should-not-exist) `echo nope` 'quoted'\n";
        let mut cat = std::process::Command::new("/bin/cat");
        cat.env("CONES_TEST_STDIN", "yes");
        let mut command = stdin_prompt(cat, prompt).unwrap();
        assert_eq!(command.get_program(), "/bin/cat");
        assert_eq!(command.get_args().count(), 0);
        let out = command.output().unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, prompt.as_bytes());
        assert_eq!(
            command.output().unwrap().stdout,
            prompt.as_bytes(),
            "reusing a prepared command rewinds its input"
        );
    }

    #[test]
    fn terminal_harness_prompts_remain_single_native_operands_without_permission_bypasses() {
        let prompt = "--model=other; $(echo surprise)\nsecond line";
        for &kind in known().iter().filter(|k| k.terminal_only()) {
            let args = session_args(kind, None, prompt, &prompting()).unwrap();
            let args: Vec<_> = args.iter().map(|s| s.to_str().unwrap()).collect();
            match kind {
                HarnessKind::Gemini => assert_eq!(args, [format!("--prompt-interactive={prompt}")]),
                HarnessKind::Copilot => assert_eq!(args, [format!("--interactive={prompt}")]),
                HarnessKind::Amp | HarnessKind::Kimi => assert!(args.is_empty()),
                HarnessKind::Cursor | HarnessKind::Droid | HarnessKind::Grok => {
                    assert_eq!(args, ["--", prompt])
                }
                _ => unreachable!(),
            }
            assert!(adapter(kind).is_err());
            assert_eq!(
                spec(kind).transcript.available,
                matches!(kind, HarnessKind::Copilot | HarnessKind::Cursor),
                "{kind}: only verified archives are read"
            );
            assert_eq!(
                spec(kind).operations.resume.is_some(),
                matches!(kind, HarnessKind::Copilot | HarnessKind::Cursor),
                "{kind}: only verified resumes are declared"
            );
            assert!(spec(kind).operations.fork.is_none());
        }
    }
}
