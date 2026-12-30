/**
 * A dropped connection on a phone, against a real `omar up` session with a
 * password set (as one reached over `--url https://…` has): the page never
 * reloads or remounts, the chat's stream reconnects in place and catches up,
 * and the composer's draft survives a drop, a restart and a real reload.
 *
 * Needs a runtime built with the bundle in it:
 *   (cd web && npm run build:spa)
 *   cargo build --bin omar --features ui
 *   node --test tests/reconnect-ui.test.mjs
 * Skips itself when that binary is absent or was built without the feature.
 */

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { connect, createServer } from "node:net";
import { tmpdir, userInfo } from "node:os";
import { join, resolve } from "node:path";
import test, { after, before, describe } from "node:test";

import { chromium } from "@playwright/test";

const OMAR_BIN = process.env.OMAR_BIN ?? resolve("../target/debug/omar");
const PASSWORD = "correct horse battery";
const root = mkdtempSync(resolve(tmpdir(), "omar-reconnect-ui-"));
const env = { ...process.env, HOME: root, OMAR_HOME: join(root, "omar"), TMUX_TMPDIR: join(root, "tmux") };
for (const name of Object.keys(env)) if (name.startsWith("OMAR_") && name !== "OMAR_HOME") delete env[name];
delete env.TMUX;
delete env.TMUX_PANE;
mkdirSync(env.TMUX_TMPDIR);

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

/**
 * The phone's network, between it and the runtime: `up` passes everything,
 * `down` cuts every connection and refuses new ones (the browser's offline
 * mode leaves an open stream running), and `502` answers as a proxy or
 * captive portal whose upstream is gone.
 */
async function network(target) {
  let mode = "up";
  const open = new Set();
  const server = createServer((client) => {
    client.on("error", () => {});
    if (mode === "down") return client.destroy();
    if (mode === "502") {
      client.once("data", () => client.end("HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/html\r\nContent-Length: 11\r\nConnection: close\r\n\r\nBad Gateway"));
      return;
    }
    const upstream = connect(Number(target.port), target.hostname);
    const close = () => { client.destroy(); upstream.destroy(); open.delete(client); };
    open.add(client);
    upstream.on("error", close);
    client.on("close", close);
    upstream.on("close", close);
    // As a reverse proxy does, the request is addressed to the runtime
    // (Host, Origin), which refuses another origin's writes. The head comes
    // in the first chunk; one request per connection (`Connection: close`).
    client.once("data", (first) => {
      const end = first.indexOf("\r\n\r\n");
      const head = first.subarray(0, end).toString("latin1").replaceAll(`127.0.0.1:${server.address().port}`, target.host);
      upstream.write(Buffer.concat([Buffer.from(head, "latin1"), first.subarray(end)]));
      client.pipe(upstream);
    });
    upstream.pipe(client);
  });
  await new Promise((done) => server.listen(0, "127.0.0.1", done));
  return {
    url: `http://127.0.0.1:${server.address().port}`,
    set(next) {
      mode = next;
      if (next !== "up") for (const socket of open) socket.destroy();
    },
    close: () => server.close(),
  };
}

