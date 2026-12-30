import { expect, test, type Page } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

/** A running workflow's physical actions: its buttons, and how to reach the rest. */
type FakeServe = { url: string; pressed: Array<{ action: string; value: unknown }>; close(): Promise<void> };

const TRIGGERS = [
  { name: "intake.pr_event", type: "string", sources: [{ kind: "webhook", sender: "github", secret: "hooks/github" }], webhook_path: "/hooks/0/Intake/intake.pr_event" },
  { name: "intake.recheck", type: "signal", sources: [{ kind: "button", label: "Check now" }, { kind: "api" }] },
  { name: "intake.review", type: "int", sources: [{ kind: "button", label: "Review a PR" }] },
];

let fake: FakeServe;
const start = async (options: object) => { fake = (await startFakeServe({ stepMs: 600_000, triggers: TRIGGERS, ...options })) as FakeServe; };
test.afterEach(async () => { await fake.close(); });

async function post(path: string, body: object) {
  const response = await fetch(`${fake.url}${path}`, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
  expect(response.ok).toBe(true);
  return response.json();
}

/** Open the page on a run already going, on its workflow pane. */
async function openRun(page: Page) {
  const { active_id: chat } = await (await fetch(`${fake.url}/v1/chats`)).json();
  await post(`/chats/${chat}/v1/chat`, { text: "Review the release plan" });
  const run = await post(`/chats/${chat}/v1/runs`, { program: "main ReviewFlow {}", inputs: {} });
  await page.goto("/");
  await expect(page.locator(".messages")).toContainText("Review the release plan");
  const panes = page.getByRole("navigation", { name: "Panes" });
  if (await panes.isVisible()) await panes.getByRole("button", { name: /^Workflow/ }).click();
  const bar = page.getByRole("region", { name: "Triggers" });
  await expect(bar).toBeVisible();
  return { bar, stop: () => post(`/chats/${chat}/v1/runs/${run.run_id}/stop`, {}) };
}

test("a button triggers its action, asking for a value of its type, until the run is over", async ({ page }) => {
  await start({ port: FAKE_SERVE_PORT });
  const { bar, stop } = await openRun(page);

  await bar.getByRole("button", { name: "Check now" }).click();
  await expect(bar.getByRole("status")).toHaveText("Sent to intake.recheck.");
  expect(fake.pressed).toEqual([{ action: "intake.recheck", value: null }]);

  await bar.getByRole("button", { name: "Review a PR" }).click();
  const dialog = page.getByRole("dialog", { name: "Review a PR" });
  const send = dialog.getByRole("button", { name: "Review a PR" });
  await expect(send).toBeDisabled();
  await dialog.getByLabel("Value").fill("many");
  await expect(send).toBeDisabled();
  await dialog.getByLabel("Value").fill("42");
  await send.click();
  await expect(dialog).toBeHidden();
  await expect(bar.getByRole("status")).toHaveText("Sent to intake.review.");
  expect(fake.pressed[1]).toEqual({ action: "intake.review", value: 42 });

  await stop();
  await expect(bar.getByRole("button", { name: "Check now" })).toBeDisabled({ timeout: 15_000 });
  await expect(bar.getByRole("button", { name: "Review a PR" })).toBeDisabled();
});

test("the setup says exactly what to enter at the webhook's sender", async ({ page }) => {
  await start({ port: FAKE_SERVE_PORT });
  const { bar } = await openRun(page);
  await bar.getByRole("button", { name: "How to trigger" }).click();
  const dialog = page.getByRole("dialog", { name: "How to trigger" });
  await expect(dialog).toContainText("http://127.0.0.1:7340/hooks/0/Intake/intake.pr_event");
  await expect(dialog).toContainText("application/json");
  await expect(dialog).toContainText("the value stored in Secrets as hooks/github");
  await expect(dialog).toContainText("This address works on this machine only");
  await expect(dialog).toContainText(/omar schedule \S+ intake\.recheck/);
});

test("a view-only page shows the buttons but cannot press them", async ({ page }) => {
  await start({ port: 0, viewPort: FAKE_SERVE_PORT });
  const { bar } = await openRun(page);
  await expect(bar.getByRole("button", { name: "Check now" })).toBeDisabled();
  await expect(bar.getByRole("status")).toHaveText("View only: this page cannot trigger the workflow.");
});

test.describe("phone", () => {
  test.use({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });

  test("triggers fit a phone, with room for a finger", async ({ page }) => {
    await start({ port: FAKE_SERVE_PORT });
    const { bar } = await openRun(page);
    const fits = async () => expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(390);
    const tall = async (scope: typeof bar) => {
      for (const button of await scope.getByRole("button").all()) expect((await button.boundingBox())!.height).toBeGreaterThanOrEqual(44);
    };
    await fits();
    await tall(bar);
    await bar.getByRole("button", { name: "How to trigger" }).click();
    const setup = page.getByRole("dialog", { name: "How to trigger" });
    await expect(setup).toBeVisible();
    await fits();
    await tall(setup);
    expect(await setup.evaluate((node) => node.scrollWidth <= node.clientWidth)).toBe(true);
    await setup.getByRole("button", { name: "Close" }).click();
    await bar.getByRole("button", { name: "Review a PR" }).click();
    const press = page.getByRole("dialog", { name: "Review a PR" });
    await tall(press);
    await press.getByLabel("Value").fill("7");
    await press.getByRole("button", { name: "Review a PR" }).click();
    await expect(press).toBeHidden();
    expect(fake.pressed).toEqual([{ action: "intake.review", value: 7 }]);
  });
});
