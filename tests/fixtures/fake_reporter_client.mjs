#!/usr/bin/env node
// A pi, OpenCode or terminal-only client for the note-delivery tests. No model is contacted.
//
// Installed under a fixture HOME as `.local/bin/pi`, `.local/bin/opencode` or
// `.local/bin/gemini`, where `harness::launch_path` looks first; `ps` shows `node <path>/pi`,
// a form process discovery recognises. As pi or OpenCode it loads the reporter cones passed it,
// the shipped file and not a copy, and gives it the part of the native extension API the
// reporter uses. Every user message the reporter submits through that API is appended to
// `$HOME/reporter-fixture/<pid>.jsonl`, after a first line naming the session and its
// arguments, as is every name it sets.
//
// `FAKE_REPORTER=deaf` starts without loading the reporter, as a client does when its
// extensions are disabled. `FAKE_REPORTER=uncompactable` fails every compaction, as a session
// with nothing to compact does. `FAKE_REPORTER=opencode2` implements OpenCode 2's setup API.
// `FAKE_REPORTER=opencode2slow` delays the compaction event until after its call returns, and
// `FAKE_REPORTER=interrupt-refuses` is OpenCode 2 refusing every interrupt.
import { spawnSync } from "node:child_process";
import { appendFileSync, mkdirSync, readFileSync } from "node:fs";
import { basename, dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const args = process.argv.slice(2);
const name = basename(process.argv[1]);
// OpenCode's headless side question and fork removal are fake_btw.py's, which logs each call to
// `$HOME/calls.jsonl`, so the client log shows whether a side question reached the session.
if (name === "opencode" && ["run", "session"].includes(args[0])) {
  const btw = join(dirname(fileURLToPath(import.meta.url)), "fake_btw.py");
  const run = spawnSync("python3", [btw, ...args],
    { stdio: "inherit", env: { ...process.env, FAKE_BTW_NAME: "opencode" } });
  process.exit(run.status ?? 1);
}
if (args.includes("--version")) { console.log("0.0.0-fixture"); process.exit(0); }
if (args.includes("--help")) {
  const flags = "--prompt --session --model --prompt-interactive fork";
  console.log(flags); console.error(flags); process.exit(0);
}

const directory = join(process.env.HOME, "reporter-fixture");
mkdirSync(directory, { recursive: true });
const record = (value) =>
  appendFileSync(join(directory, `${process.pid}.jsonl`), `${JSON.stringify(value)}\n`);
const mode = process.env.FAKE_REPORTER;
const deaf = mode === "deaf";
const cwd = process.cwd();

if (name === "pi") {
  const session = crypto.randomUUID();
  record({ harness: name, session, args });
  if (!deaf) {
    const handlers = new Map();
    const { default: load } = await import(args[args.indexOf("--extension") + 1]);
    load({
      on: (event, handler) => handlers.set(event, handler),
      sendUserMessage: (text, options) => record({ text, options }),
      setSessionName: (name) => record({ name }),
    });
    handlers.get("session_start")({ type: "session_start" }, {
      cwd,
      sessionManager: { getSessionId: () => session, getSessionFile: () => undefined },
      isIdle: () => true,
      // Pi reports the end of a compaction later, through the callbacks it was given.
      compact: ({ onComplete, onError }) => {
        record({ compact: true });
        setTimeout(() => mode === "uncompactable"
          ? onError(new Error("Nothing to compact")) : onComplete({}), 300);
      },
    });
  }
} else if (name === "opencode") {
  const session = `ses_fixture${process.pid}`;
  record({ harness: name, session, args });
  if (["opencode2", "opencode2slow", "interrupt-refuses"].includes(mode)) {
    const dir = dirname(process.env.CONES_OPENCODE_REPORT);
    const { default: plugin } = await import(join(dir, "tui.mjs"));
    const now = Date.now();
    let compaction, failedCompaction;
    const data = {
      session: {
        get: () => ({ id: session, location: { directory: cwd }, title: "fixture",
          time: { created: now, updated: now } }),
        message: { list: () => [], sync: async () => {} },
        permission: { list: () => [] },
        form: { list: () => [] },
        cost: () => 0,
        status: () => "idle",
      },
      on: (event, handler) => {
        if (event === "session.compaction.ended") compaction = handler;
        if (event === "session.compaction.failed") failedCompaction = handler;
        return () => {
          if (event === "session.compaction.ended") compaction = undefined;
          if (event === "session.compaction.failed") failedCompaction = undefined;
        };
      },
      listen: (handler) => { compaction = handler; return () => {}; },
    };
    await plugin.setup({
      data,
      ui: { router: { current: () => ({ type: "session", sessionID: session }) } },
      client: { session: {
        prompt: async (input) => { record(input); },
        update: async (input) => { record({ update: input }); },
        compact: async (input) => {
          record({ compact: input });
          setTimeout(() => {
            compaction?.({ data: { sessionID: session } });
            record({ compaction: "ended" });
          }, mode === "opencode2slow" ? 1200 : 300);
        },
        interrupt: async (input) => {
          if (mode === "interrupt-refuses") throw Error("interrupt refused");
          record({ interrupt: input });
        },
      } },
    });
  } else if (!deaf) {
    const config = JSON.parse(readFileSync(process.env.OPENCODE_TUI_CONFIG, "utf8"));
    const [path, options] = config.plugin.at(-1);
    const { default: plugin } = await import(path);
    const now = Date.now();
    await plugin.tui({
      state: {
        ready: true,
        session: {
          get: () => ({ id: session, directory: cwd, title: "fixture", cost: 0,
            time: { created: now, updated: now } }),
          messages: () => [{ role: "assistant", providerID: "fixture-provider",
            modelID: "fixture-model" }],
          status: () => ({ type: "idle" }),
          permission: () => [],
          question: () => [],
        },
        part: () => [],
      },
      route: { current: { name: "session", params: { sessionID: session } } },
      lifecycle: { onDispose: () => {} },
      client: { session: {
        promptAsync: async (input) => { record(input); return {}; },
        update: async (input) => { record({ update: input }); return {}; },
        abort: async (input) => { record({ abort: input }); return {}; },
        summarize: async (input) => {
          await new Promise((done) => setTimeout(done, 300));
          record({ summarize: input });
          return {};
        },
      } },
    }, options);
  }
} else {
  record({ harness: name });
}
// The reporter's timers do not hold the process open; a terminal client stays until stopped.
setInterval(() => {}, 1000);
