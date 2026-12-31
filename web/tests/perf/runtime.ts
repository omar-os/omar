/**
 * A real `omar up --fg --ui` for the perf suite, isolated from the operator's.
 *
 * Its own HOME (so its own state, tmux server and registry), seeded with the
 * synthetic history from `chat-fixtures.mjs`, and a model-free assistant
 * (`sleep`). Every inherited `OMAR_*` variable is dropped: run from inside an
 * OMAR session they would point it at that session's state.
 */

import { spawn, type ChildProcess } from "node:child_process";
import { appendFileSync, existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, watch, writeFileSync, type FSWatcher } from "node:fs";
import { tmpdir } from "node:os";
import { resolve } from "node:path";

import { writeHistory } from "./chat-fixtures.mjs";

export const OMAR_BIN = process.env.OMAR_BIN ?? resolve(import.meta.dirname, "../../../target/debug/omar");
const SESSION = "perf";

export type Runtime = {
  origin: string;
  port: number;
  /** The session's state directory, where `chats.json` lives. */
  state: string;
  /** Times `chats.json` was replaced since the last call. */
  takeWrites(): number;
  /** Most connections to the serve port open at once since the last call. */
  takeConnections(): { max: number; opened: number };
  /**
   * Connections to the serve port open for the whole of the next 300 ms:
   * streams, not the polls every tab sends (serve closes each after its
   * response, but one in flight at a single instant would count).
   */
  heldNow(): Promise<number>;
  close(): Promise<void>;
};

function cleanEnv(home: string): Record<string, string | undefined> {
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.startsWith("OMAR")));
  return { ...env, HOME: home, TMPDIR: process.env.PERF_TMPDIR ?? env.TMPDIR };
}

/**
 * Established loopback connections whose server side is `port`, by client
 * port. Linux only; elsewhere connection counts read as zero.
 */
function connections(port: number): Set<string> {
  const open = new Set<string>();
  const hex = port.toString(16).toUpperCase().padStart(4, "0");
  for (const table of ["/proc/net/tcp", "/proc/net/tcp6"]) {
    if (!existsSync(table)) continue;
    for (const line of readFileSync(table, "utf8").split("\n").slice(1)) {
      const fields = line.trim().split(/\s+/);
      // local, remote, state; 01 is ESTABLISHED.
      if (fields.length < 4 || fields[3] !== "01") continue;
      if (fields[1].endsWith(`:${hex}`)) open.add(fields[2]);
    }
  }
  return open;
}

export async function startRuntime(port: number): Promise<Runtime> {
  if (!existsSync(OMAR_BIN)) throw new Error(`no runtime at ${OMAR_BIN}; build it with: cargo build --bin omar --features ui`);
  const home = mkdtempSync(resolve(process.env.PERF_TMPDIR ?? tmpdir(), "omar-perf-"));
  const state = resolve(home, ".omar/sessions", SESSION);
  writeHistory(state);
  const origin = `http://127.0.0.1:${port}`;
  // A model-free assistant that stays up: `omar up` fails if it exits.
  const config = resolve(home, "perf-config.toml");
  writeFileSync(config, '[agent]\ndefault_command = "sleep 86400"\n');
  const daemon: ChildProcess = spawn(
    OMAR_BIN,
    ["--config", config, "up", "-s", SESSION, "--fg", "--ui", "--port", String(port)],
    { env: cleanEnv(home) as NodeJS.ProcessEnv, cwd: home, stdio: ["ignore", "pipe", "pipe"] },
  );
  // Kept with the state (PERF_KEEP_HOME=1 keeps both) to explain a slow run.
  const logFile = resolve(home, "serve.log");
  let log = "";
  const keep = (chunk: Buffer) => { log += chunk; appendFileSync(logFile, `[${new Date().toISOString()}] ${chunk}`); };
  daemon.stdout?.on("data", keep);
  daemon.stderr?.on("data", keep);
  for (let attempt = 0; ; attempt += 1) {
    try {
      if ((await fetch(`${origin}/health`)).ok) break;
    } catch { /* not up yet */ }
    if (attempt > 150 || daemon.exitCode !== null) throw new Error(`omar up did not start:\n${log}`);
    await new Promise((done) => setTimeout(done, 200));
  }

  let writes = 0;
  const watcher: FSWatcher = watch(state, (event, file) => { if (file === "chats.json") writes += 1; });

  let seen = connections(port);
  let max = seen.size;
  let opened = 0;
  const sampler = setInterval(() => {
    const now = connections(port);
    for (const key of now) if (!seen.has(key)) opened += 1;
    max = Math.max(max, now.size);
    seen = now;
  }, 5);

  return {
    origin,
    port,
    state,
    takeWrites() { const value = writes; writes = 0; return value; },
    async heldNow() {
      let held = connections(port);
      for (let sample = 0; sample < 30; sample += 1) {
        await new Promise((done) => setTimeout(done, 10));
        const now = connections(port);
        held = new Set([...held].filter((client) => now.has(client)));
      }
      return held.size;
    },
    takeConnections() {
      const value = { max, opened };
      seen = connections(port);
      max = seen.size;
      opened = 0;
      return value;
    },
    async close() {
      clearInterval(sampler);
      watcher.close();
      const exited = new Promise((done) => daemon.once("exit", done));
      daemon.kill("SIGTERM");
      await Promise.race([exited, new Promise((done) => setTimeout(done, 5000))]);
      if (daemon.exitCode === null) daemon.kill("SIGKILL");
      if (!process.env.PERF_KEEP_HOME) rmSync(home, { recursive: true, force: true });
    },
  };
}

/** The serve token handed to the assistant of OMAR agent `ea`. */
export function assistantToken(runtime: Runtime, ea: number): string | null {
  const walk = (dir: string): string[] => readdirSync(dir, { withFileTypes: true }).flatMap((entry) =>
    entry.isDirectory() ? walk(resolve(dir, entry.name)) : entry.name.endsWith(".json") ? [resolve(dir, entry.name)] : []);
  for (const file of walk(resolve(runtime.state, "mcp"))) {
    try {
      const context = JSON.parse(readFileSync(file, "utf8"));
      if (context.ea_id === ea && context.serve?.token) return context.serve.token;
    } catch { /* not a context file */ }
  }
  return null;
}
