/**
 * Settings' Upgrade OMAR: what it asks the daemon for, and how far the
 * progress bar stands at each stage, the daemon's restart included.
 */

import assert from "node:assert/strict";
import test from "node:test";

import {
  describeBuild,
  upgradeFinished,
  upgradeProgress,
  upgradeSteps,
  upgradeTarget,
} from "../app/lib/upgrade-client.ts";

test("the picker sends latest, dev or the typed version", () => {
  assert.equal(upgradeTarget("latest", "ignored"), "latest");
  assert.equal(upgradeTarget("dev", ""), "dev");
  assert.equal(upgradeTarget("version", " 0.4.6 "), "0.4.6");
  assert.equal(upgradeTarget("version", "  "), null, "no version yet: nothing to send");
});

test("a release downloads and main builds, then both pause, install and restart", () => {
  assert.deepEqual(upgradeSteps("latest"), [
    "waiting", "resolving", "downloading", "verifying", "pausing", "installing", "restarting", "reconnecting", "done",
  ]);
  assert.deepEqual(upgradeSteps("dev").slice(0, 3), ["waiting", "building", "verifying"]);
});

test("the bar moves forward stage by stage", () => {
  const order = ["waiting", "resolving", "downloading", "verifying", "pausing", "installing", "restarting", "done"];
  const fractions = order.map((stage) => upgradeProgress({ target: "0.4.6", stage }, false).fraction);
  assert.deepEqual([...fractions].sort((a, b) => a - b), fractions);
  assert.equal(fractions.at(-1), 1);
  assert.equal(upgradeProgress({ target: "dev", stage: "building" }, false).label, "Building main from source");
  assert.equal(upgradeProgress({ target: "dev", stage: "waiting" }, false).label, "Waiting for another upgrade");
});

test("a daemon that stops answering mid-upgrade is the restart: reconnecting", () => {
  const offline = upgradeProgress({ target: "latest", stage: "restarting" }, true);
  assert.equal(offline.label, "Reconnecting");
  assert.ok(offline.fraction > upgradeProgress({ target: "latest", stage: "restarting" }, false).fraction);
  // An ended upgrade says how it ended, answering or not.
  assert.equal(upgradeProgress({ target: "latest", stage: "failed" }, true).label, "Failed");
});

test("only done and failed end an upgrade", () => {
  assert.equal(upgradeFinished({ stage: "done" }), true);
  assert.equal(upgradeFinished({ stage: "failed" }), true);
  assert.equal(upgradeFinished({ stage: "installing" }), false);
  assert.equal(upgradeFinished(null), false);
});

test("main is told apart from the release it shares a version with", () => {
  assert.equal(describeBuild({ version: "0.4.6", build: null }), "omar 0.4.6");
  assert.equal(describeBuild({ version: "0.4.6", build: "0123456789ab" }), "omar 0.4.6 (build 0123456789ab)");
});
