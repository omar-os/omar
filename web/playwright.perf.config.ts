import { defineConfig, devices } from "@playwright/test";

/**
 * Responsiveness suite: Mission Control served by a real `omar up --fg --ui`
 * (built from this checkout) with synthetic history. Each test starts its own
 * runtime, so there is no web server here. Needs:
 *   npm run build:spa && cargo build --bin omar --features ui
 * Numbers land in perf-results/; `npm run test:perf` also summarizes them.
 */
export default defineConfig({
  testDir: "./tests/perf",
  fullyParallel: false,
  forbidOnly: !!process.env.CI,
  // A retry would hide exactly the stall this measures.
  retries: 0,
  workers: 1,
  reporter: process.env.CI ? "line" : "list",
  timeout: 300_000,
  globalSetup: "./tests/perf/clear-results.ts",
  use: { trace: "off" },
  projects: [{ name: "chromium", use: { ...devices["Desktop Chrome"] } }],
});
