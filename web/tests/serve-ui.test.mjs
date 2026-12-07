/**
 * `omar serve --ui`: the daemon handing out Mission Control itself.
 *
 * The point of serving it from the daemon's own port is that the page is
 * same-origin with the API, so the address is read from the page rather than
 * chosen at launch. That is invisible to every other suite here — the browser
 * tests drive a fake over a different origin, and the Rust tests never load a
 * page — so this is where it is checked.
 *
 * Needs a runtime built with the bundle in it:
 *   (cd web && npm run build:spa)
 *   cargo build --bin omar --features ui
 *   (cd lang && lake build omarc)
 *   node --test tests/serve-ui.test.mjs
 * Skips itself when that binary is absent or was built without the feature.
 */

import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { request as httpRequest } from "node:http";
import { gunzipSync } from "node:zlib";
import { resolve } from "node:path";
import test, { after, before, describe } from "node:test";

import { chromium, expect } from "@playwright/test";

const OMAR_BIN = process.env.OMAR_BIN ?? resolve("../target/debug/omar");
const PORT = Number(process.env.SERVE_UI_PORT ?? 7356);
const ORIGIN = `http://127.0.0.1:${PORT}`;
// Serving owns durable chat/EA metadata: never write the operator's state.
const testHome = mkdtempSync(resolve(tmpdir(), "omar-serve-ui-"));
const testEnv = {
  ...process.env,
  // The run compiles its local arithmetic. Keep the installed Rust toolchain
  // and crate cache reachable while the daemon writes its own state in isolation.
  CARGO_HOME: process.env.CARGO_HOME ?? resolve(homedir(), ".cargo"),
  RUSTUP_HOME: process.env.RUSTUP_HOME ?? resolve(homedir(), ".rustup"),
  HOME: testHome,
};
after(() => rmSync(testHome, { recursive: true, force: true }));

/**
 * A binary without the feature refuses `--ui` by design, and that refusal is
 * what tells us to skip rather than fail: this suite is about what a bundled
 * build does.
 */
function bundled() {
  if (!existsSync(OMAR_BIN)) return false;
  const probe = spawnSync(OMAR_BIN, ["serve", "--ui", "--no-ea", "--port", "0"], {
    encoding: "utf8",
    env: testEnv,
    timeout: 20_000,
  });
  return !`${probe.stdout}${probe.stderr}`.includes("no UI in it");
}

const AVAILABLE = bundled();

/** A GET returning exactly what came over the wire, undecoded. */
function get(path) {
  return new Promise((settle, fail) => {
    const call = httpRequest(
      { host: "127.0.0.1", port: PORT, path, method: "GET" },
      (response) => {
        const chunks = [];
        response.on("data", (chunk) => chunks.push(chunk));
        response.on("end", () =>
          settle({
            statusCode: response.statusCode,
            headers: response.headers,
            body: Buffer.concat(chunks),
          }),
        );
      },
    );
    call.on("error", fail);
    call.end();
  });
}

