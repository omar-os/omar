/**
 * Mission Control under an administrator's policy (`OMAR_MANAGED_CONFIG`,
 * normally /etc/omar/managed.toml), against a real `omar up` session: the
 * notice is a banner before and after sign-in, on a phone too, and Upgrade
 * OMAR says upgrades are the administrator's and cannot be started.
 *
 * Needs a runtime built with the bundle in it:
 *   (cd web && npm run build:spa)
 *   cargo build --bin omar --features ui
 *   node --test tests/managed-ui.test.mjs
 * Skips itself when that binary is absent or was built without the feature.
 * MANAGED_UI_VIDEO=dir records the browser, slowed to watch.
 */

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir, userInfo } from "node:os";
import { join, resolve } from "node:path";
import test, { after, before, describe } from "node:test";

import { chromium } from "@playwright/test";

const OMAR_BIN = process.env.OMAR_BIN ?? resolve("../target/debug/omar");
const VIDEO = process.env.MANAGED_UI_VIDEO;
const PASSWORD = "correct horse battery";
const NOTICE = "The administrator of this server can read your chats.";
const REFUSAL = "upgrades on this server are managed by its administrator";
const root = mkdtempSync(resolve(tmpdir(), "omar-managed-ui-"));
const env = {
  ...process.env,
  HOME: root,
  OMAR_HOME: join(root, "omar"),
  TMUX_TMPDIR: join(root, "tmux"),
  OMAR_MANAGED_CONFIG: join(root, "managed.toml"),
};
delete env.TMUX;
delete env.TMUX_PANE;
mkdirSync(env.TMUX_TMPDIR);
writeFileSync(env.OMAR_MANAGED_CONFIG, `require_password = true\nself_upgrade = false\nnotice = "${NOTICE}"\n`);

function omar(args, input) {
  const result = spawnSync(OMAR_BIN, args, { encoding: "utf8", env, input, timeout: 60_000 });
  assert.equal(result.status, 0, `omar ${args.join(" ")}: ${result.stderr}`);
  return result.stdout;
}

function bundled() {
  if (!existsSync(OMAR_BIN)) return false;
  // Without the policy, which would refuse to start before the UI is checked.
  const open = { ...env };
  delete open.OMAR_MANAGED_CONFIG;
  const probe = spawnSync(OMAR_BIN, ["serve", "--ui", "--no-ea", "--port", "0"], { encoding: "utf8", env: open, timeout: 20_000 });
  return !`${probe.stdout}${probe.stderr}`.includes("no UI in it");
}

const AVAILABLE = bundled();

async function closeBackends(page) {
  const backends = page.getByRole("dialog", { name: "Backends" });
  await backends.waitFor({ timeout: 5_000 }).then(
    () => backends.getByRole("button", { name: "Close" }).click(),
    () => {},
  );
}

describe("a managed server", { skip: AVAILABLE ? false : "no bundled runtime" }, () => {
  let browser;
  let url;

  before(async () => {
    omar(["passwd"], `${PASSWORD}\n`);
    url = /URL:\s+(\S+)/.exec(omar(["up", "-s", "demo", "--no-ea"]))[1];
    browser = await chromium.launch(VIDEO ? { slowMo: 200 } : {});
  });

  after(async () => {
    await browser?.close();
    spawnSync(OMAR_BIN, ["down", "-s", "demo", "--force", "--timeout", "5"], { env, timeout: 30_000 });
    for (const dir of readdirSync(env.TMUX_TMPDIR)) {
      for (const socket of readdirSync(join(env.TMUX_TMPDIR, dir))) {
        spawnSync("tmux", ["-S", join(env.TMUX_TMPDIR, dir, socket), "kill-server"], { env });
      }
    }
    rmSync(root, { recursive: true, force: true });
  });

  async function open(size) {
    const context = await browser.newContext({ viewport: size, ...(VIDEO ? { recordVideo: { dir: VIDEO, size } } : {}) });
    const page = await context.newPage();
    await page.goto(url);
    return { context, page, notice: page.getByRole("note", { name: "Notice from this server's administrator" }) };
  }

  async function signIn(page) {
    await page.getByLabel("Username").fill(userInfo().username);
    await page.getByLabel("Password").fill(PASSWORD);
    await page.getByRole("button", { name: "Sign in" }).click();
    await page.getByRole("button", { name: "Settings" }).waitFor({ timeout: 15_000 });
    await closeBackends(page);
  }

  test("the notice is shown before and after sign-in, and upgrades are refused", async () => {
    const { context, page, notice } = await open({ width: 1280, height: 800 });
    await page.getByRole("button", { name: "Sign in" }).waitFor({ timeout: 15_000 });
    assert.equal(await notice.innerText(), NOTICE);
    await signIn(page);
    assert.equal(await notice.innerText(), NOTICE);

    await page.getByRole("button", { name: "Settings" }).click();
    await page.getByRole("menuitem", { name: "Upgrade OMAR…" }).click();
    const dialog = page.getByRole("dialog", { name: "Upgrade OMAR" });
    await dialog.getByText(REFUSAL).waitFor({ timeout: 15_000 });
    assert.equal(await dialog.getByRole("button", { name: "Upgrade" }).isDisabled(), true);
    // The API refuses too, whatever the page shows.
    const refused = await page.evaluate(() =>
      fetch("/v1/upgrade", { method: "POST", headers: { "content-type": "application/json" }, body: '{"target":"latest"}' })
        .then(async (response) => [response.status, (await response.json()).error]),
    );
    assert.deepEqual(refused, [403, REFUSAL]);
    if (VIDEO) await page.waitForTimeout(1500);
    await context.close();
  });

  test("on a phone the notice wraps and the page below still fits", async () => {
    const { context, page, notice } = await open({ width: 390, height: 844 });
    await page.getByRole("button", { name: "Sign in" }).waitFor({ timeout: 15_000 });
    const noWiderThanTheScreen = () => page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth);
    assert.equal(await noWiderThanTheScreen(), true);
    const box = await notice.boundingBox();
    assert.ok(box && box.x >= 0 && box.width <= 390 && box.y === 0, JSON.stringify(box));
    await signIn(page);
    assert.equal(await notice.isVisible(), true);
    assert.equal(await noWiderThanTheScreen(), true);
    // The studio takes the rest of the viewport, below the notice.
    const shell = await page.locator(".studio-shell").boundingBox();
    const after = await notice.boundingBox();
    assert.ok(shell && after && shell.y >= after.y + after.height - 1 && shell.y + shell.height <= 845, JSON.stringify({ shell, after }));
    if (VIDEO) await page.waitForTimeout(1500);
    await context.close();
  });
});
