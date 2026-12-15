/**
 * Settings' Upgrade OMAR against a real `omar up` session and Chromium, from
 * a stand-in release page (OMAR_RELEASES_URL) on this machine. A version
 * that was never released fails before anything stops: the page says why
 * and the session keeps its build. The latest release (this same omar with
 * bytes appended, so a new build) installs: the session restarts on it, and
 * the page follows through the restart, reloads and names the new build.
 *
 * Needs a runtime built with the bundle in it:
 *   (cd web && npm run build:spa)
 *   cargo build --bin omar --features ui
 *   node --test tests/upgrade-ui.test.mjs
 * Skips itself when that binary is absent or was built without the feature.
 * UPGRADE_UI_VIDEO=dir records the browser, slowed to watch.
 */

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { appendFileSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test, { after, before, describe } from "node:test";

import { chromium } from "@playwright/test";

const OMAR_BIN = process.env.OMAR_BIN ?? resolve("../target/debug/omar");
const VIDEO = process.env.UPGRADE_UI_VIDEO;
const RELEASE = "v9.9.9";

const root = mkdtempSync(resolve(tmpdir(), "omar-upgrade-ui-"));
const env = { ...process.env, HOME: root, OMAR_HOME: join(root, "omar"), TMUX_TMPDIR: join(root, "tmux") };
delete env.TMUX;
delete env.TMUX_PANE;
mkdirSync(env.TMUX_TMPDIR);
// The upgrade installs where the omar that started the session is: a copy,
// never the build under test.
const installed = join(root, "install", "omar");

function omar(args) {
  const result = spawnSync(installed, args, { encoding: "utf8", env, timeout: 60_000 });
  assert.equal(result.status, 0, `omar ${args.join(" ")}: ${result.stderr}`);
  return result.stdout;
}

function bundled() {
  if (!existsSync(OMAR_BIN)) return false;
  const probe = spawnSync(OMAR_BIN, ["serve", "--ui", "--no-ea", "--port", "0"], { encoding: "utf8", env, timeout: 20_000 });
  return !`${probe.stdout}${probe.stderr}`.includes("no UI in it");
}

const AVAILABLE = bundled();

/** The release tarball and checksums.txt that `omar upgrade` downloads. */
function publishRelease() {
  const os = { linux: "linux", darwin: "darwin" }[process.platform];
  const arch = { x64: "amd64", arm64: "arm64" }[process.arch];
  const name = `omar-${os}-${arch}.tar.gz`;
  const unpacked = join(root, "release", `omar-${os}-${arch}`);
  mkdirSync(unpacked, { recursive: true });
  copyFileSync(OMAR_BIN, join(unpacked, "omar"));
  // Trailing bytes leave the executable as it ran, but make it a new build.
  appendFileSync(join(unpacked, "omar"), `\n${RELEASE}\n`);
  const tarball = join(root, "release", name);
  const tar = spawnSync("tar", ["czf", tarball, "-C", join(root, "release"), `omar-${os}-${arch}`]);
  assert.equal(tar.status, 0);
  const bytes = readFileSync(tarball);
  const files = new Map([
    [name, bytes],
    ["checksums.txt", Buffer.from(`${createHash("sha256").update(bytes).digest("hex")}  dist/${name}\n`)],
  ]);
  return createServer((request, response) => {
    if (request.url === "/latest") {
      response.writeHead(302, { location: `/tag/${RELEASE}` }).end();
      return;
    }
    const file = request.url?.startsWith(`/download/${RELEASE}/`) && files.get(request.url.split("/").at(-1));
    if (file) response.writeHead(200, { "content-length": file.length }).end(file);
    else response.writeHead(404).end();
  });
}

describe("Upgrade OMAR", { skip: AVAILABLE ? false : "no bundled runtime" }, () => {
  let browser;
  let releases;
  /** The session's own address, as `omar up` prints it. */
  let url;

  before(async () => {
    mkdirSync(join(root, "install"));
    copyFileSync(OMAR_BIN, installed);
    releases = publishRelease();
    await new Promise((listening) => releases.listen(0, "127.0.0.1", listening));
    env.OMAR_RELEASES_URL = `http://127.0.0.1:${releases.address().port}`;
    url = /URL:\s+(\S+)/.exec(omar(["up", "-s", "demo", "--no-ea"]))[1];
    browser = await chromium.launch(VIDEO ? { slowMo: 250 } : {});
  });

  after(async () => {
    await browser?.close();
    releases?.close();
    spawnSync(installed, ["down", "-s", "demo", "--force", "--timeout", "5"], { env, timeout: 30_000 });
    // Only this test's own tmux servers, by socket.
    for (const dir of readdirSync(env.TMUX_TMPDIR)) {
      for (const socket of readdirSync(join(env.TMUX_TMPDIR, dir))) {
        spawnSync("tmux", ["-S", join(env.TMUX_TMPDIR, dir, socket), "kill-server"], { env });
      }
    }
    rmSync(root, { recursive: true, force: true });
  });

  async function build() {
    const info = await (await fetch(`${url}/v1/upgrade`)).json();
    return info.build;
  }

  async function open(name) {
    const size = { width: 1280, height: 800 };
    const context = await browser.newContext({
      viewport: size,
      ...(VIDEO ? { recordVideo: { dir: join(VIDEO, name), size } } : {}),
    });
    const page = await context.newPage();
    await page.goto(url);
    // With no backend signed in (as on CI), Mission Control opens the Backends page first.
    const backends = page.getByRole("dialog", { name: "Backends" });
    await backends.waitFor({ timeout: 5_000 }).then(
      () => backends.getByRole("button", { name: "Close" }).click(),
      () => {},
    );
    await page.getByRole("button", { name: "Settings" }).click();
    await page.getByRole("menuitem", { name: "Upgrade OMAR…" }).click();
    return { context, page, dialog: page.getByRole("dialog", { name: "Upgrade OMAR" }) };
  }

  test("a version never released fails before anything stops, and the page says why", async () => {
    const before = await build();
    const { context, page, dialog } = await open("failed");
    await dialog.getByLabel("Release version").fill("0.0.1");
    await dialog.getByRole("button", { name: "Upgrade" }).click();
    await assert.doesNotReject(
      dialog.getByRole("alert").filter({ hasText: "is v0.0.1 a published release?" }).waitFor({ timeout: 30_000 }),
    );
    // Back to the picker, and the session never stopped.
    await dialog.getByRole("button", { name: "Upgrade" }).waitFor();
    assert.equal(await build(), before);
    assert.match(readFileSync(join(env.OMAR_HOME, "upgrade.json"), "utf8"), /"stage":"failed"/);
    await page.waitForTimeout(VIDEO ? 1500 : 0);
    await context.close();
  });

  test("the latest release installs, the session restarts on it, and the page follows", async () => {
    const before = await build();
    const { context, page, dialog } = await open("latest");
    await dialog.getByRole("button", { name: "Upgrade" }).click();
    await dialog.getByRole("progressbar", { name: "Upgrade progress" }).waitFor();
    // Reloaded onto the restarted session, the page says how it went.
    const note = page.getByRole("dialog", { name: "Upgrade OMAR" }).getByRole("status").filter({ hasText: "Now running" });
    await note.waitFor({ timeout: 120_000 });
    const after = await build();
    assert.notEqual(after, before, "the session runs the new build");
    assert.match(await note.innerText(), new RegExp(`Installed ${RELEASE}.*build ${after}`));
    await page.waitForTimeout(VIDEO ? 2500 : 0);
    await context.close();
  });
});
