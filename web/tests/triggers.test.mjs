import test from "node:test";
import assert from "node:assert/strict";
import { enumValues, hookBase, triggerBlock } from "../app/lib/triggers.ts";

test("a trigger works only while the run executes, on a page that may write", () => {
  const at = (status, more = {}) => triggerBlock({ status, readOnly: false, offline: false, ...more });
  assert.equal(at("running"), null);
  assert.equal(at("starting"), "starting");
  assert.equal(at("pausing"), "paused");
  assert.equal(at("paused"), "paused");
  for (const status of ["stopping", "stopped", "completed", "failed", "interrupted"]) assert.equal(at(status), "over");
  assert.equal(at("running", { offline: true }), "offline");
  assert.equal(at("running", { readOnly: true }), "viewOnly");
});

test("an enum's listed values are offered as choices", () => {
  assert.deepEqual(enumValues('string in ["low","high"]'), ["low", "high"]);
  assert.equal(enumValues("string"), null);
  assert.equal(enumValues("string in [broken"), null);
});

test("a webhook address is the public one, else a proxy's, else marked local", () => {
  const local = { public_url: null, local_url: "http://127.0.0.1:7340" };
  assert.deepEqual(hookBase({ ...local, public_url: "https://omar.example.com" }, "http://127.0.0.1:7340"),
    { base: "https://omar.example.com", reachable: true });
  assert.deepEqual(hookBase(local, "https://omar.example.com/chats/1"), { base: "https://omar.example.com", reachable: true });
  assert.deepEqual(hookBase(local, "http://127.0.0.1:7340/chats/1"), { base: "http://127.0.0.1:7340", reachable: false });
});
