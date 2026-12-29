/**
 * The line on each Backends row that says what the chat's assistant and
 * workflow agents use, in every state either can be in.
 */

import assert from "node:assert/strict";
import test from "node:test";

import { credentialUse } from "../app/lib/credential-use.ts";
import { translate } from "../app/lib/i18n.ts";

/** A backend signed in to its own account, with nothing else. */
const backend = ({ workflows, credentials, ...status } = {}) => ({
  name: "claude",
  status: "connected",
  ...status,
  credentials: {
    choice: "automatic",
    available: { provided: false, own_key: false, subscription: true },
    active: "subscription",
    options: [],
    workflows: { state: "ready", source: "subscription", last4: null, ...workflows },
    ...credentials,
  },
});
const chat = (over) => ({ source: "subscription", available: true, last4: null, live: true, ...over });
const has = (active, over = {}) => ({
  active,
  available: { provided: false, own_key: false, subscription: false, [active]: true, ...over },
});

test("each state reads the same for the chat and for workflows", () => {
  const states = [
    [{}, "own_key", true, "1234", "using saved key …1234"],
    [{}, "own_key", true, null, "using a saved key"],
    [{}, "provided", true, null, "using the admin key"],
    [{ status: "connected" }, "subscription", true, null, "using its own sign-in"],
    [{ status: "connected", via: "Claude Max" }, "subscription", true, null, "using its own sign-in (Claude Max)"],
    [{ status: "signed_out" }, "subscription", false, null, "not signed in"],
    [{ status: "unknown" }, "subscription", false, null, "unknown"],
    [{}, "own_key", false, null, "chosen key not set up"],
    [{}, "provided", false, null, "chosen key not set up"],
  ];
  for (const [status, source, available, last4, words] of states) {
    const row = backend({
      ...status,
      workflows: { state: available ? "ready" : "missing", source, last4 },
      credentials: has(source, { [source]: available }),
    });
    assert.equal(credentialUse(row, null), `Workflows: ${words}.`);
    assert.equal(credentialUse(row, chat({ source, available, last4 })), `Chat: ${words}. Workflows: ${words}.`);
    assert.equal(
      credentialUse(row, chat({ source, available, last4, live: false })),
      `Chat: when it starts, ${words}. Workflows: ${words}.`,
    );
  }
});

test("a locked vault stops workflows, not the chat", () => {
  const row = backend({ workflows: { state: "locked", source: "own_key", last4: null } });
  assert.equal(
    credentialUse(row, chat()),
    "Chat: using its own sign-in. Workflows: can't start until the vault is unlocked.",
  );
});

test("an assistant an older OMAR started is unknown, and not called out of date", () => {
  assert.equal(
    credentialUse(backend(), chat({ source: null, available: false })),
    "Chat: unknown. Workflows: using its own sign-in.",
  );
});

test("a chat on another credential than its next start says it keeps it", () => {
  const keeps = " Chat keeps this until its assistant restarts.";
  const saved = { workflows: { source: "own_key", last4: "1234" }, credentials: has("own_key") };
  // The key was saved after the chat started, signed out.
  assert.equal(
    credentialUse(backend({ status: "signed_out", ...saved }), chat({ available: false })),
    `Chat: not signed in. Workflows: using saved key …1234.${keeps}`,
  );
  // The key was replaced.
  assert.equal(
    credentialUse(backend(saved), chat({ source: "own_key", last4: "9876" })),
    `Chat: using saved key …9876. Workflows: using saved key …1234.${keeps}`,
  );
  // The chosen key was not there, and now is.
  assert.equal(
    credentialUse(backend(saved), chat({ source: "own_key", available: false })),
    `Chat: chosen key not set up. Workflows: using saved key …1234.${keeps}`,
  );
  // The same key; one not running, which has nothing to keep; and signing
  // out, which a running assistant sees too.
  for (const [row, now] of [
    [backend(saved), chat({ source: "own_key", last4: "1234" })],
    [backend(saved), chat({ live: false })],
    [backend({ status: "signed_out", workflows: { state: "missing" }, credentials: { active: null } }), chat({ available: false })],
  ]) {
    assert.doesNotMatch(credentialUse(row, now), /keeps/);
  }
});

test("a backend that is not installed, or a runtime that does not say, has no line", () => {
  assert.equal(credentialUse(backend({ status: "not_installed" }), chat()), null);
  assert.equal(credentialUse({ name: "claude", status: "connected" }, chat()), null);
  assert.equal(credentialUse(backend({ credentials: { workflows: undefined } }), chat()), null);
});

test("it reads in Chinese too", () => {
  const zh = (key, values) => translate("zh", key, values);
  assert.equal(credentialUse(backend(), chat(), zh), "聊天：使用其自己的登录。 工作流：使用其自己的登录。");
});