describe("a dropped connection on a phone", { skip: AVAILABLE ? false : "no bundled runtime" }, () => {
  let browser;
  let context;
  let page;
  let url;
  /** What the phone reaches the runtime through. */
  let net;
  /** Main-frame navigations since the page first loaded: a reload is one. */
  let navigations = 0;

  /** A message from another window, as the runtime records it. */
  async function sendElsewhere(text) {
    // The session's local token, rewritten by each restart.
    const token = readFileSync(join(env.OMAR_HOME, "sessions", "demo", "serve.token"), "utf8").trim();
    // No assistant runs (`--no-ea`), so the runtime says so, but keeps the message.
    await fetch(`${url}/v1/chat`, {
      method: "POST",
      headers: { "content-type": "application/json", authorization: `Bearer ${token}` },
      body: JSON.stringify({ text }),
    });
  }

  const composer = () => page.locator("textarea").first();
  const signInButton = () => page.getByRole("button", { name: "Sign in" });
  const thread = () => page.locator(".messages");

  async function signIn() {
    await page.getByLabel("Username").fill(userInfo().username);
    await page.getByLabel("Password").fill(PASSWORD);
    await signInButton().click();
  }

  /** Marks the page and the thread on screen, to tell later whether either was replaced. */
  const mark = () => page.evaluate(() => {
    window.__page = true;
    window.__thread = document.querySelector(".messages");
  });
  const sameView = () => page.evaluate(() => window.__page === true && window.__thread?.isConnected === true);

  /** Each message's words, under its "You" label. */
  const bodies = async () => (await thread().locator("article").allInnerTexts()).map((text) => text.trim().split("\n").pop());

  before(async () => {
    url = /URL:\s+(\S+)/.exec(omar(["up", "-s", "demo", "--no-ea"]))[1];
    omar(["passwd"], `${PASSWORD}\n`);
    net = await network(new URL(url));
    browser = await chromium.launch({ args: ["--disable-dev-shm-usage"] });
    // A phone: the operator's case.
    context = await browser.newContext({ viewport: { width: 390, height: 844 }, deviceScaleFactor: 3, isMobile: true, hasTouch: true });
    page = await context.newPage();
    page.on("framenavigated", (frame) => { if (frame === page.mainFrame()) navigations += 1; });
    await page.goto(net.url);
    await signIn();
    await composer().waitFor({ timeout: 15_000 });
    await page.getByRole("dialog", { name: "Backends" }).getByRole("button", { name: "Close" }).click({ timeout: 5_000 }).catch(() => {});
    await sendElsewhere("before the drop");
    await thread().getByText("before the drop").waitFor({ timeout: 15_000 });
  });

  after(async () => {
    await context?.close();
    await browser?.close();
    net?.close();
    spawnSync(OMAR_BIN, ["down", "-s", "demo", "--force", "--timeout", "5"], { env, timeout: 30_000 });
    for (const dir of readdirSync(env.TMUX_TMPDIR)) {
      for (const socket of readdirSync(join(env.TMUX_TMPDIR, dir))) {
        spawnSync("tmux", ["-S", join(env.TMUX_TMPDIR, dir, socket), "kill-server"], { env });
      }
    }
    rmSync(root, { recursive: true, force: true });
  });

  test("going offline for a few seconds and back neither reloads nor loses the draft, and catches up", async () => {
    await composer().fill("a draft typed on the train");
    await mark();
    const before = navigations;
    await context.setOffline(true);
    net.set("down");
    // Said elsewhere while this phone is offline: more than the stream
    // replays on opening (7), so it must resume after what it holds.
    const missed = Array.from({ length: 10 }, (_, n) => `in the tunnel ${n + 1}`);
    for (const text of missed) await sendElsewhere(text);
    await page.waitForTimeout(4_000);
    // Coming back, a proxy or captive portal answers the stream with an
    // error page for a moment: the browser's own EventSource gives up on it
    // for good, so only a reload would have brought the chat back.
    net.set("502");
    await context.setOffline(false);
    await page.waitForTimeout(2_000);
    net.set("up");
    await thread().getByText("in the tunnel 10").waitFor({ timeout: 15_000 });
    // The stream is back: what is said now shows.
    await sendElsewhere("after the tunnel");
    await thread().getByText("after the tunnel").waitFor({ timeout: 15_000 });
    const texts = await bodies();
    for (const text of ["before the drop", ...missed]) {
      assert.equal(texts.filter((body) => body === text).length, 1, `${text} is not shown exactly once in ${JSON.stringify(texts)}`);
    }
    assert.equal(navigations, before, "the page navigated");
    assert.ok(await sameView(), "the page or its thread was replaced");
    assert.equal(await composer().inputValue(), "a draft typed on the train");
  });

  test("a restart reconnects in place, and messages sent meanwhile show once each", async () => {
    await composer().fill("a draft across a restart");
    await mark();
    const before = navigations;
    omar(["down", "-s", "demo", "--force", "--timeout", "5"]);
    omar(["up", "-s", "demo", "--no-ea"]);
    // More than the stream replays on opening (7): it must resume after what it holds.
    const meanwhile = Array.from({ length: 10 }, (_, n) => `meanwhile ${n + 1}`);
    for (const text of meanwhile) await sendElsewhere(text);
    // A restart signs every browser out: the sign-in asks over the page.
    await signInButton().waitFor({ timeout: 20_000 });
    await signIn();
    await thread().getByText("meanwhile 10").waitFor({ timeout: 20_000 });
    const texts = await bodies();
    for (const text of [...meanwhile, "before the drop", "in the tunnel 1", "after the tunnel"]) {
      assert.equal(texts.filter((body) => body === text).length, 1, `${text} is not shown exactly once in ${JSON.stringify(texts)}`);
    }
    assert.equal(navigations, before, "the page navigated");
    assert.ok(await sameView(), "the page or its thread was replaced");
    assert.equal(await composer().inputValue(), "a draft across a restart");
  });

  test("a real reload (as a phone discarding the tab) brings the draft back, attachment too", async () => {
    await composer().fill("a draft the phone threw away");
    const picture = join(root, "sketch.png");
    // A 1x1 PNG.
    writeFileSync(picture, Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=", "base64"));
    await page.getByLabel("Attach files").setInputFiles(picture);
    // Kept once the runtime has saved it.
    await page.getByRole("list", { name: "Attached files" }).locator("li:not(.uploading)").waitFor({ timeout: 10_000 });
    await page.reload();
    await composer().waitFor({ timeout: 15_000 });
    await page.waitForFunction(() => document.querySelector("textarea")?.value === "a draft the phone threw away", null, { timeout: 10_000 });
    assert.equal(await page.getByRole("button", { name: "Remove sketch.png" }).count(), 1);
  });

  test("sending clears the stored draft", async () => {
    await composer().fill("send me");
    const stored = () => page.evaluate(() => Object.keys(localStorage).filter((key) => key.startsWith("omar-draft:")).length);
    await page.waitForFunction(() => Object.keys(localStorage).some((key) => key.startsWith("omar-draft:")));
    assert.equal(await stored(), 1);
    await page.getByRole("button", { name: "Draft workflow" }).click();
    await thread().getByText("send me").first().waitFor({ timeout: 15_000 });
    assert.equal(await stored(), 0);
    await page.reload();
    await composer().waitFor({ timeout: 15_000 });
    assert.equal(await composer().inputValue(), "");
  });
});
