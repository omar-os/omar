/**
 * Keys provided where this OMAR runs (`OMAR_PROVIDED_KEYS`), against a real
 * `omar up` session and Chromium: the Backends page lists them at a glance,
 * says Claude is connected with the key provided by the admin and why it
 * can't be removed there, and offers no sign-out for it. The key's value
 * never comes back: not in any response the page receives, not in the page.
 * A fake `claude` reports the sign-in, as the real CLI does with that key.
 *
 * Needs a runtime built with the bundle in it:
 *   (cd web && npm run build:spa)
 *   cargo build --bin omar --features ui
 *   node --test tests/provided-keys-ui.test.mjs
 * Skips itself when that binary is absent or was built without the feature.
 * PROVIDED_KEYS_UI_VIDEO=dir records the browser, slowed to watch.
 */

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test, { after, before, describe } from "node:test";

import { chromium } from "@playwright/test";

const OMAR_BIN = process.env.OMAR_BIN ?? resolve("../target/debug/omar");
const VIDEO = process.env.PROVIDED_KEYS_UI_VIDEO;
// Fake values only.
const ANTHROPIC = "sk-ant-FAKE-provided-anthropic-7777";
const OPENAI = "sk-proj-FAKE-provided-openai-8888";
const VALUES = [ANTHROPIC, OPENAI];

const root = mkdtempSync(resolve(tmpdir(), "omar-provided-ui-"));
const env = { ...process.env, HOME: root, TMUX_TMPDIR: join(root, "tmux") };
delete env.TMUX;
delete env.TMUX_PANE;
for (const name of Object.keys(env)) {
  // Never the caller's own session, nor a key of its own.
  if (name.startsWith("OMAR_")) delete env[name];
  if (name.endsWith("_API_KEY") || name.endsWith("_AUTH_TOKEN") || name.endsWith("_OAUTH_TOKEN")) delete env[name];
}
env.OMAR_HOME = join(root, "omar");
mkdirSync(env.TMUX_TMPDIR);
// As whoever runs this OMAR provides them. GEMINI_API_KEY is listed but not
// set, so it is not provided.
env.ANTHROPIC_API_KEY = ANTHROPIC;
env.OPENAI_API_KEY = OPENAI;
env.OMAR_PROVIDED_KEYS = "ANTHROPIC_API_KEY,OPENAI_API_KEY,GEMINI_API_KEY";
// A fake `claude`, first on PATH: signed in with the key in its environment,
// as `claude auth status` says.
const bin = join(root, "bin");
mkdirSync(bin);
writeFileSync(
  join(bin, "claude"),
  `#!/bin/sh
case "$1" in
  --version) echo "2.1.0 (Claude Code)" ;;
  auth) [ -n "$ANTHROPIC_API_KEY" ] && echo '{"loggedIn": true, "authMethod": "api_key", "apiKeySource": "ANTHROPIC_API_KEY"}' || { echo '{"loggedIn": false}'; exit 1; } ;;
  *) exit 1 ;;
esac
`,
);
chmodSync(join(bin, "claude"), 0o755);
env.PATH = `${bin}:${env.PATH}`;

function omar(args) {
  const result = spawnSync(OMAR_BIN, args, { encoding: "utf8", env, timeout: 60_000 });
  assert.equal(result.status, 0, `omar ${args.join(" ")}: ${result.stderr}`);
  return result.stdout;
}

function bundled() {
  if (!existsSync(OMAR_BIN)) return false;
  const probe = spawnSync(OMAR_BIN, ["up", "--fg", "--ui", "--no-ea", "--port", "0"], { encoding: "utf8", env, timeout: 20_000 });
  return !`${probe.stdout}${probe.stderr}`.includes("no UI in it");
}

const AVAILABLE = bundled();

describe("keys provided where OMAR runs", { skip: AVAILABLE ? false : "no bundled runtime" }, () => {
  let browser;
  let url;
  const bodies = [];

  before(async () => {
    url = /URL:\s+(\S+)/.exec(omar(["up", "-s", "provided", "--no-ea"]))[1];
    browser = await chromium.launch(VIDEO ? { slowMo: 250 } : {});
  });

  after(async () => {
    await browser?.close();
    spawnSync(OMAR_BIN, ["down", "-s", "provided", "--force", "--timeout", "5"], { env, timeout: 30_000 });
    for (const dir of readdirSync(env.TMUX_TMPDIR)) {
      for (const socket of readdirSync(join(env.TMUX_TMPDIR, dir))) {
        spawnSync("tmux", ["-S", join(env.TMUX_TMPDIR, dir, socket), "kill-server"], { env });
      }
    }
    rmSync(root, { recursive: true, force: true });
  });

  test("the Backends page names the provided keys, never their values", async () => {
    const size = { width: 1280, height: 800 };
    const context = await browser.newContext({
      viewport: size,
      ...(VIDEO ? { recordVideo: { dir: VIDEO, size } } : {}),
    });
    const page = await context.newPage();
    page.on("response", async (response) => {
      if (!response.url().startsWith(url)) return;
      try {
        bodies.push(await response.text());
      } catch {
        // An event stream or a redirect has no body to read.
      }
    });
    await page.goto(url);
    await page.getByRole("list", { name: "Saved chats" }).getByRole("listitem").first().waitFor({ timeout: 15_000 });
    let backends = page.getByRole("dialog", { name: "Backends" });
    if (!(await backends.isVisible())) {
      await page.getByRole("button", { name: "Settings" }).click();
      await page.getByRole("menuitem", { name: "Connect backends…" }).click();
    }
    backends = page.getByRole("dialog", { name: "Backends" });
    await backends.waitFor();

    // At a glance: whose keys, not the unset one.
    const glance = backends.getByRole("note").filter({ hasText: "Your admin provided" });
    await glance.waitFor({ timeout: 30_000 });
    assert.match(await glance.innerText(), /Your admin provided: Anthropic, OpenAI\./);

    // Claude, signed in with it: said so, why it stays, and no sign-out.
    const claude = backends.locator("li").filter({ hasText: "Claude Code" });
    await claude.getByText("Connected · Provided by your admin (Anthropic)").waitFor({ timeout: 30_000 });
    await claude.getByText("Provided by your admin as ANTHROPIC_API_KEY").waitFor();
    assert.match(await claude.innerText(), /can't be removed here; an API key you save here takes its place/);
    assert.equal(await claude.getByRole("button", { name: /Disconnect|Replace/ }).count(), 0);
    if (VIDEO) await page.waitForTimeout(2500);

    const shown = `${await page.locator("body").innerText()}\n${await page.content()}`;
    for (const value of VALUES) assert.ok(!shown.includes(value), `a provided value was shown: ${value}`);
    await context.close();

    // The API names them, never their values.
    const listing = await (await fetch(`${url}/v1/agent/backends?fresh=1`)).json();
    assert.deepEqual(listing.provided, [
      { var: "ANTHROPIC_API_KEY", provider: "Anthropic" },
      { var: "OPENAI_API_KEY", provider: "OpenAI" },
    ]);
    assert.deepEqual(listing.backends.find((backend) => backend.name === "claude").provided, ["ANTHROPIC_API_KEY"]);
    bodies.push(JSON.stringify(listing));
    assert.ok(bodies.length > 5, `only ${bodies.length} responses seen`);
    for (const body of bodies) {
      for (const value of VALUES) assert.ok(!body.includes(value), `a provided value came back: ${value}`);
    }
  });
});
