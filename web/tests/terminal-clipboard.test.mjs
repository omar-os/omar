/**
 * The web terminal copies what an agent sends with OSC 52, such as Claude
 * Code's sign-in link after "c to copy".
 */

import assert from "node:assert/strict";
import test from "node:test";

import { isCopyChord, isMac, osc52Text } from "../app/lib/terminal-clipboard.ts";

const link = "https://omar.example.com/oauth/authorize?code=true&state=abc";
const b64 = (text) => Buffer.from(text, "utf8").toString("base64");

test("an agent's OSC 52 copy decodes to its text", () => {
  assert.equal(osc52Text(`c;${b64(link)}`), link);
  // tmux may forward it with no selection named.
  assert.equal(osc52Text(`;${b64(link)}`), link);
  assert.equal(osc52Text(`c;${b64("héllo ✓")}`), "héllo ✓");
});

test("a clipboard query, clear or garbage copies nothing", () => {
  assert.equal(osc52Text("c;?"), null, "never answer a read of the operator's clipboard");
  assert.equal(osc52Text("c;"), null);
  assert.equal(osc52Text("not base64"), null);
  assert.equal(osc52Text("c;%%%"), null);
  assert.equal(osc52Text(`c;${Buffer.from([0xff, 0xfe]).toString("base64")}`), null);
});

const keys = (key, mods = {}) => ({
  key,
  ctrlKey: false,
  shiftKey: false,
  altKey: false,
  metaKey: false,
  ...mods,
});

test("Cmd+C copies on a Mac, Ctrl+Shift+C everywhere", () => {
  assert.equal(isCopyChord(keys("c", { metaKey: true }), true), true);
  assert.equal(isCopyChord(keys("C", { ctrlKey: true, shiftKey: true }), true), true);
  assert.equal(isCopyChord(keys("C", { ctrlKey: true, shiftKey: true }), false), true);
  // Windows has no Cmd; the Windows key must not copy.
  assert.equal(isCopyChord(keys("c", { metaKey: true }), false), false);
});

test("Ctrl+C is left to interrupt the agent", () => {
  assert.equal(isCopyChord(keys("c", { ctrlKey: true }), false), false);
  assert.equal(isCopyChord(keys("c", { ctrlKey: true }), true), false);
  assert.equal(isCopyChord(keys("c"), true), false);
  assert.equal(isCopyChord(keys("v", { metaKey: true }), true), false);
});

test("a Mac is told apart as xterm.js does", () => {
  assert.equal(isMac("MacIntel"), true);
  assert.equal(isMac("Linux x86_64"), false);
  assert.equal(isMac("Win32"), false);
});
