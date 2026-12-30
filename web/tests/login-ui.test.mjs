/**
 * The login screen, against a real `omar up` session. With no password set,
 * Mission Control opens as before. Once root has one (`omar passwd`) every
 * browser, this machine's too, signs in as the Linux account running the
 * daemon, which the login screen fills in (and only that name); signing in unlocks the
 * session's vault; `omar passwd` again signs every browser out and locks it.
 *
 * Needs a runtime built with the bundle in it:
 *   (cd web && npm run build:spa)
 *   cargo build --bin omar --features ui
 *   node --test tests/login-ui.test.mjs
 * Skips itself when that binary is absent or was built without the feature.
 * LOGIN_UI_VIDEO=dir records the browser, slowed to watch.
 */

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync } from "node:fs";
import { tmpdir, userInfo } from "node:os";
import { join, resolve } from "node:path";
import test, { after, before, describe } from "node:test";

import { chromium } from "@playwright/test";

const OMAR_BIN = process.env.OMAR_BIN ?? resolve("../target/debug/omar");
const VIDEO = process.env.LOGIN_UI_VIDEO;
const PASSWORD = "correct horse battery";
const NEW_PASSWORD = "a different one";
/** This Linux account, by uid as the daemon finds it. */
const ACCOUNT = userInfo().username;
const root = mkdtempSync(resolve(tmpdir(), "omar-login-ui-"));
const env = { ...process.env, HOME: root, OMAR_HOME: join(root, "omar"), TMUX_TMPDIR: join(root, "tmux") };
delete env.TMUX;
delete env.TMUX_PANE;
mkdirSync(env.TMUX_TMPDIR);

function omar(args, input) {
  const result = spawnSync(OMAR_BIN, args, { encoding: "utf8", env, input, timeout: 60_000 });
  assert.equal(result.status, 0, `omar ${args.join(" ")}: ${result.stderr}`);
  return result.stdout;
}

/** Whether session demo's vault is unlocked: `omar secret ls` says. */
function unlocked() {
  return spawnSync(OMAR_BIN, ["secret", "ls", "-s", "demo"], { encoding: "utf8", env, timeout: 30_000 }).status === 0;
}

function bundled() {
  if (!existsSync(OMAR_BIN)) return false;
  const probe = spawnSync(OMAR_BIN, ["up", "--fg", "--ui", "--no-ea", "--port", "0"], { encoding: "utf8", env, timeout: 20_000 });
  return !`${probe.stdout}${probe.stderr}`.includes("no UI in it");
}

const AVAILABLE = bundled();

/** With no backend signed in (as on CI), Mission Control opens the Backends
    page first; close it. */
async function closeBackends(page) {
  const backends = page.getByRole("dialog", { name: "Backends" });
  await backends.waitFor({ timeout: 5_000 }).then(
    () => backends.getByRole("button", { name: "Close" }).click(),
    () => {},
  );
}

