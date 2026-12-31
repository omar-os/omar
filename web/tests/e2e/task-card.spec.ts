import { expect, test } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

/** How far a task card's chevron ends reach in; see CHEVRON_DEPTH. */
const DEPTH = 12;

test("task cards are chevrons without port marks, and long text stays inside them", async ({ page }) => {
  const fake = await startFakeServe({port: FAKE_SERVE_PORT, taskMetadata: [
    {title: "Draft a release plan", description: "Turn the supplied request into a concrete release plan with owners, dates, rollback steps and a checklist for review."},
    {title: "每次只检查一轮CI和可合并状态并在失败时把日志摘要交给修复者再请求评审", description: "每次只检查一轮 CI 和可合并状态：还在跑就交 5 分钟后的 recheck，失败就把日志摘要交给修复者，全部通过后再请求评审。"},
    {title: "Incorporate the review findings", description: "用评审意见修订计划 and produce the final answer, keeping every owner and date from the draft."},
  ]});
  try {
    await page.setViewportSize({width: 1512, height: 900});
    await page.goto("/");
    await page.getByLabel("Describe a workflow").fill("Review the release plan");
    await page.getByLabel("Draft workflow").click();
    await expect(page.locator(".messages")).toContainText("Which agent should own");
    await page.getByLabel("Describe a workflow").fill("The planner");
    await page.getByLabel("Draft workflow").click();
    const cards = page.locator(".omar-reaction");
    await expect(cards).toHaveCount(3);

    // A task has no ports, so nothing on it is drawn as one.
    await expect(page.locator(".omar-reaction polygon, .omar-reaction .omar-port")).toHaveCount(0);
    // Real ports keep theirs.
    await expect(page.locator(".omar-port-group .omar-port")).not.toHaveCount(0);
    await expect(page.locator(".omar-action")).not.toHaveCount(0);

    for (const card of await cards.all()) {
      const shape = await card.evaluate((node) => {
        const body = node.querySelector(".omar-reaction-body") as SVGGeometryElement;
        const box = body.getBBox();
        const hit = (x: number, y: number) => body.isPointInFill(new DOMPoint(x, y));
        const right = (selector: string) => {
          const text = (node.querySelector(selector) as SVGGraphicsElement).getBBox();
          return [text.x, text.x + text.width];
        };
        return {
          tag: body.tagName,
          width: box.width,
          height: box.height,
          // A chevron: notched in on the left, pointed on the right.
          leftCornerIn: hit(1, 2),
          leftMiddleIn: hit(1, box.height / 2),
          rightCornerIn: hit(box.width - 1, 2),
          rightTipIn: hit(box.width - 1, box.height / 2),
          text: [".omar-reaction-name", ".omar-reaction-description", ".omar-reaction-meta"].map(right),
        };
      });
      expect(shape.tag).toBe("path");
      expect(shape).toMatchObject({leftCornerIn: true, leftMiddleIn: false, rightCornerIn: false, rightTipIn: true});
      // Title, description and agent line fit inside the chevron's ends, in
      // either script.
      for (const [left, right] of shape.text) {
        expect(left).toBeGreaterThanOrEqual(DEPTH);
        expect(right).toBeLessThanOrEqual(shape.width - DEPTH);
      }
    }

    // The full description is still one click away.
    await cards.nth(1).press("Enter");
    const inspector = page.getByRole("complementary", {name: "Step details"});
    await expect(inspector.locator(".inspector-description")).toContainText("全部通过后再请求评审");
  } finally { await fake.close(); }
});
