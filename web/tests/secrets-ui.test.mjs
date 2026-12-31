/**
 * The Secrets page and the Backends page's API key, against a real `omar up`
 * session and Chromium. From no password: set one (the page names the
 * username, as `omar passwd` does), add a secret, rotate it, delete it with
 * a warning naming the saved workflow that reads it; store Claude's API key
 * from the Backends page, once a typo's test prompt fails (a fake `claude`
 * answers it). A value, once saved, never comes back: not in any
 * response the page receives, not in the page.
 *
 * Needs a runtime built with the bundle in it:
 *   (cd web && npm run build:spa)
 *   cargo build --bin omar --features ui
 *   node --test tests/secrets-ui.test.mjs
 * Skips itself when that binary is absent or was built without the feature.
 * SECRETS_UI_VIDEO=dir records each test's browser, slowed to watch.
 */

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir, userInfo } from "node:os";
import { join, resolve } from "node:path";
import test, { after, before, describe } from "node:test";

import { chromium } from "@playwright/test";

const OMAR_BIN = process.env.OMAR_BIN ?? resolve("../target/debug/omar");
const VIDEO = process.env.SECRETS_UI_VIDEO;
const PASSWORD = "correct horse battery";
// Fake values only.
const FIRST = "sk_test_FAKE51demoStripeKey1234";
const ROTATED = "sk_test_FAKE51demoStripeKey9876";
const BACKEND = "sk-ant-FAKE-demo-anthropic-key-5555";
// A mistyped key: its test prompt fails and it is never stored.
const TYPO = "sk-ant-FAKE-demo-anthropic-kye-5555";
const VALUES = [FIRST, ROTATED, BACKEND];

const root = mkdtempSync(resolve(tmpdir(), "omar-secrets-ui-"));
const env = { ...process.env, HOME: root, OMAR_HOME: join(root, "omar"), TMUX_TMPDIR: join(root, "tmux") };
delete env.TMUX;
delete env.TMUX_PANE;
mkdirSync(env.TMUX_TMPDIR);
// A fake `claude` answering only the key test prompt, first on PATH: it
// works with BACKEND and, like the real CLI, names any other key it rejects.
// Anything else (--version) fails, so Claude still reads as not installed.
const bin = join(root, "bin");
mkdirSync(bin);
writeFileSync(
  join(bin, "claude"),
  `#!/bin/sh
[ "$1" = "-p" ] || exit 1
[ "$ANTHROPIC_API_KEY" = "${BACKEND}" ] && { echo OK; exit 0; }
echo "Invalid API key: $ANTHROPIC_API_KEY · Fix external API key" >&2
exit 1
`,
);
chmodSync(join(bin, "claude"), 0o755);
env.PATH = `${bin}:${env.PATH}`;

function omar(args, input) {
  const result = spawnSync(OMAR_BIN, args, { encoding: "utf8", env, input, timeout: 60_000 });
  assert.equal(result.status, 0, `omar ${args.join(" ")}: ${result.stderr}`);
  return result.stdout;
}

function bundled() {
  if (!existsSync(OMAR_BIN)) return false;
  const probe = spawnSync(OMAR_BIN, ["up", "--fg", "--ui", "--no-ea", "--port", "0"], { encoding: "utf8", env, timeout: 20_000 });
  return !`${probe.stdout}${probe.stderr}`.includes("no UI in it");
}

const AVAILABLE = bundled();

/** A saved workflow whose coder reads the Stripe key from the vault. */
const PROGRAM = `// Only the coder gets the Stripe key.
team Payments[coder : Claude, reviewer : Claude] {
    timer hourly(1h, 1h)
    action change : string
    output verdict : string
    physical action go : string from Webhook("review-button")

    env STRIPE_KEY(coder) = vault("stripe/api_key")
    env STRIPE_MODE(coder, reviewer) = "test"

    task coder(hourly) -> change "Reconcile the last hour's refunds in Stripe's test mode."
    task reviewer(change) -> verdict "Review $(change)."
}

main { pay = Payments() }
`;

