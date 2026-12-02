import { expect, test } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

for (const width of [1440, 390]) {
  test(`a template opens an ordinary chat and sends its starter once at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 1000 });
    const fake = await startFakeServe({ port: FAKE_SERVE_PORT });
    const chatPosts: { url: string; text: string }[] = [];
    let deployments = 0;
    page.on("request", request => {
      if (request.method() !== "POST") return;
      if (request.url().endsWith("/v1/chat")) {
        chatPosts.push({ url: request.url(), text: request.postDataJSON().text });
      }
      if (request.url().endsWith("/v1/runs")) deployments++;
    });
    try {
      await page.goto("/");
      const browse = page.getByRole("button", { name: "Browse templates", exact: true });
      async function openPicker() {
        if (width < 900) await page.getByRole("button", { name: "Open chat history" }).click();
        await browse.click();
      }
      await openPicker();
      const picker = page.getByRole("dialog", { name: "Browse templates" });
      const title = picker.getByRole("heading", { name: "Browse templates" });
      await title.hover();
      await page.mouse.down();
      await page.mouse.move(2, 2);
      await page.mouse.up();
      await expect(picker).toBeVisible();
      await page.mouse.click(2, 2);
      await expect(picker).toBeHidden();
      await openPicker();
      const card = picker.getByRole("article", { name: "Write a decision brief" });
      await picker.getByLabel("Find a template").fill("decision brief");
      await card.getByText("View prompt", { exact: true }).click();
      await expect(card).toContainText("Help me make a decision.");
      expect(chatPosts).toHaveLength(0);

      const start = card.getByRole("button", { name: "Start in chat — Write a decision brief" });
      await expect(start).toHaveText("Start in chat");
      await start.click();
      await expect(picker).toBeHidden();
      await expect(page.getByRole("heading", { name: "Write a decision brief" })).toBeAttached();
      await expect(page.locator(".message.operator")).toContainText("Help me make a decision.");
      await expect(page.getByText("What decision are you trying to make?")).toBeVisible();
      expect(chatPosts).toHaveLength(1);
      expect(chatPosts[0].url).toMatch(/\/chats\/[^/]+\/v1\/chat$/);

      await page.reload();
      await expect(page.getByText("What decision are you trying to make?")).toBeVisible();
      expect(chatPosts).toHaveLength(1);
      const answer = "We are choosing a note-taking tool for a small team.";
      await page.getByRole("textbox", { name: "Describe a workflow" }).fill(answer);
      await page.getByRole("button", { name: "Draft workflow" }).click();
      await expect(page.getByText("I'll compare those options against your priorities.")).toBeVisible();
      expect(chatPosts).toHaveLength(2);
      expect(chatPosts[1]).toEqual({ url: chatPosts[0].url, text: answer });
      expect(deployments).toBe(0);
    } finally {
      await fake.close();
    }
  });
}
