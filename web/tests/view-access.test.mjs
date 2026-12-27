/**
 * A view port: same pages, no writes. The client learns which it is talking to
 * from `/health`, and reaches a run's diagram through the port's relay.
 */

import assert from "node:assert/strict";
import test from "node:test";

import { startFakeServe } from "./fake-serve.mjs";
import { checkServeHealth, diagramUrlFor, fetchDiagram } from "../app/lib/runtime-client.ts";

const record = {
  run_id: "run/1",
  team: "ReviewFlow",
  status: "running",
  diagram_address: "127.0.0.1:4100",
  started_at: 0,
  finished_at: null,
  error: null,
};

async function healthWith(body) {
  const original = globalThis.fetch;
  globalThis.fetch = async () => Response.json(body);
  try {
    return await checkServeHealth("http://127.0.0.1:1");
  } finally {
    globalThis.fetch = original;
  }
}

test("health without an access field is full access", async () => {
  assert.deepEqual(await healthWith({ status: "ok", protocol_version: 1 }), { ok: true, access: "full" });
  assert.deepEqual(await healthWith({ status: "ok", protocol_version: 1, access: "full" }), { ok: true, access: "full" });
  assert.deepEqual(await healthWith({ status: "ok", protocol_version: 1, access: "view" }), { ok: true, access: "view" });
});

test("a view is credentialed only when health says so", async () => {
  const view = { status: "ok", protocol_version: 1, access: "view" };
  assert.deepEqual(await healthWith({ ...view, credentialed: true }), { ok: true, access: "view", credentialed: true });
  // What an older build, the public port or anything unclear answers is not.
  for (const credentialed of [undefined, false, null, "true", 1]) {
    assert.deepEqual(await healthWith({ ...view, credentialed }), { ok: true, access: "view" });
  }
});

test("a run's diagram is reached through serve's relay", () => {
  assert.equal(
    diagramUrlFor(record, "http://viewer.example:8080/chats/abc/"),
    "http://viewer.example:8080/chats/abc/v1/runs/run%2F1/diagram",
  );
  // The relay forwards to the diagram server, so there has to be one.
  assert.throws(() => diagramUrlFor({ ...record, diagram_address: null }, "http://viewer.example"));
});

test("the fake's view port refuses writes and relays the diagram", async () => {
  const fake = await startFakeServe({ stepMs: 20, viewPort: 0 });
  try {
    assert.deepEqual(await checkServeHealth(fake.url), { ok: true, access: "full" });
    assert.deepEqual(await checkServeHealth(fake.viewUrl), { ok: true, access: "view" });
    const admitted = await fetch(`${fake.url}/v1/runs`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ program: "main ReviewFlow {}", inputs: {} }),
    });
    const run = await admitted.json();
    for (const [path, init] of [
      ["/v1/runs", { method: "POST", body: "{}" }],
      ["/v1/chats", { method: "POST", body: "{}" }],
      [`/v1/runs/${run.run_id}/panel`, {}],
      ["/v1/workspaces/anything", {}],
      ["/v1/usage", {}],
      ["/v1/secrets", {}],
    ]) {
      const response = await fetch(`${fake.viewUrl}${path}`, init);
      assert.equal(response.status, 403, path);
      assert.deepEqual(await response.json(), { error: "read-only view" });
    }
    const relayed = await fetchDiagram(diagramUrlFor(run, fake.viewUrl));
    assert.equal(relayed.team, run.team);
  } finally {
    await fake.close();
  }
});

test("the fake's credentialed view adds usage, secrets and what agents use", async () => {
  const fake = await startFakeServe({ viewPort: 0, credentialed: true });
  const open = await startFakeServe({ viewPort: 0 });
  try {
    assert.deepEqual(await checkServeHealth(fake.viewUrl), { ok: true, access: "view", credentialed: true });
    const status = async (path, init) => (await fetch(`${fake.viewUrl}${path}`, init)).status;
    assert.equal(await status("/v1/usage"), 200);
    assert.equal(await status("/v1/secrets"), 200);
    assert.equal(await status("/v1/secrets", { method: "POST", body: "{}" }), 403);
    assert.equal(await status("/v1/secrets/remove", { method: "POST", body: "{}" }), 403);
    assert.equal(await status("/v1/workflows"), 403);
    const read = async (base, path) => (await fetch(`${base}${path}`)).json();
    assert.ok("credential" in (await read(fake.viewUrl, "/v1/agent")));
    assert.ok(!("credential" in (await read(open.viewUrl, "/v1/agent"))));
    assert.ok("workflows" in (await read(fake.viewUrl, "/v1/agent/backends")).backends[0].credentials);
    assert.ok(!("workflows" in (await read(open.viewUrl, "/v1/agent/backends")).backends[0].credentials));
  } finally {
    await fake.close();
    await open.close();
  }
});
