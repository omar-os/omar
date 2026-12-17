/**
 * What the inspector says OMAR sets in an agent's environment: grants by
 * name, a literal's value, a vault entry's name and never a vault value, and
 * the agent's own backend sign-in, which needs no `env` line.
 */

import assert from "node:assert/strict";
import test from "node:test";

import { environmentLines } from "../app/lib/protocol.ts";

test("an agent's grants are listed by name, vault entries without values", () => {
  assert.deepEqual(
    environmentLines({
      backend: "Claude",
      env: [
        { name: "STRIPE_KEY", vault: "stripe/api_key" },
        { name: "STRIPE_MODE", value: "test" },
      ],
    }),
    [
      "STRIPE_KEY ← vault stripe/api_key (secret)",
      'STRIPE_MODE = "test"',
      "Claude sign-in: its own, implicit; no other backend's key",
    ],
  );
});

test("an agent with no grants still shows its implicit sign-in", () => {
  assert.deepEqual(environmentLines({ backend: "Codex", env: [] }), [
    "Codex sign-in: its own, implicit; no other backend's key",
  ]);
});