describe("the login screen", { skip: AVAILABLE ? false : "no bundled runtime" }, () => {
  let browser;
  let context;
  let page;
  /** The session's own address, as `omar up` prints it. */
  let url;

  before(async () => {
    url = /URL:\s+(\S+)/.exec(omar(["up", "-s", "demo", "--no-ea"]))[1];
    browser = await chromium.launch(VIDEO ? { slowMo: 200 } : {});
    const size = { width: 1280, height: 800 };
    context = await browser.newContext({ viewport: size, ...(VIDEO ? { recordVideo: { dir: VIDEO, size } } : {}) });
    page = await context.newPage();
  });

  after(async () => {
    await context?.close();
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

  const workflows = () => page.getByRole("list", { name: "Saved chats" });
  const signInButton = () => page.getByRole("button", { name: "Sign in" });

  /** A request from the page itself, with its cookie, as Mission Control makes them. */
  const status = () => page.evaluate(() => fetch("/v1/chats").then((response) => response.status));

  async function signIn(password, user = ACCOUNT) {
    await page.getByLabel("Username").fill(user);
    await page.getByLabel("Password").fill(password);
    await signInButton().click();
  }

  test("with no password, Mission Control opens as before", async () => {
    assert.deepEqual(await (await fetch(`${url}/auth/me`)).json(), { user: null, password: false });
    assert.equal((await fetch(`${url}/v1/chats`)).status, 200);
    await page.goto(url);
    await workflows().getByRole("listitem").first().waitFor({ timeout: 15_000 });
    await closeBackends(page);
    assert.equal(await signInButton().count(), 0);
  });

  test("once a password is set, the open page asks for it, and only it unlocks", async () => {
    const set = omar(["passwd"], `${PASSWORD}\n`);
    // Setting the password tells the username: this account's.
    assert.ok(set.includes(`username ${ACCOUNT} `), set);
    // The page notices by itself, with the username filled in and the
    // password to type.
    await signInButton().waitFor({ timeout: 15_000 });
    assert.equal(await page.getByLabel("Username").inputValue(), ACCOUNT);
    assert.equal(await page.evaluate(() => document.activeElement?.getAttribute("name")), "password");
    // Before sign-in the daemon tells that name and nothing else; a wrong
    // username and a wrong password get the same answer.
    assert.deepEqual(await (await fetch(`${url}/auth/me`)).json(), { error: "sign in", user: ACCOUNT });
    const refusal = async (user) => {
      const response = await fetch(`${url}/auth/login`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ user, password: "not the password" }),
      });
      return [response.status, await response.text()];
    };
    assert.deepEqual(await refusal("admin"), await refusal("root"));
    assert.equal((await fetch(`${url}/v1/chats`)).status, 401);
    // A local tool holding the session's token still gets through.
    const token = readFileSync(join(env.OMAR_HOME, "sessions", "demo", "serve.token"), "utf8");
    assert.equal((await fetch(`${url}/v1/chats`, { headers: { authorization: `Bearer ${token}` } })).status, 200);
    assert.equal((await fetch(`${url}/v1/chats`, { headers: { authorization: "Bearer forged" } })).status, 401);

    await signIn("not the password");
    await page.getByRole("alert").filter({ hasText: "wrong username or password" }).waitFor();
    // The right password under another name is refused too: `root` as well,
    // unless the daemon runs as root.
    const refused = page.waitForResponse((response) => response.url().endsWith("/auth/login"));
    await signIn(PASSWORD, ACCOUNT === "root" ? "admin" : "root");
    assert.equal((await refused).status(), 401);
    await page.getByRole("alert").filter({ hasText: "wrong username or password" }).waitFor();
    assert.equal(unlocked(), false);
    await signIn(PASSWORD);
    await workflows().getByRole("listitem").first().waitFor({ timeout: 15_000 });
    await closeBackends(page);
    // Signing in unlocked the session's vault.
    assert.equal(unlocked(), true);
    // The cookie is the browser's only: HttpOnly, Secure, SameSite=Strict.
    const [cookie] = (await context.cookies()).filter((c) => c.name.startsWith("omar_login_"));
    assert.ok(cookie && cookie.httpOnly && cookie.secure && cookie.sameSite === "Strict", JSON.stringify(cookie));
    assert.equal(await status(), 200);
  });

  test("a new password signs the browser out and locks the vault", async () => {
    omar(["passwd"], `${PASSWORD}\n${NEW_PASSWORD}\n`);
    await signInButton().waitFor({ timeout: 15_000 });
    assert.equal(await status(), 401);
    assert.equal(unlocked(), false);
    await signIn(PASSWORD);
    await page.getByRole("alert").filter({ hasText: "wrong username or password" }).waitFor();
    await signIn(NEW_PASSWORD);
    await workflows().getByRole("listitem").first().waitFor({ timeout: 15_000 });
    await closeBackends(page);
    assert.equal(unlocked(), true);
  });

  test("signing out ends the sign-in", async () => {
    await page.getByRole("button", { name: "Settings" }).click();
    await page.getByRole("menuitem", { name: "Sign out" }).click();
    await signInButton().waitFor();
    assert.equal(await status(), 401);
    if (VIDEO) await page.waitForTimeout(1500);
  });

  test("five wrong passwords make everyone wait a minute", async () => {
    const attempt = (password) => fetch(`${url}/auth/login`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ user: ACCOUNT, password }),
    });
    for (let tries = 0; tries < 5; tries += 1) assert.equal((await attempt("wrong")).status, 401);
    const locked = await attempt(NEW_PASSWORD);
    assert.equal(locked.status, 429);
    assert.match((await locked.json()).error, /try again in \d+s/);
  });
});
