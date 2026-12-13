import { expect, test } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

test("side by side, a picked trace event lights its reaction and arrows step through firings", async ({ page }) => {
  const fake = await startFakeServe({ port: FAKE_SERVE_PORT });
  try {
    const errors: string[] = [];
    page.on("pageerror", error => errors.push(error.message));
    await page.setViewportSize({ width: 1512, height: 900 });
    await page.goto("/");
    await page.getByLabel("Describe a workflow").fill("Review the release plan");
    await page.getByLabel("Draft workflow").click();
    await expect(page.locator(".messages")).toContainText("Which agent should own");
    await page.getByLabel("Describe a workflow").fill("The planner");
    await page.getByLabel("Draft workflow").click();
    await page.getByRole("button", { name: "Deploy", exact: true }).click();
    await page.getByRole("button", { name: "Confirm deploy" }).click();

    await page.getByRole("button", { name: "Side by side" }).click();
    await expect(page).toHaveURL(/view=split/);
    const reactions = page.locator(".omar-reaction");
    await expect(reactions).toHaveCount(3);
    const events = page.getByRole("navigation", { name: "Events" });
    // No event is highlighted before an explicit selection.
    await expect(events.locator(".si-event")).toHaveCount(3);
    await expect(page.getByRole("button", { name: /Verification/ })).toHaveCount(0);
    await expect(page.locator(".omar-reaction.at-tag")).toHaveCount(0);

    await events.getByRole("button", { name: /reaction\.0/ }).click();
    await expect(reactions.nth(0)).toHaveClass(/at-tag/);
    await expect(reactions.nth(1)).toHaveClass(/off-tag/);
    // Its trigger edge is lit with it.
    await expect(page.locator('g.at-tag > [data-id="trigger::flow.request::flow.reaction.0"]')).toHaveCount(1);

    await page.keyboard.press("ArrowDown");
    await expect(reactions.nth(1)).toHaveClass(/at-tag/);
    await expect(reactions.nth(0)).toHaveClass(/off-tag/);
    await expect(events.getByRole("button", { name: /reaction\.1/ })).toHaveAttribute("aria-pressed", "true");
    await page.keyboard.press("ArrowUp");
    await expect(reactions.nth(0)).toHaveClass(/at-tag/);

    // Typing in the filter keeps its arrows.
    await events.getByLabel("Search events").click();
    await events.getByLabel("Filter events").focus();
    await page.keyboard.press("ArrowDown");
    await expect(reactions.nth(0)).toHaveClass(/at-tag/);

    // Escape lets the diagram go.
    await events.getByRole("button", { name: /reaction\.0/ }).focus();
    await page.keyboard.press("Escape");
    await expect(page.locator(".omar-reaction.at-tag")).toHaveCount(0);

    await events.getByRole("button", { name: "Compare", exact: true }).click();
    await expect(events).toContainText("3 of 3 matched");
    await events.getByRole("button", { name: "Forecast only" }).click();
    await expect(events).toContainText("3 predicted steps");
    await events.getByRole("button", { name: "Compare with run" }).click();
    await reactions.nth(1).click();
    await expect(events.locator(".si-event")).toHaveCount(1);
    await expect(events.locator(".si-chip")).toContainText("reaction.1");
    // A conditional branch projected but never started stays inspectable.
    await page.route("**/v1/runs/*/timeline", async route => {
      const response = await route.fetch();
      const plan = await response.json();
      plan.steps.push({ timestamp: 1e9, microstep: 0, events: ["flow.ready"], reactions: ["flow.optional"] });
      await route.fulfill({ response, json: plan });
    });
    await events.getByRole("button", { name: "Compare", exact: true }).click();
    await expect(events).toContainText("3 of 4 matched");
    await events.getByRole("button", { name: "1 difference" }).click();
    await expect(events.locator(".si-group")).toHaveCount(1);
    await events.getByRole("button", { name: /^flow\.optional/ }).click();
    await expect(events.locator(".si-inline")).toContainText("No start recorded");
    await expect(page.locator(".builder-panel")).toBeVisible();
    await expect(page.locator(".chat-history")).toBeVisible();
    await page.getByRole("button", { name: "Topology", exact: true }).click();
    await expect(page.getByRole("navigation", { name: "Events" })).toHaveCount(0);
    await expect(reactions).toHaveCount(3);
    expect(errors).toEqual([]);
  } finally {
    await fake.close();
  }
});