describe("the Secrets page", { skip: AVAILABLE ? false : "no bundled runtime" }, () => {
  let browser;
  /** The session's own address, as `omar up` prints it. */
  let url;
  /** Every response body a page received from the daemon. */
  const bodies = [];

  before(async () => {
    url = /URL:\s+(\S+)/.exec(omar(["up", "-s", "demo", "--no-ea"]))[1];
    browser = await chromium.launch(VIDEO ? { slowMo: 250 } : {});
    // The chat's workflow, saved as Mission Control's editor saves one.
    const preview = {
      protocol_version: 1, team: "Payments", sequence: 0, status: "ready", current_tag: null,
      instances: [], agents: [], ports: [], timers: [], reactions: [], edges: [],
    };
    const saved = await fetch(`${url}/v1/workflow`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        revision: 0,
        name: "Payments",
        draft: { design: { program: PROGRAM, files: {}, inputs: {}, preview }, filename: "Payments.omar", proposal_sequence: 0 },
      }),
    });
    assert.equal(saved.status, 200, await saved.text());
  });

  after(async () => {
    await browser?.close();
    spawnSync(OMAR_BIN, ["down", "-s", "demo", "--force", "--timeout", "5"], { env, timeout: 30_000 });
    // Only this test's own tmux servers, by socket.
    for (const dir of readdirSync(env.TMUX_TMPDIR)) {
      for (const socket of readdirSync(join(env.TMUX_TMPDIR, dir))) {
        spawnSync("tmux", ["-S", join(env.TMUX_TMPDIR, dir, socket), "kill-server"], { env });
      }
    }
    rmSync(root, { recursive: true, force: true });
  });

  /** A fresh browser window on the session, recording its responses. */
  async function open(name) {
    const size = { width: 1280, height: 800 };
    const context = await browser.newContext({
      viewport: size,
      ...(VIDEO ? { recordVideo: { dir: join(VIDEO, name), size } } : {}),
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
    return { context, page };
  }

  /** With no backend signed in (as on CI), Mission Control opens the Backends page first. */
  async function closeBackends(page) {
    const backends = page.getByRole("dialog", { name: "Backends" });
    await backends.waitFor({ timeout: 5_000 }).then(
      () => backends.getByRole("button", { name: "Close" }).click(),
      () => {},
    );
  }

  async function menu(page, item) {
    await page.getByRole("button", { name: "Settings" }).click();
    await page.getByRole("menuitem", { name: item }).click();
  }

  /** The page's text and every field's value: where a value could show. */
  async function shown(page) {
    const fields = await page.locator("input").evaluateAll((inputs) => inputs.map((input) => input.value));
    return `${await page.locator("body").innerText()}\n${fields.join("\n")}\n${await page.content()}`;
  }

  function assertNeverShown(text) {
    for (const value of VALUES) assert.ok(!text.includes(value), `a saved value came back: ${value}`);
  }

  test("set a password, then add, rotate and delete a secret; its value never comes back", async () => {
    const { context, page } = await open("secrets");
    await page.getByRole("list", { name: "Saved chats" }).getByRole("listitem").first().waitFor({ timeout: 15_000 });
    await closeBackends(page);
    await menu(page, "Secrets…");
    const dialog = page.getByRole("dialog", { name: "Secrets" });
    await dialog.waitFor();
    // The host caveat is always there.
    assert.match(await dialog.getByRole("note").innerText(), /Isolation holds only in the sandbox/);

    // No password yet: set one, and the page says who signs in.
    await dialog.getByLabel("New password", { exact: true }).fill(PASSWORD);
    await dialog.getByLabel("Again").fill(PASSWORD);
    await dialog.getByRole("button", { name: "Set a password" }).click();
    await dialog.getByRole("status").filter({ hasText: `username ${userInfo().username}` }).waitFor({ timeout: 30_000 });
    // This browser was signed in by it; others now need the password.
    assert.equal((await fetch(`${url}/v1/secrets`)).status, 401);

    // Add.
    await dialog.getByLabel("Name", { exact: true }).fill("stripe/api_key");
    await dialog.getByLabel("Value").fill(FIRST);
    await dialog.getByRole("button", { name: "Add" }).click();
    const row = dialog.locator('li[data-name="stripe/api_key"]');
    await row.getByText("…1234").waitFor();
    // The saved workflow that reads it is named.
    await row.getByText("Read by Payments").waitFor();
    assert.equal(await dialog.getByLabel("Value").inputValue(), "");
    assertNeverShown(await shown(page));
    if (VIDEO) await page.waitForTimeout(1500);

    // Rotate.
    await row.getByRole("button", { name: "Rotate stripe/api_key" }).click();
    await row.getByLabel("New value for stripe/api_key").fill(ROTATED);
    await row.getByRole("button", { name: "Save" }).click();
    await row.getByText("…9876").waitFor();
    assertNeverShown(await shown(page));
    if (VIDEO) await page.waitForTimeout(1500);

    // Delete: the saved workflow that reads it is named first.
    await row.getByRole("button", { name: "Delete stripe/api_key" }).click();
    await row.getByRole("alert").filter({ hasText: "Payments reads stripe/api_key" }).waitFor();
    if (VIDEO) await page.waitForTimeout(1500);
    await row.getByRole("button", { name: "Delete stripe/api_key for good" }).click();
    await dialog.getByRole("status").filter({ hasText: "Deleted stripe/api_key." }).waitFor();
    await row.waitFor({ state: "detached" });
    if (VIDEO) await page.waitForTimeout(1500);

    assertNeverShown(await shown(page));
    await context.close();
  });

  test("a webhook token is generated, shown once with its URL, replaced and deleted", async () => {
    const { context, page } = await open("webhook-tokens");
    await page.getByLabel("Username").fill(userInfo().username);
    await page.getByLabel("Password").fill(PASSWORD);
    await page.getByRole("button", { name: "Sign in" }).click();
    await page.getByRole("list", { name: "Saved chats" }).getByRole("listitem").first().waitFor({ timeout: 15_000 });
    await closeBackends(page);
    await menu(page, "Secrets…");
    const dialog = page.getByRole("dialog", { name: "Secrets" });
    const form = dialog.getByRole("form", { name: "Webhook tokens" });
    const deliver = async (token) => (await fetch(`${url}/hooks/review-button`, { method: "POST", headers: { authorization: `Bearer ${token}` }, body: "go" })).status;

    await form.getByLabel("Token name").fill("review-button");
    await form.getByRole("button", { name: "Generate" }).click();
    const row = dialog.getByRole("list", { name: "Webhook tokens" }).locator('li[data-name="webhooks/review-button"]');
    const made = row.locator(".hook-made");
    await made.waitFor();
    const first = await made.locator("code").innerText();
    assert.match(first, /^[A-Za-z0-9_-]{43}$/);
    await row.getByText(`${url}/hooks/review-button`).waitFor();
    await row.getByText("Not reachable from the internet").waitFor();
    // The saved workflow that admits it is named; no run takes it yet.
    await row.getByText("Read by Payments").waitFor();
    assert.equal(await deliver(first), 503);
    assert.equal(await deliver("wrong"), 401);
    if (VIDEO) await page.waitForTimeout(2000);

    // A name in use is refused, and the page still says why once it reloaded.
    await form.getByLabel("Token name").fill("review-button");
    await form.getByRole("button", { name: "Generate" }).click();
    await dialog.getByRole("alert").filter({ hasText: "already exists" }).waitFor();
    await page.waitForTimeout(500);
    assert.ok(await dialog.getByRole("alert").filter({ hasText: "already exists" }).isVisible());
    assert.equal(await deliver(first), 503);

    // OMAR's prefix is not part of a name.
    await form.getByLabel("Token name").fill("webhooks/review-button");
    await form.getByRole("button", { name: "Generate" }).click();
    await dialog.getByRole("alert").filter({ hasText: "write it without the prefix, 'review-button'" }).waitFor();
    assert.equal(await dialog.getByRole("list", { name: "Webhook tokens" }).getByRole("listitem").count(), 1);

    // A new token replaces it at once.
    await row.getByRole("button", { name: "Rotate webhooks/review-button" }).click();
    await row.getByRole("button", { name: "Generate a new token for webhooks/review-button" }).click();
    await page.waitForFunction((old) => {
      const code = document.querySelector(".hook-made code");
      return code && code.textContent !== old;
    }, first);
    const second = await made.locator("code").innerText();
    assert.equal(await deliver(first), 401);
    assert.equal(await deliver(second), 503);

    // GitHub: its settings page and what to enter there.
    await form.getByLabel("Caller").selectOption("github");
    await form.getByLabel("GitHub repository").fill("Omar-OS/omar");
    await form.getByRole("button", { name: "Generate" }).click();
    const repo = dialog.locator('li[data-name="webhooks/github/omar-os/omar"]');
    await repo.getByRole("link", { name: "github.com/omar-os/omar/settings/hooks/new" }).waitFor();
    await repo.getByText("application/json").waitFor();
    if (VIDEO) await page.waitForTimeout(2000);

    // Fits a phone, with room for a finger.
    await page.setViewportSize({ width: 390, height: 844 });
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), 390);
    assert.ok(await dialog.evaluate((node) => node.scrollWidth <= node.clientWidth), "the page overflows");
    for (const button of await repo.getByRole("button").all()) assert.ok((await button.boundingBox()).height >= 44);
    if (VIDEO) await page.waitForTimeout(1500);

    // Deleted: the URL answers as if it never was. No value came back.
    await repo.getByRole("button", { name: "Delete webhooks/github/omar-os/omar", exact: true }).click();
    await repo.getByRole("button", { name: "Delete webhooks/github/omar-os/omar for good" }).click();
    await repo.waitFor({ state: "detached" });
    assert.ok(!(await shown(page)).includes(second), "a token is still shown after the next action");
    for (const body of bodies) assert.ok(!body.includes(first) && !body.includes(second), "the daemon sent a token back");
    await context.close();
  });

  test("the Backends page keeps an API key in the vault as the backend's key", async () => {
    const { context, page } = await open("backend-key");
    // A new browser signs in first.
    await page.getByLabel("Username").fill(userInfo().username);
    await page.getByLabel("Password").fill(PASSWORD);
    await page.getByRole("button", { name: "Sign in" }).click();
    await page.getByRole("list", { name: "Saved chats" }).getByRole("listitem").first().waitFor({ timeout: 15_000 });
    let backends = page.getByRole("dialog", { name: "Backends" });
    if (!(await backends.isVisible())) await menu(page, "Connect backends…");
    backends = page.getByRole("dialog", { name: "Backends" });
    await backends.waitFor();
    // pi and opencode say why they take no key here.
    await backends.getByText("API keys: sign in inside pi").waitFor();

    await backends.getByRole("button", { name: "Use an API key for Claude" }).click();
    // A typo: its test prompt fails, the error says why, nothing is stored.
    const field = backends.locator('input[type="password"]');
    await field.fill(TYPO);
    await backends.getByRole("button", { name: "Save" }).click();
    await page.getByRole("alert").getByText("Invalid API key: [the key]").waitFor();
    assert.doesNotMatch(omar(["secret", "ls", "-s", "demo"]), /backends\/claude/);
    if (VIDEO) await page.waitForTimeout(1500);
    await field.fill(BACKEND);
    await backends.getByRole("button", { name: "Save" }).click();
    await backends.getByText("Claude Code's API key works").waitFor();
    await backends.getByText("My API key …5555").waitFor();
    assertNeverShown(await shown(page));
    if (VIDEO) await page.waitForTimeout(1500);
    await backends.getByRole("button", { name: "Close" }).click();

    // The Secrets page lists it as OMAR's, read-only, at the name the runtime reads.
    await menu(page, "Secrets…");
    const kept = page.getByRole("list", { name: "Kept by OMAR" });
    const row = kept.locator('li[data-name="backends/claude"]');
    await row.getByText("…5555").waitFor();
    await row.getByText("change it on the Backends page").waitFor();
    assert.equal(await row.getByRole("button").count(), 0);
    if (VIDEO) await page.waitForTimeout(2000);
    assertNeverShown(await shown(page));
    // Stored where agents' launches read it (src/grants.rs).
    assert.match(omar(["secret", "ls", "-s", "demo"]), /backends\/claude\s+…5555/);
    await context.close();

    // Nothing the daemon sent either page held a value.
    assert.ok(bodies.length > 10, `only ${bodies.length} responses seen`);
    for (const body of bodies) {
      assertNeverShown(body);
      assert.ok(!body.includes(TYPO), "the rejected key came back");
    }
  });
});
