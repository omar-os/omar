/**
 * The workflow list is drawn from the browser's last copy while the server's
 * answer loads. That copy is capped and keeps only what a list row renders.
 */

import assert from "node:assert/strict";
import test from "node:test";

const store = new Map();
globalThis.localStorage = {
  getItem: (key) => store.get(key) ?? null,
  setItem: (key, value) => store.set(key, String(value)),
  removeItem: (key) => store.delete(key),
};

const { cacheChats, cachedChats } = await import("../app/lib/chat-list-cache.ts");

const chat = (n) => ({
  id: `chat-${n}`, title: `Workflow ${n}`, created_at: 1, updated_at: n, message_count: 2, ea_id: null,
  workflow_name: null, busy: false, awaiting_input: false,
  run: { run_id: `run-${n}`, team: "flow", status: "finished", diagram_address: "omar://x", started_at: 1, activity_at: 2, finished_at: 3,
    error: "secret path /home/alice", outputs: { report: "private" }, state: { token: "private" } },
});

test("keeps the newest 100 workflows, without run outputs or state", () => {
  cacheChats("http://omar.example.com/", Array.from({ length: 150 }, (_, n) => chat(n)));
  const saved = store.get("omar:chat-list:http://omar.example.com");
  assert.ok(saved);
  assert.doesNotMatch(saved, /private|alice|omar:\/\/x/);
  const list = cachedChats("http://omar.example.com/");
  assert.equal(list.length, 100);
  assert.equal(list[0].id, "chat-149");
  assert.deepEqual(list[0].run, { run_id: "run-149", team: "flow", status: "finished", diagram_address: null, started_at: 1, activity_at: 2, finished_at: 3, error: null });
});

test("a malformed or missing copy is ignored", () => {
  store.set("omar:chat-list:http://other.example.com", JSON.stringify([{ id: 1 }]));
  assert.equal(cachedChats("http://other.example.com"), null);
  assert.equal(cachedChats("http://none.example.com"), null);
});

test("keeps the main chat first, however old", () => {
  const main = { ...chat(0), id: "main", title: "OMAR", main: true, run: null };
  cacheChats("http://main.example.com", [...Array.from({ length: 150 }, (_, n) => chat(n + 1)), main]);
  const list = cachedChats("http://main.example.com");
  assert.equal(list.length, 100);
  assert.equal(list[0].id, "main");
  assert.equal(list[0].main, true);
  assert.equal(list[1].main, false);
});
