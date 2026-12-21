import { defineConfig, devices } from "@playwright/test";

/** Fixed so the app can be launched pointing at it before any test runs.
 * Both ports can be moved when another checkout's tests hold them. */
export const FAKE_SERVE_PORT = Number(process.env.E2E_FAKE_SERVE_PORT ?? 7399);
const APP_PORT = Number(process.env.E2E_APP_PORT ?? 3100);
export const APP_URL = `http://127.0.0.1:${APP_PORT}`;
export const FAKE_SERVE_URL = `http://127.0.0.1:${FAKE_SERVE_PORT}`;

/**
 * Drives the built application, not the dev server, so the E2E test exercises
 * what actually ships. The fake `omar serve` is started per test file rather
 * than here, so each test owns its run lifecycle.
 */
export default defineConfig({
  testDir: "./tests/e2e",
  fullyParallel: false,
  forbidOnly: !!process.env.CI,
  retries: process.env.CI ? 1 : 0,
  workers: 1,
  reporter: process.env.CI ? "line" : "list",
  timeout: 60_000,
  use: {
    baseURL: APP_URL,
    trace: "retain-on-failure",
  },
  projects: [{ name: "chromium", use: { ...devices["Desktop Chrome"] } }],
  webServer: {
    command: `npm run start -- --port ${APP_PORT}`,
    url: APP_URL,
    reuseExistingServer: !process.env.CI,
    timeout: 120_000,
    // Mode is a launch flag, so the app must be started pointing at the fake
    // daemon. Tests bind it to this fixed port.
    env: { OMAR_SERVE_URL: FAKE_SERVE_URL },
  },
});
