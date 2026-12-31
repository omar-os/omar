/**
 * Settings' Upgrade OMAR where omar is installed read-only and the machine has
 * an upgrade service (`OMAR_UPGRADE_SERVICE_CONFIG`, normally
 * /etc/omar/upgrade-service.toml), against a real `omar up` session and
 * Chromium. A stand-in service on a Unix socket moves the session to another
 * build, or back, as a real one would; the page follows through the restart
 * and says how it ended.
 *
 * Needs a runtime built with the bundle in it:
 *   (cd web && npm run build:spa)
 *   cargo build --bin omar --features ui
 *   node --test tests/upgrade-service-ui.test.mjs
 * Skips itself when that binary is absent or was built without the feature,
 * and as root, who can write anywhere.
 * UPGRADE_UI_VIDEO=dir records the browser, slowed to watch.
 */

import assert from "node:assert/strict";
import { execFile, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { appendFileSync, chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test, { after, before, describe } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { promisify } from "node:util";

import { chromium } from "@playwright/test";

const OMAR_BIN = process.env.OMAR_BIN ?? resolve("../target/debug/omar");
const VIDEO = process.env.UPGRADE_UI_VIDEO;
const DESKTOP = { width: 1280, height: 800 };
const PHONE = { width: 390, height: 844 };
const NO_ANSWER = "the upgrade service does not answer; try again in a minute";

const root = mkdtempSync(resolve(tmpdir(), "omar-upsvc-ui-"));
const config = join(root, "upgrade-service.toml");
const socket = join(root, "upgrade.sock");
const env = {
  ...process.env,
  HOME: root,
  OMAR_HOME: join(root, "omar"),
  TMUX_TMPDIR: join(root, "tmux"),
  OMAR_UPGRADE_SERVICE_CONFIG: config,
};
delete env.TMUX;
delete env.TMUX_PANE;
mkdirSync(env.TMUX_TMPDIR);
const builds = { old: join(root, "old", "omar"), new: join(root, "new", "omar") };

function omar(args, extra = {}) {
  const result = spawnSync(builds.old, args, { encoding: "utf8", env: { ...env, ...extra }, timeout: 60_000 });
  assert.equal(result.status, 0, `omar ${args.join(" ")}: ${result.stderr}`);
  return result.stdout;
}

function bundled() {
  if (!existsSync(OMAR_BIN)) return false;
  const probe = spawnSync(OMAR_BIN, ["serve", "--ui", "--no-ea", "--port", "0"], { encoding: "utf8", env, timeout: 20_000 });
  return !`${probe.stdout}${probe.stderr}`.includes("no UI in it");
}

const SKIP = process.getuid() === 0 ? "root can write anywhere" : bundled() ? false : "no bundled runtime";

/** The stand-in: `upgrade` runs one accepted request, setting its stages. */
const service = {
  requests: [],
  refusal: null,
  status: null,
  /** Hangs up on every request, as while it restarts. */
  down: false,
  upgrade: async () => {},
};

const server = createServer(async (request, response) => {
  let body = "";
  for await (const chunk of request) body += chunk;
  service.requests.push(`${request.method} ${request.url} ${body}`);
  if (service.down) return void request.socket.destroy();
  const answer = (code, value) => {
    const text = JSON.stringify(value);
    response.writeHead(code, { "content-type": "application/json", "content-length": Buffer.byteLength(text) }).end(text);
  };
  if (request.method === "GET") return answer(200, { refusal: service.refusal, status: service.status });
  if (service.refusal) return answer(403, { error: service.refusal });
  service.status = {
    id: randomBytes(16).toString("hex"),
    target: JSON.parse(body).target,
    stage: "waiting",
    from: "v0.5.1",
    to: null,
    message: null,
    error: null,
  };
  answer(202, service.status);
  void service.upgrade().catch((error) => stage("failed", { error: `the stand-in broke: ${error}` }));
});

const stage = (name, more = {}) => Object.assign(service.status, { stage: name }, more);
const run = promisify(execFile);

/** Stop the session and start it on `build`, as the service does. */
async function restartOn(build) {
  stage("pausing", { to: "v9.9.9" });
  await run(builds.old, ["down", "-s", "demo", "--timeout", "30"], { env, timeout: 60_000 });
  stage("restarting");
  await run(builds[build], ["up", "-s", "demo", "--no-ea"], { env, timeout: 60_000 });
}

describe("Upgrade OMAR through an upgrade service", { skip: SKIP }, () => {
  let browser;
  let url;
  let view;

  before(async () => {
    for (const build of Object.values(builds)) {
      mkdirSync(join(build, ".."));
      copyFileSync(OMAR_BIN, build);
    }
    // Trailing bytes leave the executable as it ran, but make it a new build.
    appendFileSync(builds.new, "\nv9.9.9\n");
    for (const build of Object.values(builds)) chmodSync(join(build, ".."), 0o555);
    writeFileSync(config, `socket = "${socket}"\n`);
    await new Promise((listening) => server.listen(socket, listening));
    const up = omar(["up", "-s", "demo", "--no-ea", "--view-address", "127.0.0.1:0", "--json"]);
    ({ url, view_url: view } = JSON.parse(up));
    browser = await chromium.launch(VIDEO ? { slowMo: 250 } : {});
  });

  after(async () => {
    await browser?.close();
    server.close();
    for (const name of ["demo", "locked"]) {
      spawnSync(builds.old, ["down", "-s", name, "--force", "--timeout", "5"], { env, timeout: 30_000 });
    }
    // Only this test's own tmux servers, by socket.
    for (const dir of readdirSync(env.TMUX_TMPDIR)) {
      for (const socket of readdirSync(join(env.TMUX_TMPDIR, dir))) {
        spawnSync("tmux", ["-S", join(env.TMUX_TMPDIR, dir, socket), "kill-server"], { env });
      }
    }
    for (const build of Object.values(builds)) if (existsSync(build)) chmodSync(join(build, ".."), 0o755);
    rmSync(root, { recursive: true, force: true });
  });

  const get = async (base = url) => {
    const response = await fetch(`${base}/v1/upgrade`);
    return [response.status, await response.json()];
  };
  const post = async (base, body) => {
    const response = await fetch(`${base}/v1/upgrade`, { method: "POST", headers: { "content-type": "application/json" }, body });
    return [response.status, await response.json()];
  };

  async function open(name, size) {
    const context = await browser.newContext({
      viewport: size,
      ...(VIDEO ? { recordVideo: { dir: join(VIDEO, name), size } } : {}),
    });
    const page = await context.newPage();
    await page.goto(url);
    return { context, page, dialog: await show(page) };
  }

  async function show(page) {
    // With no backend signed in (as on CI), Mission Control opens the Backends page first.
    const backends = page.getByRole("dialog", { name: "Backends" });
    await backends.waitFor({ timeout: 5_000 }).then(
      () => backends.getByRole("button", { name: "Close" }).click(),
      () => {},
    );
    await page.getByRole("button", { name: "Settings" }).click();
    await page.getByRole("menuitem", { name: "Upgrade OMAR…" }).click();
    return page.getByRole("dialog", { name: "Upgrade OMAR" });
  }

  const shot = (page, name) => (VIDEO ? page.screenshot({ path: join(VIDEO, `${name}.png`) }) : undefined);

  test("a refusal is shown, and nothing can be started, on a phone too", async () => {
    service.refusal = "upgrades on this server are managed by its administrator";
    const { context, page, dialog } = await open("refused", PHONE);
    await dialog.getByText(service.refusal).waitFor({ timeout: 15_000 });
    assert.equal(await dialog.getByRole("button", { name: "Upgrade" }).isDisabled(), true);
    assert.deepEqual(await post(url, "{}"), [403, { error: service.refusal }]);
    await shot(page, "refused-phone");
    await context.close();
    service.refusal = null;
  });

  test("the service upgrades: the page waits, follows the restart and names the new build", async () => {
    const [, before] = await get();
    service.requests.length = 0;
    service.upgrade = async () => {
      await sleep(4_000);
      stage("downloading");
      await sleep(2_000);
      await restartOn("new");
      stage("done", { message: "Installed v9.9.9" });
    };
    const { context, page, dialog } = await open("done", DESKTOP);
    await dialog.getByRole("button", { name: "Upgrade" }).click();
    await dialog.getByText("Waiting for another upgrade…").waitFor({ timeout: 10_000 });
    await dialog.getByText("Downloading…").waitFor({ timeout: 10_000 });
    const note = dialog.getByRole("status").filter({ hasText: "Now running" });
    await note.waitFor({ timeout: 60_000 });
    const [, after] = await get();
    assert.notEqual(after.build, before.build, "the session runs the new build");
    assert.match(await note.innerText(), new RegExp(`Installed v9\\.9\\.9\\. Now running .*build ${after.build}`));
    assert.deepEqual(service.requests.filter((sent) => sent.startsWith("POST")), ['POST /v1/upgrade {"target":"latest"}']);
    assert.equal(existsSync(join(env.OMAR_HOME, "upgrade.json")), false, "omar upgrade never ran");
    await shot(page, "done");
    await page.waitForTimeout(VIDEO ? 2_000 : 0);
    await context.close();
  });

  test("an upgrade rolled back says so, on a phone", async () => {
    const error = "v9.9.9 did not start; rolled back to v0.5.1";
    service.upgrade = async () => {
      await sleep(3_000);
      await restartOn("old");
      stage("failed", { error });
    };
    const { context, page, dialog } = await open("rolled-back", PHONE);
    const version = dialog.getByLabel("Release version");
    await version.fill("9.9.9");
    for (const target of [version, ...(await dialog.getByRole("button").all()), ...(await dialog.locator("label").all())]) {
      const box = await target.boundingBox();
      assert.ok(box.height >= 44, `${await target.innerText()} is ${box.height}px high`);
    }
    await shot(page, "choices-phone");
    await dialog.getByRole("button", { name: "Upgrade" }).click();
    await dialog.getByText("Waiting for another upgrade…").waitFor({ timeout: 10_000 });
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), true);
    assert.equal(await dialog.evaluate((element) => element.scrollWidth <= element.clientWidth), true);
    await shot(page, "waiting-phone");
    await dialog.getByRole("alert").filter({ hasText: error }).waitFor({ timeout: 60_000 });
    assert.equal(service.status.target, "9.9.9");
    await dialog.getByRole("button", { name: "Upgrade" }).waitFor();
    await shot(page, "rolled-back-phone");
    await context.close();
  });

  test("a page reloaded while the service is away still learns how it ended", async () => {
    service.upgrade = async () => {};
    const { context, page, dialog } = await open("away", DESKTOP);
    await dialog.getByRole("button", { name: "Upgrade" }).click();
    await dialog.getByText("Waiting for another upgrade…").waitFor({ timeout: 10_000 });
    service.down = true;
    assert.deepEqual(await get(), [503, { error: NO_ANSWER }]);
    assert.deepEqual(await post(url, "{}"), [503, { error: NO_ANSWER }]);
    await page.reload();
    await dialog.getByText("Reconnecting…").waitFor({ timeout: 15_000 });
    stage("done", { message: "Installed v9.9.9" });
    service.down = false;
    await dialog.getByRole("status").filter({ hasText: "Installed v9.9.9. Now running" }).waitFor({ timeout: 15_000 });
    await context.close();
  });

  const requests = (page, method, handle) =>
    page.route("**/v1/upgrade", (route) => (route.request().method() === method ? handle(route) : route.fallback()));
  const watched = (page) => page.evaluate(() => sessionStorage.getItem("omar.upgrade"));

  test("answers slower than the polling are asked for one at a time, and a late one undoes nothing", async () => {
    service.upgrade = async () => {};
    const { context, page, dialog } = await open("late", DESKTOP);
    let asking = 0;
    let most = 0;
    let held = null;
    await requests(page, "GET", async (route) => {
      most = Math.max(most, ++asking);
      const answer = await route.fetch();
      if (held) await new Promise((release) => held.push(release));
      else await sleep(3_500);
      asking -= 1;
      await route.fulfill({ response: answer }).catch(() => {});
    });
    await dialog.getByRole("button", { name: "Upgrade" }).click();
    await dialog.getByText("Waiting for another upgrade…").waitFor();
    // While a question is out, which would have been overtaken.
    await sleep(3_000);
    stage("failed", { error: "the first failed" });
    await dialog.getByRole("alert").filter({ hasText: "the first failed" }).waitFor({ timeout: 15_000 });
    await sleep(4_000);
    assert.equal(await dialog.getByRole("button", { name: "Upgrade" }).isVisible(), true);
    assert.equal(most, 1, "one question at a time");
    assert.equal(await watched(page), null);

    // The dialog, opened again, asks; the retry starts before its answer comes.
    held = [];
    await dialog.getByRole("button", { name: "Close" }).click();
    await page.getByRole("button", { name: "Settings" }).click();
    await page.getByRole("menuitem", { name: "Upgrade OMAR…" }).click();
    while (held.length < 1) await sleep(50);
    await dialog.getByRole("button", { name: "Upgrade" }).click();
    await dialog.getByText("Waiting for another upgrade…").waitFor();
    // The next poll is held too, so nothing repairs what the late answer did.
    while (held.length < 2) await sleep(50);
    held[0]();
    await sleep(500);
    assert.equal(await dialog.getByText("Waiting for another upgrade…").isVisible(), true);
    assert.equal(await watched(page), service.status.id);
    stage("failed", { error: "the retry failed" });
    const release = held;
    held = null;
    release[1]();
    await dialog.getByRole("alert").filter({ hasText: "the retry failed" }).waitFor({ timeout: 15_000 });
    await context.close();
  });

  test("the dialog opened before the reloaded page has its answer changes nothing", async () => {
    service.upgrade = async () => {};
    const { context, page, dialog } = await open("early", DESKTOP);
    let held = null;
    await requests(page, "GET", async (route) => {
      const answer = await route.fetch();
      const lost = held ? await new Promise((release) => held.push(release)) : false;
      await (lost ? route.abort() : route.fulfill({ response: answer })).catch(() => {});
    });
    // The page asks on load, and the dialog when opened; the dialog's answer comes first.
    const reopen = async () => {
      await page.goto("about:blank");
      stage("done", { message: "Installed v9.9.9" });
      held = [];
      await page.goto(url);
      while (held.length < 1) await sleep(50);
      await show(page);
      while (held.length < 2) await sleep(50);
      const [load, opened] = held;
      held = null;
      opened();
      await dialog.getByRole("button", { name: "Upgrade" }).and(page.locator(":enabled")).waitFor();
      return load;
    };
    const begin = async () => {
      await dialog.getByRole("button", { name: "Upgrade" }).click();
      await dialog.getByText("Waiting for another upgrade…").waitFor();
    };
    await begin();
    (await reopen())(false);
    await dialog.getByRole("status").filter({ hasText: "Installed v9.9.9. Now running" }).waitFor({ timeout: 5_000 });
    assert.equal(await watched(page), null);
    // Lost, after the next upgrade was started: that one is followed.
    await begin();
    const load = await reopen();
    await begin();
    load(true);
    await sleep(4_000);
    assert.equal(await watched(page), service.status.id);
    assert.equal(await dialog.getByText("The result of your upgrade is not available").count(), 0);
    await context.close();
    stage("failed", { error: "over" });
  });

  test("an upgrade another one replaced is let go, and the page says so", async () => {
    const lost = "The result of your upgrade is not available";
    service.upgrade = async () => {};
    const { context, page, dialog } = await open("replaced", DESKTOP);
    const begin = async () => {
      await dialog.getByRole("button", { name: "Upgrade" }).click();
      await dialog.getByText("Waiting for another upgrade…").waitFor();
    };
    const other = (id, more) => ({ ...service.status, id: id.repeat(32), ...more });
    // Replaced by one that runs: followed to its end.
    await begin();
    service.status = other("b", { stage: "downloading" });
    await dialog.getByText(lost).waitFor({ timeout: 10_000 });
    await dialog.getByText("Downloading…").waitFor();
    assert.equal(await watched(page), "b".repeat(32));
    stage("failed", { error: "the other failed" });
    await dialog.getByRole("alert").filter({ hasText: "the other failed" }).waitFor({ timeout: 10_000 });
    assert.equal(await watched(page), null);
    // By one that ended: the page reloads onto the build it left, and polls no more.
    await begin();
    service.status = other("c", { stage: "done", message: "Installed v9.9.9" });
    await dialog.getByText(lost).waitFor({ timeout: 15_000 });
    await dialog.getByRole("button", { name: "Upgrade" }).waitFor();
    assert.equal(await watched(page), null);
    service.requests.length = 0;
    await sleep(3_500);
    assert.deepEqual(service.requests, []);
    await context.close();
  });

  test("the read-only view cannot upgrade but reads the state, and self_upgrade = false asks nothing", async () => {
    const managed = join(root, "managed.toml");
    writeFileSync(managed, "self_upgrade = false\n");
    const locked = JSON.parse(omar(["up", "-s", "locked", "--no-ea", "--json"], { OMAR_MANAGED_CONFIG: managed })).url;
    service.requests.length = 0;
    assert.deepEqual(await post(view, '{"target":"dev"}'), [403, { error: "read-only view" }]);
    const refusal = "upgrades on this server are managed by its administrator";
    assert.equal((await get(locked))[1].refusal, refusal);
    assert.deepEqual(await post(locked, '{"target":"dev"}'), [403, { error: refusal }]);
    assert.deepEqual(service.requests, []);
    // Reading how the last upgrade went is a view's to do, with a service as without.
    const [code, seen] = await get(view);
    assert.deepEqual([code, seen.status.id], [200, service.status.id]);
    assert.deepEqual(service.requests, ["GET /v1/upgrade "]);
  });

  test("a bad service file refuses upgrades and stops no daemon", async () => {
    writeFileSync(config, "socket = 7\n");
    omar(["down", "-s", "demo", "--timeout", "30"]);
    omar(["up", "-s", "demo", "--no-ea"]);
    const [code, info] = await get();
    assert.equal(code, 200);
    assert.match(info.refusal, /^the upgrade service is not set up correctly: invalid /);
    assert.equal(info.status, null);
    assert.deepEqual(await post(url, "{}"), [503, { error: info.refusal }]);
    // Fixed, it is used at once; gone, the refusal is the read-only install's.
    writeFileSync(config, `socket = "${socket}"\n`);
    assert.equal((await get())[1].refusal, null);
    rmSync(config);
    assert.match((await get())[1].refusal, /is not writable/);
  });
});
