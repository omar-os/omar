/**
 * A live run streams hundreds of diagram events a second. Fetching a snapshot
 * for each queued thousands of requests and stalled every workflow switch, so
 * a burst collapses into one fetch in flight and one trailing.
 */

import assert from "node:assert/strict";
import test from "node:test";

import { coalesce } from "../app/lib/coalesce.ts";

const tick = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

test("a burst of requests is one fetch now and one trailing, throttled", async () => {
  let calls = 0;
  let inFlight = 0;
  let overlapped = false;
  const refresh = coalesce(async () => {
    calls += 1;
    inFlight += 1;
    overlapped ||= inFlight > 1;
    await tick(20);
    inFlight -= 1;
  }, 100);
  for (let i = 0; i < 500; i += 1) refresh.request();
  assert.equal(calls, 1, "the first request starts at once");
  await tick(60);
  assert.equal(calls, 1, "the trailing one waits out the interval");
  await tick(100);
  assert.equal(calls, 2, "and then runs exactly once");
  await tick(150);
  assert.equal(calls, 2, "nothing more was asked for");
  assert.equal(overlapped, false);
  refresh.cancel();
});

test("an immediate request skips the interval but never overlaps a fetch", async () => {
  let calls = 0;
  let release;
  const refresh = coalesce(() => {
    calls += 1;
    return new Promise((resolve) => { release = resolve; });
  }, 10_000);
  refresh.request();
  refresh.request(true);
  assert.equal(calls, 1, "one fetch at a time");
  release();
  await tick(0);
  assert.equal(calls, 2, "the urgent one follows as soon as the first lands");
  release();
  refresh.cancel();
});

test("a cancelled coalescer starts nothing more", async () => {
  let calls = 0;
  const refresh = coalesce(async () => { calls += 1; }, 30);
  refresh.request();
  refresh.request();
  refresh.cancel();
  refresh.request(true);
  await tick(60);
  assert.equal(calls, 1);
});
