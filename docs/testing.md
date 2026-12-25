# Testing and resource use

Use `scripts/check` for validation. It queues work across cones checkouts on the
same machine by what it costs. Formatting and the JavaScript reporter contract
run first without a build or test slot. Up to two builds can run together.
On macOS, Clippy and `cargo test --no-run` run at normal priority so they can
use performance cores even when a background agent starts the check. Installs
stay at background priority. Linux runs builds under `nice -n 10`.

Timing tests flake under load, so tests run exclusively. A waiting test run
blocks new builds until running builds finish and the tests get their turn.
Ordinary tests run at normal priority on macOS even in a background agent.

Waiting checks print the holder's PID and checkout. Cancellation stops the gate's
process group. A separate process holds the lease until Cargo exits, so killing
the supervisor keeps the slot occupied while Cargo runs. The lock files under
`~/.cones` stay in place. The kernel releases a lease when its last owner exits. Builds hold
`check.lock` shared and test runs hold it exclusively, which is how older copies of
the wrapper, which hold it exclusively for a whole gate, still queue with this one.

A release requires one full `scripts/check` on the final code. For changes to
timing tests, also [run the affected modules](#checks-a-diff-reaches) together
with `scripts/check ci`. It reproduces a loaded macOS runner with three test
threads at background priority on the efficiency cores. Without filters it
runs every test target. A test whose timing window a loaded machine can miss
widens it for its own dashboard, as the split wheel report tests do with
`CONES_TEST_SPLIT_MS`; one that measures cost asserts a median or a count, never
a mean. Anything else waits for the event it tests, a published file, a receipt, a
pid or a fixture's handshake, under a failure guard of a minute that a passing test
never reaches. The folder's fake Claude holds a turn with `hold NAME` until the test
writes `NAME`; `Folder::pass` waits for a whole service pass instead of a sleep; and
a debug build's `wait` names each target whose note it chose in `CONES_TEST_WAITING`.
A deadline a test can never meet is shortened for that test alone, as
`CONES_TEST_INSTALL_MS` does for `folder install` and `CONES_TEST_PICKUP_MS` for a
client that never loaded the reporter; release builds ignore both.

The slots control calls through this script. Direct Cargo invocations and other
applications are outside them. There is no FIFO ordering guarantee or hard machine
CPU limit.

Inside a build, `CARGO_BUILD_JOBS` defaults to the number of efficiency cores
(`hw.perflevel1.logicalcpu`, at least `2`). On Macs with at least four performance
cores, `RUST_TEST_THREADS` defaults to two threads per performance core, capped
at 16, to overlap the time tests spend waiting on subprocesses. Other machines use
the detected core count, between 2 and 6. Explicit values take precedence except
for the three test threads in `ci`.

A linked worktree with no `target/`
of its own, such as a fresh detached worktree cut to gate a commit, takes one of two
gate slots under `~/.cones` for its whole gate. The same slots serve `test`,
`changed`, `ci`, `clippy`, `stress` and the full gate. Run these in sequence
so each can reuse the previous build. A busy slot can force another build in
the other slot. When the worktree has no uncommitted or untracked files, the
gate runs at its HEAD in the slot's kept worktree (`gate-worktree.0` or `.1`). That path never
changes and Git rewrites only the files that differ, so Cargo's mtime freshness
holds and rustc's incremental cache survives: a small commit rebuilds in seconds.
Uncommitted work is gated in place with the slot's target dir; since Cargo judges
the workspace's own path packages fresh by mtime, the gate first runs
`cargo clean -p cones -p vt100` whenever the slot last built another checkout.
A set `CARGO_TARGET_DIR` or an existing `target/` opts out.

The full gate (including a full `changed` run) and unfiltered `ci` record separate
passes under `~/.cones/passed`. Each keys on the working files, including nonignored
untracked files, and the Rust compiler. Committing the same files or bumping only
the matching cones patch version in both Cargo files preserves both passes.
Dependency changes invalidate them. A full pass also covers `changed`. Focused tests always run.
Use `CONES_CHECK_FORCE=1` to rerun after an environment change.
`CONES_CHECK_STATE_DIR` overrides
the lock directory for isolated fixtures. Fixtures that invoke `scripts/check`
must use a temporary directory to avoid waiting on their outer gate.

Full output stays in the printed log directory. The terminal shows stage results with their durations
and counts per Rust suite; failures retain their exit status and bounded diagnostics.
`usage.json` records the requesting checkout, mode, total queue wait, execution
time excluding it, worker limits, child CPU time, maximum child RSS and each
lease's stage, kind and wait. Maximum child RSS measures the largest child.
Tests run without inherited native-home overrides, including `CODEX_HOME`,
`CLAUDE_CONFIG_DIR`, `PI_CODING_AGENT_DIR`, `OPENCODE_DB`, `OPENCODE_TUI_CONFIG`
and `XDG_DATA_HOME`. The wrapper also clears `NO_COLOR` for test builds and
runs so the parent terminal cannot disable dashboard color assertions.
Tests of custom configuration set it explicitly on their fixture subprocesses.
Dashboard unit fixtures keep terminal-only clients only when they belong to the
test process tree. Archive-backed readers retain their explicit fixture homes.
A Codex stand-in under another `HOME` that holds a rollout open sets
`CONES_TEST_FLEET`, and so does the cones it tests: a cones without the same
value, such as the owner's dashboard during a gate, never lists it.
Integration assertions select every identity they create, including identities
expected to be excluded, so unrelated live clients cannot change their counts.

## Checks a diff reaches

`scripts/check changed` runs formatting, the reporter contract and Clippy, then the
integration modules the branch's diff against `main` reaches, including untracked files.
It starts with changed test modules and modules that name a changed fixture file.
It follows references through `crate::<module>::` and `super::<module>::`.
Changes under `scripts/` select `check_script::`. Deleted files, unknown fixtures,
changes reaching `tests/integration.rs`, `tests/dashboard.rs` or `tests/cost.rs`,
and other unrecognized changes run the full suite.
`CONES_CHECK_BASE` names another base branch. The edges are text matches, so a module reached
some other way waits for the full gate before the merge.

When a new or changed test waits, sleeps or measures time, run the affected
modules together once under CI load on the final diff. Each filter selects a
whole module. Use a separate invocation for each test binary.

```sh
scripts/check ci --test integration -- runner:: stop::
```

Inspect the saved failure and reproduce the failing condition before changing
a test or its deadline. Repeat for relevant edits or an unresolved failure.
A green retry alone does not explain a failure.

## Focused checks

```sh
scripts/check test --lib viewer::tests
scripts/check test --test integration runner::
scripts/check reporting
scripts/check test --test integration core_cli::coordinator
```

The files under `tests/` build as one binary, `integration`, whose modules are the file
names (`core.rs` is `core_cli`, since `core` names the standard crate). A new file joins it
through `tests/integration.rs`, unless it changes process-wide state, as `cost.rs` does
with the price service; such a file is its own `[[test]]` target in `Cargo.toml`. Each test binary links the whole crate again, and on a Mac
with endpoint scanning its first run of each new binary waits several seconds, so one binary
saves both.

Integration fixtures set `CONES_TEST_FAST`, which shortens the runner's roster waits and the
coordinator's watch beat. Debug builds also poll the folder service every 100 ms
and transcripts every 40 ms with this flag. Command deadlines stay unchanged.
Checks omit debug symbols by default. Set `CARGO_PROFILE_DEV_DEBUG=2` to restore them.

The coordinator is part of the binary, so its checks are Cargo's. `cones coordinator`
covers the claim, the wake gate, mail and delivery; the skill that reads them ships as
prose alone and has no helpers of its own to test.
The normal gate requires Python 3 and Node.js 22 or later alongside Rust.
CI uses the same `scripts/check` entry point.
One test compiles Claude's argv, which resolves the executable on
`harness::launch_path()`, so the suite needs a `claude` on that path. The
assertion is the argument list rather than anything the binary does, so CI
installs a stub for it.

## Installing HEAD

```sh
scripts/check install
```

This builds the current commit in a detached worktree under `~/.cones` and installs
it with `cargo install --root ~/.local`, so the binary carries committed code only.
It takes a build slot at background priority. The
release artifacts persist in `~/.cones/install-target`, so a later install rebuilds
the crate rather than its dependencies. `CONES_INSTALL_ROOT` overrides the install
prefix.

## Resource and native checks

```sh
scripts/check stress
CONES_STRESS_CYCLES=100 scripts/check stress
CONES_STRESS_SECONDS=3600 CONES_STRESS_INTERVAL_MS=1000 scripts/check stress
python3 scripts/check-opencode.py target/debug/cones /absolute/path/to/opencode
python3 scripts/check-terminals.py target/debug/cones
python3 scripts/check-owned-harnesses.py target/debug/cones /absolute/path/to/claude /absolute/path/to/pi
python3 scripts/check-notes.py target/debug/cones /absolute/path/to/pi /absolute/path/to/opencode
python3 scripts/check-rename.py
python3 scripts/check-stop.py target/debug/cones /absolute/path/to/claude
```

Stress is separate from the default gate. It runs two ignored macOS tests sequentially,
using disposable homes, Python terminal fixtures and the real dashboard
preparation, cancellation, input and close paths. History and transcript workers
are repeatedly refreshed and dropped. No native agent or model is started.

The printed `resources.json` records process RSS, descriptors, threads, cumulative
CPU, average CPU core use, pump, close and input acknowledgement latency. These
measure the fixture dashboard process, not total machine or native harness usage.
The first four cycles warm caches. Subsequent cycles must release descriptors and
threads and leave no owned viewer process; final RSS may retain up to 16 MiB over
the warm baseline. Maximum pump, close and input latency budgets are 500 ms,
1000 ms and 1000 ms.
The wrapper stops a stalled stress gate after five minutes.

The second stress test measures observation rather than lifecycle: several dashboards
refreshing a populated fixture fleet at once, with pinned folders and worktrees.
Every refresh is checked against a fixed budget as it happens, so a regression names
the pass that broke it: one whole-table read, no subprocess for a database or for
liveness, and no more than three processes plus one per folder. The printed
`observation.json` records passes, spawns per pass and per second by operation,
worst refresh latency, CPU and retained resources.

`CONES_STRESS_SECONDS` sets the duration, `CONES_STRESS_DASHBOARDS` how many
refresh at once, and `CONES_STRESS_INTERVAL_MS` how long each waits between
refreshes; the defaults keep the gate short and unpaced, which is what checks the
per-refresh budget. A soak sets the interval to the cadence a dashboard really
refreshes at, because what it measures is what accumulates over an hour. The soak is an hour, which spans
the interval a churning dashboard wedged this machine over, and the wrapper's
five-minute cap extends with the duration asked for.

Run stress for changes to worker lifetimes, output pumping, caches or concurrency,
and native checks for changes to harness integration. The OpenCode script requires
tmux and uses isolated homes with a loopback provider, without inherited credentials
or external model calls. It covers launch, native identity and reported columns,
empty/drafted input and menus, viewer reuse, stop, preview and resume. Screens and
diagnostics stay in its printed temporary directory. Its results complement fixture tests.
Investigate a failed budget before adjusting it. Correctness tests synchronize
with explicit readiness signals; performance budgets belong in stress checks.

The terminal integration suite starts the real detached host and exercises native
process identity, unsent input, detached output, resize, explicit stop, malformed
clients, concurrent attachment and custom stdin/environment. Its dashboard check
uses an isolated zsh and verifies quit/reopen and crash/reopen with the same PID
and draft. The OpenCode check also reconnects its native editor after dashboard
closure. The owned-harness check uses a loopback Anthropic fixture for native
Claude forks and pi, checking their identity, model, transcript, PID and draft.
Fixture cleanup explicitly stops hosted terminals; closing a dashboard
alone is no longer sufficient cleanup for those fixtures.

The stop check launches a real background Claude session in a disposable non-default native
home against a loopback provider, then stops it through `cones stop`. It verifies the session
ends, the job record reports `stopped`, the transcript keeps its turn, the cones row survives as
stopped, a repeated stop stays the native answer, and an unknown id is refused. Run it for
changes to stop, to the native stop operation or to session discovery.

The rename check uses the installed Claude and Codex CLIs with disposable homes
and a loopback provider. It exercises Ctrl+N through the dashboard handler for
manual names and empty submissions, accepts Codex's generated suggestion, and
checks the persisted native names for the exact discovered session IDs.

## Harness acceptance

Use disposable native homes and loopback providers. Follow a fresh dashboard launch through
identity, every promised column, empty and drafted input, menus, stop, history and resume.
Check reporting loss, concurrent clients and custom configuration, including the configured
AWS profile/region. Assert the actual dashboard data path and reject missing promised values.

Record the tested CLI version and distinguish support for owned viewers, external clients,
CLI listings and supervised jobs. State unsupported and unverified cases explicitly.
The default gate does not run the native scripts above; run the relevant ones for integration
changes. Validate the exact delivered diff, including its tests.

## Maintaining coverage

Prefer strengthening an existing test to adding another for the same behavior.
Combine repetitive inputs when the expected behavior is the same. Remove a
duplicate only after checking that another test detects the same regression.
For questionable assertions, temporarily break the relevant behavior in an
isolated checkout and confirm that the test fails. Never run mutation checks
against a tree shared with other agents.
