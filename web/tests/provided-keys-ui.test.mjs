/**
 * Keys provided where this OMAR runs (`OMAR_PROVIDED_KEYS`), against a real
 * `omar up` session and Chromium: the Backends page says, in one short
 * line, that Claude's agents run on the admin's key. The user still signs in
 * with their own subscription there (the sign-in runs without the admin's
 * key), Automatic then picks it, and the credential selector switches
 * between the admin's key and their sign-in, kept in their config. The key's
 * value never comes back: not in any response the page receives, not in
 * the page. A fake `claude` stands in for the CLI: `auth login` signs it in
 * to a subscription, and `auth status` reports that login.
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
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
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
// A fake `claude`, first on PATH. Like the real CLI, a key in its
// environment signs it in ahead of its login; `auth login` makes the login
// (a subscription) and notes whether the admin's key was in its way.
const bin = join(root, "bin");
mkdirSync(bin);
const login = join(root, "claude-login");
const seenKey = join(root, "login-saw-key");
writeFileSync(
  join(bin, "claude"),
  `#!/bin/sh
case "$1 $2" in
  --version*) echo "2.1.300 (Claude Code)" ;;
  "auth status")
    if [ -n "$ANTHROPIC_API_KEY" ]; then echo '{"loggedIn": true, "authMethod": "api_key", "apiKeySource": "ANTHROPIC_API_KEY"}'
    elif [ -f ${login} ]; then echo '{"loggedIn": true, "authMethod": "claude.ai", "subscriptionType": "max"}'
    else echo '{"loggedIn": false}'; exit 1; fi ;;
  "auth login") echo "\${ANTHROPIC_API_KEY:-none}" > ${seenKey}; sleep 2; echo "Signed in to your Claude subscription."; touch ${login} ;;
  "auth logout") rm -f ${login} ;;
  -p*) [ -n "$ANTHROPIC_API_KEY" ] || [ -f ${login} ] && echo OK ;;
  *) exit 1 ;;
esac
`,
);
chmodSync(join(bin, "claude"), 0o755);
env.PATH = `${bin}:${env.PATH}`;

/** Waits for `done()`, a few seconds at most. */
async function settled(done) {
  for (let tries = 0; tries < 50 && !done(); tries++) await new Promise((wake) => setTimeout(wake, 100));
  assert.ok(done());
}

