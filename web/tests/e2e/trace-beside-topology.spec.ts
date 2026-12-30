import { expect, test } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

test("side by side, a picked trace event lights its reaction and arrows step through firings", async ({ page }) => {
  const fake = await startFakeServe({ port: FAKE_SERVE_PORT });
  try {
    await page.route("**/trace/invocations/s0/*", route => {
      const id = route.request().url().split("/").at(-1);
      const tool = { id: "shared", name: id === "1" ? "lookup" : "compile", status: "completed" };
      return route.fulfill({ json: { receipt: null, calls: [], turns: [
        { id, backend: "Codex", status: "completed", tools: id === "3" ? [] : [tool] },
      ] } });
    });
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
    // The default detail shows the last event but lights nothing.
    await expect(events.locator(".trace-row")).toHaveCount(3);
    await expect(page.locator(".omar-reaction.at-tag")).toHaveCount(0);

    await events.getByRole("button", { name: /reaction\.0/ }).click();
    const activity = page.getByRole("region", { name: "Tool activity" });
    await expect(activity).toContainText("lookup");
    await expect(activity).toContainText("completed");
    await expect(reactions.nth(0)).toHaveClass(/at-tag/);
    await expect(reactions.nth(1)).toHaveClass(/off-tag/);
    // Its trigger edge is lit with it.
    await expect(page.locator('g.at-tag > [data-id="trigger::flow.request::flow.reaction.0"]')).toHaveCount(1);

    await page.keyboard.press("ArrowDown");
    await expect(activity).toContainText("compile");
    await expect(activity).not.toContainText("lookup");
    await expect(reactions.nth(1)).toHaveClass(/at-tag/);
    await expect(reactions.nth(0)).toHaveClass(/off-tag/);
    await expect(events.getByRole("button", { name: /reaction\.1/ })).toHaveAttribute("aria-pressed", "true");
    await page.keyboard.press("ArrowUp");
    await expect(reactions.nth(0)).toHaveClass(/at-tag/);

    // Typing in the filter keeps its arrows.
    await events.getByLabel("Filter events").focus();
    await page.keyboard.press("ArrowDown");
    await expect(reactions.nth(0)).toHaveClass(/at-tag/);

    // Escape lets the diagram go.
    await events.getByRole("button", { name: /reaction\.0/ }).focus();
    await page.keyboard.press("Escape");
    await expect(page.locator(".omar-reaction.at-tag")).toHaveCount(0);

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
