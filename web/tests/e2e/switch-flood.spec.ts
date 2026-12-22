import { expect, test, type Page, type Request } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

/**
 * A busy run streams hundreds of diagram events a second. Refetching the
 * snapshot per event queued thousands of requests, and switching away left
 * them running: a switch into such a workflow took ~17s on the demo.
 */

const SNAPSHOT = /\/v1\/runs\/[^/]+\/diagram\/v1\/diagram$/;
const PANEL = /\/v1\/runs\/[^/]+\/panel$/;
/** Long enough that a switch which waits for it is plainly a slow switch. */
const DIAGRAM_DELAY_MS = 5000;

let fake: { close(): Promise<void> };

test.beforeEach(async () => {
  fake = (await startFakeServe({
    // One reaction on the `Web` backend: the walk parks there, unanswered,
    // and only the flood moves.
    stepMs: 30,
    snapshot: "diagram-web.v1.json",
    eventFlood: 400,
    diagramDelayMs: DIAGRAM_DELAY_MS,
    port: FAKE_SERVE_PORT,
  })) as { close(): Promise<void> };
});

test.afterEach(async () => {
  await fake.close();
});

async function deployNamed(page: Page, name: string) {
  await page.getByLabel("Describe a workflow").fill(name);
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();
  await page.getByRole("button", { name: "Deploy", exact: true }).click();
  await page.getByRole("button", { name: "Confirm deploy" }).click();
  await expect(page.locator(".connection")).toContainText("observing");
}

test("a flooded run refetches its snapshot about once a second, and a switch abandons it", async ({ page }) => {
  let snapshots = 0;
  let panels = 0;
  let aborted = 0;
  const inFlight = new Set<Request>();
  page.on("request", (request) => {
    if (SNAPSHOT.test(request.url())) {
      snapshots += 1;
      inFlight.add(request);
    }
    if (PANEL.test(request.url())) panels += 1;
  });
  page.on("requestfinished", (request) => inFlight.delete(request));
  page.on("requestfailed", (request) => {
    if (inFlight.delete(request)) aborted += 1;
  });

  await page.goto("/");
  await expect(page.locator(".daemon")).toHaveClass(/live/);
  await deployNamed(page, "Flooded workflow");
  // The flood reaches the page: the strip and the picture follow it.
  await expect(page.locator(".event-strip")).toContainText("reaction completed");

  const before = { snapshots, panels };
  await page.waitForTimeout(4000);
  // ~1,600 events in that window. One snapshot in flight at a time, each held
  // 5s, so at most two; the panel at most once a second.
  expect(snapshots - before.snapshots).toBeLessThanOrEqual(3);
  expect(panels - before.panels).toBeLessThanOrEqual(6);

  // Leaving the workflow cancels what it still had in flight.
  await expect.poll(() => inFlight.size).toBeGreaterThan(0);
  const history = page.getByRole("complementary", { name: "Chat history" });
  await history.getByRole("button", { name: "New workflow", exact: true }).click();
  await expect(page.locator(".workspace")).toHaveAttribute("aria-busy", "false");
  await expect.poll(() => inFlight.size, { timeout: 1000 }).toBe(0);
  expect(aborted).toBeGreaterThan(0);
  const left = snapshots;
  await page.waitForTimeout(1500);
  expect(snapshots).toBe(left);

  // Switching back draws the run's last picture at once rather than waiting
  // on the (slow) snapshot, then follows the run again.
  const started = Date.now();
  await history.getByRole("button", { name: /Flooded workflow/ }).click();
  await expect(page.locator(".workspace")).toHaveAttribute("aria-busy", "false");
  await expect(page.locator(".omar-reaction")).not.toHaveCount(0);
  expect(Date.now() - started).toBeLessThan(DIAGRAM_DELAY_MS);
  await expect(page.locator(".connection")).toContainText("observing");
});