/** Claude's credential choice, as kept in the user's config. */
function chosen() {
  const config = join(env.OMAR_HOME, "config.toml");
  if (!existsSync(config)) return undefined;
  return /^claude = "(\w+)"/m.exec(readFileSync(config, "utf8"))?.[1];
}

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

  test("the Backends page says in one line which key agents use, never its value", async () => {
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

    // Claude runs on the admin's key: one status line and a short selector,
    // the detail only in the selector's tooltip.
    const claude = backends.locator("li").filter({ hasText: "Claude Code" });
    const line = claude.locator("small").first();
    await claude.getByText("Connected · Admin key").waitFor({ timeout: 30_000 });
    const selector = claude.getByRole("combobox", { name: "Credential for Claude Code" });
    assert.equal(await selector.inputValue(), "automatic");
    assert.match(await selector.locator("option:checked").innerText(), /^Auto · Admin key$/);
    assert.match(await selector.innerText(), /My subscription · not set up/);
    assert.match(await selector.getAttribute("title"), /admin key can't be removed here/);
    await claude.getByText("Use", { exact: true }).waitFor();
    await claude.getByText("Workflows: using the admin key.").waitFor();
    const text = await claude.innerText();
    assert.doesNotMatch(text, /Your admin provided|ANTHROPIC_API_KEY|set where this OMAR runs/);
    // No admin key and only a sign-in: no selector, as before.
    const cursor = backends.locator("li").filter({ hasText: "Cursor" });
    await cursor.waitFor();
    assert.equal(await cursor.getByRole("combobox").count(), 0);
    if (VIDEO) await page.waitForTimeout(2000);
    if (VIDEO) await page.screenshot({ path: join(VIDEO, "desktop.png") });

    // The admin's key blocks nothing: the user signs in with their own
    // subscription, in a sign-in that runs without that key.
    await claude.getByRole("button", { name: "Connect Claude Code" }).click();
    // Automatic: their own sign-in now wins.
    await claude.getByText("Connected · My subscription").waitFor({ timeout: 60_000 });
    assert.equal(readFileSync(seenKey, "utf8").trim(), "none");
    assert.match(await selector.locator("option:checked").innerText(), /^Auto · My subscription$/);
    await claude.getByRole("button", { name: "Replace Claude Code's sign-in" }).waitFor();
    if (VIDEO) await page.waitForTimeout(2000);

    // Picked explicitly: the admin's key, then their subscription, then back.
    await selector.selectOption("provided");
    await claude.getByText("Connected · Admin key").waitFor();
    assert.equal(chosen(), "provided");
    if (VIDEO) await page.waitForTimeout(1500);
    await selector.selectOption("subscription");
    await claude.getByText("Connected · My subscription").waitFor();
    assert.equal(chosen(), "subscription");
    if (VIDEO) await page.waitForTimeout(1500);
    await selector.selectOption("automatic");
    await settled(() => chosen() === undefined);
    await line.getByText("Connected · My subscription").waitFor();
    await selector.selectOption("provided");
    await line.getByText("Connected · Admin key").waitFor();
    if (VIDEO) await page.waitForTimeout(2000);

    const shown = `${await page.locator("body").innerText()}\n${await page.content()}`;
    for (const value of VALUES) assert.ok(!shown.includes(value), `a provided value was shown: ${value}`);
    await context.close();

    // The API names them, never their values.
    const listing = await (await fetch(`${url}/v1/agent/backends?fresh=1`)).json();
    assert.deepEqual(listing.provided, [
      { var: "ANTHROPIC_API_KEY", provider: "Anthropic" },
      { var: "OPENAI_API_KEY", provider: "OpenAI" },
    ]);
    const listed = listing.backends.find((backend) => backend.name === "claude");
    assert.deepEqual(listed.provided, ["ANTHROPIC_API_KEY"]);
    assert.deepEqual(listed.credentials, {
      choice: "provided",
      available: { provided: true, own_key: false, subscription: true },
      active: "provided",
      options: ["automatic", "provided", "own_key", "subscription"],
      workflows: { state: "ready", source: "provided", last4: null },
    });
    bodies.push(JSON.stringify(listing));
    assert.ok(bodies.length > 5, `only ${bodies.length} responses seen`);
    for (const body of bodies) {
      for (const value of VALUES) assert.ok(!body.includes(value), `a provided value came back: ${value}`);
    }
  });

  test("on a phone the credential selector fits and is easy to tap", async () => {
    const context = await browser.newContext({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true });
    const page = await context.newPage();
    await page.goto(url);
    const backends = page.getByRole("dialog", { name: "Backends" });
    const settings = page.getByRole("button", { name: "Settings" });
    await backends.or(settings).first().waitFor({ timeout: 15_000 });
    if (!(await backends.isVisible())) {
      await settings.click();
      await page.getByRole("menuitem", { name: "Connect backends…" }).click();
    }
    const selector = backends.getByRole("combobox", { name: "Credential for Claude Code" });
    await selector.waitFor({ timeout: 30_000 });
    const box = await selector.boundingBox();
    assert.ok(box.height >= 44, `selector is ${box.height}px tall`);
    assert.ok(box.x >= 0 && box.x + box.width <= 390, `selector overflows: ${JSON.stringify(box)}`);
    const overflow = await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);
    assert.ok(overflow <= 0, `the page scrolls sideways by ${overflow}px`);
    if (VIDEO) {
      await selector.scrollIntoViewIfNeeded();
      await page.screenshot({ path: join(VIDEO, "phone.png") });
    }
    await context.close();
  });
});
