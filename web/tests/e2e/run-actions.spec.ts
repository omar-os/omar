import { expect, test, type Page } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

/** A running workflow's physical actions: a button for each without `from`,
 * and the sources of each with it. */
type FakeServe = { url: string; scheduled: Array<{ action: string; value: unknown }>; close(): Promise<void> };

const ACTIONS = [
  { name: "intake.recheck", type: "signal", title: "Check open PRs now" },
  { name: "intake.review", type: "int" },
  { name: "intake.depth", type: 'string in ["quick","full"]', title: "Set review depth" },
  { name: "intake.pr_event", type: "string", title: "PR event", sources: [
    { name: 'GitHub("omar-os/omar")', path: "/hooks/github/omar-os/omar" },
    { name: 'Webhook("mobile-app")', path: "/hooks/mobile-app" },
  ] },
];

let fake: FakeServe;
const start = async (options: object) => { fake = (await startFakeServe({ stepMs: 600_000, actions: ACTIONS, ...options })) as FakeServe; };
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
  return { bar: page.getByRole("region", { name: "Outside events" }), stop: () => post(`/chats/${chat}/v1/runs/${run.run_id}/stop`, {}) };
}

test("each physical action takes a value of its type, until the run is over", async ({ page }) => {
  await start({ port: FAKE_SERVE_PORT });
  const { bar, stop } = await openRun(page);

  // A signal goes at once; its title is its label.
  await bar.getByRole("button", { name: "Check open PRs now" }).click();
  await expect(bar.getByRole("status")).toHaveText("Sent: Check open PRs now.");
  expect(fake.scheduled).toEqual([{ action: "intake.recheck", value: null }]);

  // Without a title, its name is.
  await bar.getByRole("button", { name: "intake.review" }).click();
  const dialog = page.getByRole("dialog", { name: "intake.review" });
  const send = dialog.getByRole("button", { name: "Send" });
  await expect(send).toBeDisabled();
  await dialog.getByLabel("Value").fill("many");
  await expect(send).toBeDisabled();
  await dialog.getByLabel("Value").fill("42");
  await send.click();
  await expect(dialog).toBeHidden();
  expect(fake.scheduled[1]).toEqual({ action: "intake.review", value: 42 });

  await bar.getByRole("button", { name: "Set review depth" }).click();
  const depth = page.getByRole("dialog", { name: "Set review depth" });
  await depth.getByLabel("Value").selectOption("full");
  await depth.getByRole("button", { name: "Send" }).click();
  await expect(depth).toBeHidden();
  expect(fake.scheduled[2]).toEqual({ action: "intake.depth", value: "full" });

  await stop();
  await expect(bar.getByRole("button", { name: "Check open PRs now" })).toBeDisabled({ timeout: 15_000 });
  await expect(bar.getByRole("status")).toContainText("The run is over");
});

test("an action with sources shows them and their URLs, and has no button", async ({ page }) => {
  await start({ port: FAKE_SERVE_PORT });
  const { bar } = await openRun(page);
  await expect(bar.getByRole("button", { name: "Check open PRs now" })).toBeVisible();
  const event = bar.getByRole("group", { name: "PR event" });
  await expect(event).toContainText('GitHub("omar-os/omar")');
  await expect(event).toContainText("http://127.0.0.1:7340/hooks/github/omar-os/omar");
  await expect(event).toContainText("http://127.0.0.1:7340/hooks/mobile-app");
  await expect(bar).toContainText("Not reachable from the internet");
  await expect(bar.getByRole("button", { name: "PR event" })).toHaveCount(0);
  await expect(event.getByRole("button")).toHaveText(["Copy", "Copy"]);
});

test("a view-only page has no such controls", async ({ page }) => {
  await start({ port: 0, viewPort: FAKE_SERVE_PORT });
  const { bar } = await openRun(page);
  await expect(page.getByText("View only").first()).toBeVisible();
  await expect(bar).toHaveCount(0);
});

test.describe("phone", () => {
  test.use({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });

  test("the controls fit a phone, with room for a finger", async ({ page }) => {
    await start({ port: FAKE_SERVE_PORT });
    const { bar } = await openRun(page);
    await expect(bar).toBeVisible();
    const fits = async () => expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(390);
    const tall = async (scope: typeof bar) => {
      for (const button of await scope.getByRole("button").all()) expect((await button.boundingBox())!.height).toBeGreaterThanOrEqual(44);
    };
    await fits();
    await tall(bar);
    // Sources scroll; they do not push the diagram off the screen.
    expect((await bar.boundingBox())!.height).toBeLessThanOrEqual(844 * 0.35 + 1);
    await bar.getByRole("button", { name: "intake.review" }).click();
    const dialog = page.getByRole("dialog", { name: "intake.review" });
    await fits();
    await tall(dialog);
    await dialog.getByLabel("Value").fill("7");
    await dialog.getByRole("button", { name: "Send" }).click();
    await expect(dialog).toBeHidden();
    expect(fake.scheduled).toEqual([{ action: "intake.review", value: 7 }]);
  });
});
