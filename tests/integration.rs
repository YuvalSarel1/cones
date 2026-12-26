//! The integration tests, linked into one binary. Each separate test binary links the whole
//! crate again and pays its own first-exec scan, so one binary builds and starts faster.
//! Select a file's tests by its module: `scripts/check test --test integration runner::`.
//! `cost.rs` is its own target: it owns the process-wide price service.

mod btw;
mod check_script;
mod codex;
// `core` would shadow the standard crate of that name.
#[path = "core.rs"]
mod core_cli;
mod dashboard;
mod dashboard_claude;
mod dashboard_config;
mod dashboard_grok;
mod dashboard_history;
mod dashboard_jobs;
mod dashboard_opencode;
mod dashboard_pane;
mod dashboard_pi;
mod dashboard_tags;
mod dashboard_terminal;
mod dashboard_update;
// The agents folder is macOS only.
#[cfg(target_os = "macos")]
mod folder_cli;
#[cfg(target_os = "macos")]
mod folder_common;
#[cfg(target_os = "macos")]
mod folder_files;
#[cfg(target_os = "macos")]
mod folder_ids;
#[cfg(target_os = "macos")]
mod folder_notes;
#[cfg(target_os = "macos")]
mod folder_remote;
#[cfg(target_os = "macos")]
mod folder_send;
#[cfg(target_os = "macos")]
mod folder_wait;
mod grok;
mod history;
mod history_api;
mod homes;
mod launch;
mod notes;
mod opencode;
mod remote;
mod runner;
mod show_screen;
mod stop;
mod t3;
mod terminals;
mod transcript;

/// Give each disposable home its own launch path while sharing the fixture executable.
fn install_fixture(name: &str, at: impl AsRef<std::path::Path>) {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    std::os::unix::fs::symlink(src.join(name), at).unwrap();
}

/// A minute guards against failure under load. Passing tests return at the event.
pub(crate) fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}