test("Trace lives in the diagram's view switch, not the chat bar", async ({ page }) => {
  const fake = await startFakeServe({ port: FAKE_SERVE_PORT });
  try {
    await page.setViewportSize({ width: 1512, height: 900 });
    await page.goto("/");
    const chatBar = page.locator(".conversation-header");
    await expect(chatBar.getByRole("button", { name: "Settings" })).toBeVisible();
    await expect(chatBar.getByRole("button", { name: "Trace" })).toHaveCount(0);

    await page.getByLabel("Describe a workflow").fill("Review the release plan");
    await page.getByLabel("Draft workflow").click();
    await expect(page.locator(".messages")).toContainText("Which agent should own");
    await page.getByLabel("Describe a workflow").fill("The planner");
    await page.getByLabel("Draft workflow").click();
    await page.getByRole("button", { name: "Deploy", exact: true }).click();
    await page.getByRole("button", { name: "Confirm deploy" }).click();

    await expect(chatBar.getByRole("button", { name: "Trace" })).toHaveCount(0);
    await page.getByRole("group", { name: "Workflow view" }).getByRole("button", { name: "Trace" }).click();
    await expect(page).toHaveURL(/view=traces/);
  } finally {
    await fake.close();
  }
});

test("trace shows relevant guarantees and keeps unproved rules in the workflow summary", async ({ page }) => {
  const fake = await startFakeServe({ port: FAKE_SERVE_PORT });
  try {
    await page.setViewportSize({ width: 1512, height: 900 });
    await page.goto("/");
    await page.getByLabel("Describe a workflow").fill("Prove the release plan is safe");
    await page.getByLabel("Draft workflow").click();
    await expect(page.locator(".messages")).toContainText("Which agent should own");
    await page.getByLabel("Describe a workflow").fill("The planner");
    await page.getByLabel("Draft workflow").click();
    await page.getByRole("button", { name: "Deploy", exact: true }).click();
    await page.getByRole("button", { name: "Confirm deploy" }).click();
    await page.getByRole("group", { name: "Workflow view" }).getByRole("button", { name: "Trace" }).click();

    const events = page.locator(".trace-row");
    await expect(events).toHaveCount(3);
    await expect(events.first()).not.toContainText("guarantee");
    await events.nth(1).getByText("1 guarantee").click();
    await expect(page.locator(".trace-property")).toContainText("written by the reviewer");
    await page.getByText("View Lean proof", { exact: true }).click();
    await expect(page.locator(".trace-property .lean-code")).toContainText("critique_comes_from_reviewer");
    await page.getByRole("button", { name: "Verification 2/3" }).click();
    await expect(page.locator(".trace-property[data-proved=true]")).toHaveCount(2);
    await expect(page.locator(".trace-property[data-proved=false]")).toContainText("Not proved");
    await page.getByRole("button", { name: "Events", exact: true }).click();
    await events.first().click();
    await expect(page.locator(".trace-property")).toHaveCount(0);
  } finally {
    await fake.close();
  }
});

test("look ahead is opt-in and compares only matching reactions at the selected tags", async ({ page }) => {
  const fake = await startFakeServe({ port: FAKE_SERVE_PORT });
  try {
    await page.setViewportSize({ width: 1512, height: 900 });
    await page.goto("/");
    await page.getByLabel("Describe a workflow").fill("Review the release plan");
    await page.getByLabel("Draft workflow").click();
    await expect(page.locator(".messages")).toContainText("Which agent should own");
    await page.getByLabel("Describe a workflow").fill("The planner");
    await page.getByLabel("Draft workflow").click();
    await page.getByRole("button", { name: "Deploy", exact: true }).click();
    await page.getByRole("button", { name: "Confirm deploy" }).click();

    await page.getByRole("group", { name: "Workflow view" }).getByRole("button", { name: "Trace" }).click();
    await expect(page.locator(".trace-row")).toHaveCount(3);
    await expect(page.locator(".trace-forecast")).toHaveCount(0);
    await page.getByRole("button", { name: "Look ahead" }).click();
    await page.getByLabel("Forecast from").selectOption("0");
    await expect(page.locator(".forecast-node")).toHaveCount(3);
    await expect(page.locator(".forecast-node").first()).toContainText("Queued");
    await expect(page.locator(".forecast-node").nth(1)).toContainText("Projected");
    await page.getByLabel("Forecast from").selectOption("1");
    await expect(page.locator(".forecast-node")).toHaveCount(2);
    await expect(page.locator(".forecast-node").first()).toContainText("Queued");
    await expect(page.locator(".forecast-match")).toHaveCount(0);
    await page.getByRole("button", { name: "Compare with trace" }).click();
    await expect(page.locator(".forecast-match")).toHaveCount(2);
    await page.getByRole("button", { name: "Matched at 0:1" }).click();
    await expect(page.locator(".trace-detail")).toContainText("flow.reaction.1");
  } finally {
    await fake.close();
  }
});
