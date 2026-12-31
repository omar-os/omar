/**
 * What the Secrets page says of a secret it can never show: its last four,
 * when it was set, where OMAR's own entries are changed, and what deleting
 * one that saved workflows read would break.
 */

import assert from "node:assert/strict";
import test from "node:test";

import { backendKeyNote, deleteWarning, describeChanged, hint, hookEntry, hookUrl, managedNote, newToken } from "../app/lib/secrets-client.ts";

test("a secret is hinted at by its last four, a short one not at all", () => {
  assert.equal(hint({ last4: "1234" }), "…1234");
  assert.equal(hint({ last4: null }), "(short)");
});

test("when a secret was set reads plainly", () => {
  const now = Date.UTC(2026, 11, 12, 12, 0, 0);
  const at = (secondsAgo) => Math.floor(now / 1000) - secondsAgo;
  assert.equal(describeChanged(null, now), "—");
  assert.equal(describeChanged(at(5), now), "just now");
  assert.equal(describeChanged(at(5 * 60), now), "5 min ago");
  assert.equal(describeChanged(at(3 * 3600), now), "3 h ago");
  assert.equal(describeChanged(at(40 * 86_400), now), "2026-11-02");
});

test("deleting a secret warns only when a saved workflow reads it", () => {
  assert.equal(deleteWarning({ name: "stripe/api_key", workflows: [] }), null);
  assert.equal(
    deleteWarning({
      name: "stripe/api_key",
      workflows: [
        { name: "Payments", chat: "a", chatTitle: "Refunds" },
        { name: "Payments", chat: "a", chatTitle: "Refunds" },
      ],
    }),
    "Payments reads stripe/api_key: it will not start until it is stored again.",
  );
  assert.equal(
    deleteWarning({
      name: "k",
      workflows: [
        { name: "A", chat: "1", chatTitle: "" },
        { name: "B", chat: "2", chatTitle: "" },
        { name: "C", chat: "3", chatTitle: "" },
      ],
    }),
    "A, B and C read k: they will not start until it is stored again.",
  );
});

test("OMAR's own entries say where they are changed", () => {
  assert.match(managedNote("backends"), /Backends page/);
  assert.match(managedNote("slack"), /omar messaging slack login/);
  assert.equal(managedNote(null), null);
});

test("a saved backend key says whether its test prompt answered", () => {
  assert.equal(
    backendKeyNote("Claude", { saved: "backends/claude" }),
    "Claude's API key works: its test prompt answered. Saved in the vault.",
  );
  assert.equal(
    backendKeyNote("Claude", { saved: "backends/claude", untested: "no answer within 90s" }),
    "Saved Claude's API key in the vault, but could not test it: no answer within 90s",
  );
});

test("a webhook's URL is the public one, else a proxy's, else marked local", () => {
  const local = { publicUrl: null, localUrl: "http://127.0.0.1:7340", reachable: false };
  const path = "/hooks/review-button";
  const at = (address, page) => hookUrl(address, page, path);
  const open = { ...local, publicUrl: "https://omar.example.com", reachable: true };
  assert.deepEqual(at(open, "http://127.0.0.1:7340"), { url: `https://omar.example.com${path}`, reachable: true });
  // The daemon knows this one is private, whatever page asks.
  const lan = { ...local, publicUrl: "https://192.168.1.5" };
  assert.deepEqual(at(lan, "https://192.168.1.5"), { url: `https://192.168.1.5${path}`, reachable: false });
  assert.deepEqual(at(local, "https://omar.example.com/chats/1"), { url: `https://omar.example.com${path}`, reachable: true });
  assert.deepEqual(at(local, "http://127.0.0.1:7340/chats/1"), { url: `http://127.0.0.1:7340${path}`, reachable: false });
});

test("a webhook token is stored under its source's name, long and new each time", () => {
  assert.equal(hookEntry("any", " review-button "), "webhooks/review-button");
  assert.equal(hookEntry("github", "Omar-OS/omar"), "webhooks/github/omar-os/omar");
  assert.match(newToken(), /^[A-Za-z0-9_-]{43}$/);
  assert.notEqual(newToken(), newToken());
});
