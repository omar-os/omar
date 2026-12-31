import test from "node:test";
import assert from "node:assert/strict";
import { actionBlock, enumValues } from "../app/lib/run-actions.ts";

test("a run takes events only while it executes and is reachable", () => {
  assert.equal(actionBlock("running", false), null);
  assert.equal(actionBlock("running", true), "offline");
  assert.equal(actionBlock("starting", false), "starting");
  for (const status of ["pausing", "paused"]) assert.equal(actionBlock(status, false), "paused");
  for (const status of ["stopping", "stopped", "completed", "failed", "interrupted"]) assert.equal(actionBlock(status, false), "over");
});

test("an enum's listed values are offered as choices", () => {
  assert.deepEqual(enumValues('string in ["low","high"]'), ["low", "high"]);
  assert.equal(enumValues("string"), null);
  assert.equal(enumValues("string in [broken"), null);
});
