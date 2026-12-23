/**
 * A dropped stream reopens itself in place: after a backoff with jitter, at
 * a URL asked afresh (so it resumes after what was seen), and at once when
 * told to, as after a sign-in.
 */

import assert from "node:assert/strict";
import test from "node:test";

import { keepOpen, reconnectNow, retryDelay } from "../app/lib/runtime-client.ts";

test("the wait doubles to a cap, jittered within its upper half", () => {
  assert.equal(retryDelay(0, () => 0), 250);
  assert.equal(retryDelay(0, () => 1), 500);
  assert.equal(retryDelay(3, () => 0), 2000);
  assert.equal(retryDelay(3, () => 1), 4000);
  assert.equal(retryDelay(30, () => 1), 5000);
  assert.equal(retryDelay(30, () => 0), 2500);
});

/** Stands in for the browser's EventSource, recording each one opened. */
class FakeSource {
  static opened = [];
  constructor(url) { this.url = url; this.closed = false; this.listeners = []; FakeSource.opened.push(this); }
  addEventListener(kind) { this.listeners.push(kind); }
  close() { this.closed = true; }
}

test("a dropped stream reopens at a fresh URL, and at once on reconnectNow", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  globalThis.EventSource = FakeSource;
  FakeSource.opened = [];
  let after = 0;
  const states = [];
  const stop = keepOpen(() => `/v1/chat/events?after=${after}`, (source) => source.addEventListener("message"), (open) => states.push(open));
  assert.equal(FakeSource.opened.length, 1);
  FakeSource.opened[0].onopen();
  after = 7;
  FakeSource.opened[0].onerror();
  assert.ok(FakeSource.opened[0].closed, "the browser's own retry is not left running");
  assert.equal(FakeSource.opened.length, 1, "waits before reopening");
  t.mock.timers.tick(500);
  assert.equal(FakeSource.opened.length, 2);
  assert.equal(FakeSource.opened[1].url, "/v1/chat/events?after=7");
  assert.deepEqual(FakeSource.opened[1].listeners, ["message"]);
  // Down again, the next wait is longer; a sign-in skips it.
  FakeSource.opened[1].onerror();
  t.mock.timers.tick(400);
  assert.equal(FakeSource.opened.length, 2);
  reconnectNow();
  assert.equal(FakeSource.opened.length, 3);
  t.mock.timers.tick(60_000);
  assert.equal(FakeSource.opened.length, 3, "the skipped retry does not fire as well");
  // And the backoff starts over: the next drop waits the shortest again.
  FakeSource.opened[2].onerror();
  t.mock.timers.tick(500);
  assert.equal(FakeSource.opened.length, 4);
  assert.deepEqual(states, [true, false, false, false]);
  stop();
  assert.ok(FakeSource.opened[3].closed);
  reconnectNow();
  assert.equal(FakeSource.opened.length, 4, "a stopped stream stays closed");
});