describe("omar serve --ui", { skip: AVAILABLE ? false : "no bundled runtime" }, () => {
  let daemon;

  before(async () => {
    // `--no-ea` keeps this from launching an assistant in tmux: the bundle is
    // what is under test, not the agent.
    daemon = spawn(OMAR_BIN, ["serve", "--port", String(PORT), "--no-ea"], {
      stdio: "ignore",
      env: testEnv,
    });
    for (let attempt = 0; attempt < 100; attempt += 1) {
      try {
        await fetch(`${ORIGIN}/health`);
        return;
      } catch {
        await new Promise((done) => setTimeout(done, 200));
      }
    }
    throw new Error("the daemon never answered /health");
  });

  after(() => daemon?.kill());

  test("the shell is served, compressed, from the API's own port", async () => {
    const response = await fetch(ORIGIN, { headers: { "accept-encoding": "gzip" } });
    assert.equal(response.status, 200);
    assert.match(response.headers.get("content-type"), /text\/html/);
    // `fetch` decodes transparently, so the header is the assertion that these
    // bytes are stored compressed rather than compressed on the way out.
    assert.equal(response.headers.get("content-encoding"), "gzip");
    assert.match(await response.text(), /<div id="root">/);
  });

  test("the bundle is reachable and is really gzip", async () => {
    // `node:http` rather than `fetch`: it hands over the bytes on the wire
    // instead of decoding them, which is the only way to assert that what is
    // stored is compressed. It also steps around an undici crash on a large
    // gzip body followed by a connection close — a client bug, but browsers do
    // not share it and this is what the daemon actually talks to.
    const { statusCode, headers, body } = await get("/app.js");
    assert.equal(statusCode, 200);
    assert.match(headers["content-type"], /javascript/);
    assert.equal(headers["content-encoding"], "gzip");
    assert.equal(Number(headers["content-length"]), body.length);
    assert.deepEqual([...body.subarray(0, 2)], [0x1f, 0x8b], "not gzip on the wire");
    const script = gunzipSync(body);
    assert.ok(script.length > 1_000_000, `suspiciously small: ${script.length} bytes`);
    assert.match(script.subarray(0, 4096).toString("utf8"), /function|const|var/);
  });

  test("an unknown path is the shell, not a 404", async () => {
    // The client owns its routes: reloading on one must not fall through.
    const response = await fetch(`${ORIGIN}/anything/at/all`);
    assert.equal(response.status, 200);
    assert.match(response.headers.get("content-type"), /text\/html/);
  });

  test("the API is not shadowed by the bundle", async () => {
    const response = await fetch(`${ORIGIN}/v1/runs`);
    assert.equal(response.status, 200);
    assert.deepEqual(await response.json(), { runs: [] });
    const health = await fetch(`${ORIGIN}/health`);
    assert.equal((await health.json()).status, "ok");
  });

  test("the page boots live against the daemon that served it", async () => {
    const browser = await chromium.launch();
    try {
      const page = await browser.newPage();
      const errors = [];
      page.on("console", (message) => message.type() === "error" && errors.push(message.text()));
      page.on("pageerror", (error) => errors.push(`pageerror: ${error.message}`));

      await page.goto(ORIGIN, { waitUntil: "networkidle" });

      assert.equal(await page.title(), "OMAR Mission Control");
      assert.equal(await page.getByLabel("Describe a workflow").count(), 1);
      // Demo mode would mean it did not resolve its own origin as the daemon,
      // which is the entire premise of serving it from here.
      const body = await page.locator("body").innerText();
      assert.ok(!body.includes("Demo topology"), "launched in demo mode");
      // Rendered only after `/v1/agent` answered, so this is the round trip.
      await page.locator(".backend-trigger").first().waitFor({ timeout: 10_000 });
      assert.deepEqual(errors, []);
    } finally {
      await browser.close();
    }
  });

  test("the workflow waits for the current stock and the desired total before calculating a shortage", async () => {
    const program = readFileSync(new URL("../../workflows/ArtRoom.omar", import.meta.url), "utf8");
    const browser = await chromium.launch();
    try {
      const page = await browser.newPage();
      // A fresh installation can offer backend setup. This Web-only workflow
      // also runs when the operator closes that dialog without adding a backend.
      const backends = page.getByRole("dialog", { name: "Backends", exact: true });
      await page.addLocatorHandler(backends, () => backends.getByRole("button", { name: "Close", exact: true }).click());
      for (const [stock, target, expected] of [[7, 12, 5], [15, 12, 0]]) {
        const admission = await page.request.post(ORIGIN + "/v1/runs", { data: { program, filename: "ArtRoom.omar" } });
        assert.ok(admission.ok(), await admission.text());
        const runUrl = `${ORIGIN}/v1/runs/${(await admission.json()).run_id}`;
        await page.goto(ORIGIN);
        const step = page.getByRole("region", { name: "Information needed" });
        const notice = page.getByRole("status").filter({ has: page.getByRole("button", { name: "Provide information" }) });
        for (const [question, count] of [
          ["How many glue sticks are currently on the shelf?", stock],
          ["What should the total number of glue sticks be after restocking?", target],
        ]) {
          await expect(notice).toContainText(question, { timeout: 30_000 });
          await notice.getByRole("button", { name: "Provide information" }).click();
          await expect(page.getByRole("complementary", { name: "Step details" }).getByRole("heading", { level: 3, name: question, exact: true })).toBeVisible();
          const field = step.getByRole("textbox", { name: question, exact: true });
          const save = step.getByRole("button", { name: "Save and continue" });
          await expect(field).toBeEmpty();
          await expect(save).toBeDisabled();
          const panel = await (await page.request.get(runUrl + "/panel")).json();
          assert.deepEqual(panel.pending.map(item => item.prompt), [question]);
          await field.fill("1.5");
          await expect(step.getByRole("alert")).toHaveText("Enter a whole number.");
          await expect(save).toBeDisabled();
          await field.fill(String(count));
          await save.click();
        }
        await expect.poll(async () => {
          const record = await (await page.request.get(runUrl)).json();
          return { status: record.status, count: record.outputs?.["supply.to_buy"] };
        }, { timeout: 30_000 }).toEqual({ status: "completed", count: expected });
      }
    } finally {
      await browser.close();
    }
  });
});

/** Guards the other half: a build without the feature must say so. */
test("a runtime without the bundle refuses --ui and explains itself", { skip: AVAILABLE }, () => {
  if (!existsSync(OMAR_BIN)) return;
  const probe = spawnSync(OMAR_BIN, ["serve", "--ui", "--no-ea", "--port", "0"], {
    encoding: "utf8",
    env: testEnv,
    timeout: 20_000,
  });
  const said = `${probe.stdout}${probe.stderr}`;
  assert.match(said, /no UI in it/);
  assert.match(said, /--features ui/);
});
