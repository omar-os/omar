import { expect, test } from "@playwright/test";
import { FAKE_SERVE_PORT, FAKE_SERVE_URL } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";
import { readFileSync } from "node:fs";

/** What the fake assistant proposes. The editor renders only the lines in
    view, so a test reads the whole program from here rather than the page. */
const PROPOSED_PROGRAM = readFileSync(new URL("../fixtures/review-flow.omar", import.meta.url), "utf8");

type FakeServe = Awaited<ReturnType<typeof startFakeServe>>;

let fake: FakeServe;

test.beforeEach(async () => {
  fake = (await startFakeServe({
    stepMs: 120,
    port: FAKE_SERVE_PORT,
  })) as FakeServe;
});

test.afterEach(async () => {
  await fake.close();
});

/**
 * The app is already launched pointing at the fake daemon, so this only waits
 * for the health probe to report it reachable.
 */
/** Walk the conversation until the assistant proposes a program. */
async function draftUntilProposed(page: import("@playwright/test").Page) {
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();
  // Phone width: the proposal opens in its own pane.
  await expect(page.locator('[aria-label="Deploy design"]')).toBeAttached();
  const panes = page.getByRole("navigation", { name: "Panes" });
  if (await panes.isVisible()) await panes.getByRole("button", { name: /^Workflow/ }).click();
  await expect(page.getByRole("group", { name: "Deploy design" })).toBeVisible();
}

/** Deploying is deliberately two steps; tests must go through both. */
async function deploy(page: import("@playwright/test").Page) {
  await page.getByRole("button", { name: "Deploy", exact: true }).click();
  await page.getByRole("button", { name: "Confirm deploy" }).click();
}

/** Drag a divider horizontally by `dx` pixels. */
async function dragDivider(
  page: import("@playwright/test").Page,
  name: string,
  dx: number,
) {
  const divider = page.getByRole("separator", { name });
  const box = (await divider.boundingBox())!;
  const y = box.y + box.height / 2;
  await page.mouse.move(box.x + box.width / 2, y);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width / 2 + dx, y, { steps: 10 });
  await page.mouse.up();
}

/** Settings → Advanced → Show terminal, for the tests that drive a terminal. */
async function showTerminal(page: import("@playwright/test").Page) {
  await page.addInitScript(() => localStorage.setItem("omar.showTerminal", "on"));
}

async function useFakeServe(page: import("@playwright/test").Page) {
  await page.goto("/");
  await expect(page.locator(".daemon")).toHaveClass(/live/);
  await expect(page.locator(".daemon")).toContainText(FAKE_SERVE_URL);
}

test("deployment confirmation is a modal with lifecycle guidance and keyboard cancellation", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  const deployButton = page.getByRole("button", { name: "Deploy", exact: true });
  await deployButton.click();
  const dialog = page.getByRole("dialog", { name: /Deploy/ });
  await expect(dialog).toBeVisible();
  await expect(dialog).toContainText("closing Mission Control keeps the topology, assistant, and runtime running");
  await expect(dialog).toContainText("Reopen Mission Control to reconnect");
  await expect(dialog.getByRole("button", { name: "Cancel" })).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(dialog).toBeHidden();
  await expect(deployButton).toBeFocused();
  await expect(page.locator(".connection")).toContainText("review");
});

test("prompt to finished run, gated on an explicit confirmation", async ({ page }) => {
  await useFakeServe(page);
  const phase = page.locator(".connection");
  await expect(phase).toContainText("idle");

  // 1. The operator describes a workflow, and the assistant asks first.
  await page
    .getByLabel("Describe a workflow")
    .fill("Review the release plan before we ship");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".messages")).toContainText(
    "Review the release plan before we ship",
  );
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await expect(page.getByRole("group", { name: "Deploy design" })).toBeHidden();

  // 2. Answering it produces a design, and nothing has run yet.
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();
  const confirm = page.getByRole("group", { name: "Deploy design" });
  await expect(confirm).toBeVisible();
  // Holding a design says nothing about the assistant, so the corner keeps
  // naming the backend rather than reporting on a run that has not started.
  await expect(page.locator(".composer-status")).toBeHidden();
  await expect(page.getByRole("button", { name: /Codex/ })).toBeVisible();
  await expect(phase).toContainText("review");
  await page.getByRole("button", { name: "Show the source pane" }).click();
  await expect(page.locator(".source-editor")).toContainText("team ReviewFlow[");
  // Nothing is deployed yet, so there is no event stream to offer.
  await expect(page.locator(".tabs button")).toHaveText(["Source"]);

  // 3. Deploying is a dedicated action behind its own confirmation.
  await page.getByRole("button", { name: "Deploy", exact: true }).click();
  await page.getByRole("button", { name: "Confirm deploy" }).click();

  // 4. The run is spawned and observed over the event stream.
  await expect(phase).toContainText("observing");
  await expect(page.locator(".event-strip")).toContainText("run started");
  await expect(page.locator(".event-strip")).toContainText("reaction started");

  // 5. It finishes successfully.
  await expect(phase).toContainText("finished", { timeout: 30_000 });
  await expect(page.locator(".event-strip")).toContainText("run completed");
  // The run's recorded status lives with the source; the tabs switch back.
  await page.getByRole("tab", { name: "Source" }).click();
  await expect(page.locator(".source-title")).toContainText("completed");
});

test("the diagram reflects live reaction state from the run, relayed by serve", async ({ page }) => {
  // Like a browser on the far end of an SSH tunnel: it reaches serve, never
  // the run's own diagram server on serve's loopback.
  await page.route(/\/v1\/(?:diagram|events)$/, (route) =>
    /\/v1\/runs\/[^/]+\/diagram\//.test(route.request().url()) ? route.fallback() : route.abort());
  await useFakeServe(page);
  await draftUntilProposed(page);
  await deploy(page);
  // Live events arrive only on the run's stream.
  await expect(page.locator(".event-strip")).toContainText("reaction completed");
  await expect(page.locator(".connection")).toContainText("finished", {
    timeout: 30_000,
  });

  // A task is completed at the tag it ran at and idle again at the next, so
  // only the last tag's task ends green; the diagram carries one card per
  // task in the captured topology.
  const reactions = page.locator(".omar-reaction");
  await expect(reactions).toHaveCount(3);
  await expect(page.locator(".omar-reaction.completed")).toHaveCount(1);
  await expect(page.locator(".omar-reaction.idle")).toHaveCount(2);
  // Legacy snapshots derive readable titles from their actual prompts.
  const first = reactions.first();
  await expect(first.locator(".omar-reaction-index")).toHaveText("01");
  await expect(first.locator(".omar-reaction-name")).toContainText("Draft a release plan");
  await expect(first.locator(".omar-reaction-description")).toHaveText(/^Draft a release plan/);
  await expect(reactions.nth(1).locator(".omar-reaction-name")).toContainText("Critique the plan");

  // Effects written during the run mark their action ports as carrying a value.
  await expect(page.locator(".omar-action.filled")).toHaveCount(2);
  // Drawn as Lingua Franca draws a logical action: a triangle marked L.
  const actions = page.locator(".omar-actions .omar-action-group");
  await expect(actions.locator(".omar-action-kind")).toHaveText(
    Array(await actions.count()).fill("L"),
  );
  expect(await actions.locator("polygon").first().evaluate((node) => node.getAttribute("points")!.split(" ").length)).toBe(3);
});

test("the run header reports how far behind it is, in readable units", async ({
  page,
}) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  await deploy(page);
  await expect(page.locator(".connection")).toContainText("finished", {
    timeout: 30_000,
  });

  const stats = page.locator(".run-stats");
  // Nanoseconds are what the wire carries and what nobody can read: the third
  // tag is at 3000000000, and 250000000 behind it.
  await expect(stats).toContainText("3s:0");
  await expect(stats).toContainText("250ms");
  await expect(stats).not.toContainText("3000000000");
  await expect(stats).not.toContainText("250000000");
  // A sequence number counted published messages, which answered a question
  // nobody was asking.
  await expect(stats).not.toContainText("SEQ");
  await expect(stats).toContainText("LAG");
});

test("a reaction's deadline is drawn as a stopwatch on its chevron", async ({
  page,
}) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  await expect(page.locator(".omar-reaction")).toHaveCount(3);

  // One reaction in the captured topology declares `within(5min)`; the other
  // two have no deadline and carry nothing.
  const deadlines = page.locator(".omar-within");
  await expect(deadlines).toHaveCount(1);
  await expect(deadlines.locator(".omar-within-face")).toBeVisible();
  // The crown is what tells a stopwatch from the clock a timer already uses.
  // Attached rather than visible: it is a vertical line, so its bounding box
  // has no width and Playwright counts that as hidden.
  await expect(deadlines.locator(".omar-within-crown")).toBeAttached();
  // 300000000000ns divides exactly into five minutes, so that is the unit it
  // reads in — not 300s, and not the digits.
  await expect(deadlines.locator(".omar-within-meta")).toHaveText("5min");
  await expect(deadlines.locator("title")).toHaveText(
    "must answer within 5min",
  );

  // The chevron widens for it rather than the stopwatch landing on the name.
  const marked = page.locator(".omar-reaction", { has: deadlines });
  const plain = page.locator(".omar-reaction").first();
  const markedBox = (await marked.locator(".omar-reaction-body").boundingBox())!;
  const plainBox = (await plain.locator(".omar-reaction-body").boundingBox())!;
  expect(markedBox.width).toBeGreaterThan(plainBox.width);
});

test("a web component's panel opens from the diagram, and answers it", async ({
  page,
}) => {
  // Its own topology: one reaction on the `Web` backend. Kept apart from the
  // shared capture because a web agent parks until it is answered, and every
  // other test here drives a run to completion.
  await fake.close();
  fake = (await startFakeServe({
    stepMs: 30,
    port: FAKE_SERVE_PORT,
    snapshot: "diagram-web.v1.json",
  })) as FakeServe;
  fake.setBlocked({ assistant: "Allow this action?" });
  await useFakeServe(page);
  await draftUntilProposed(page);
  await deploy(page);

  const panel = page.locator("dialog.port-panel");
  // The handoff stays visible even when its dialog is closed.
  await expect(panel).toBeHidden();
  const notice = page.locator(".response-notice");
  await expect(notice).toContainText("A step needs your response");
  await expect(notice).toContainText("Provide critique · flow.reviewer");
  await notice.getByRole("button", { name: "Review" }).click();
  await expect(panel).toBeVisible();
  await panel.getByRole("button", { name: "Close", exact: true }).click();
  await expect(panel).toBeHidden();

  // Drawn as reachable before it is touched: exactly one reaction on the
  // canvas is web-backed, and it is the only one a person can answer.
  const web = page.locator(".omar-reaction.web");
  await expect(web).toHaveCount(1, { timeout: 30_000 });
  await expect(page.locator(".omar-reaction")).toHaveCount(3);
  await expect(web.locator(".omar-reaction-name")).toContainText("Request human response");

  // Double-clicking a reaction opens the agent that runs it; this one has no
  // pane, so what opens is its panel.
  await web.dblclick();

  await expect(panel).toBeVisible();
  await expect(panel.getByRole("heading")).toHaveText("Provide critique");
  await panel.getByText("Technical details", { exact: true }).click();
  await expect(panel).toContainText("flow.reviewer");
  // Scoped to this component's wiring: what it reads, and what it may set.
  await expect(panel.locator(".port-list").first()).toContainText("flow.plan");
  await expect(panel).toContainText("flow.critique");

  // Only what this invocation is allowed to write, with its declared type.
  const waiting = panel.locator(".port-waiting");
  await expect(waiting).toHaveCount(1);
  await expect(waiting.locator(".port-field-name")).toHaveText("Critique");
  for (const width of [1280, 390]) {
    await page.setViewportSize({ width, height: 844 });
    expect(await panel.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
  }
  await page.setViewportSize({ width: 1280, height: 900 });
  await waiting.getByRole("textbox").fill("looks fine");
  await page.route("**/v1/runs/*/panel", async route => {
    if (route.request().method() === "POST") return route.fulfill({ status:400, json:{error:"Test rejection"} });
    return route.continue();
  });
  await waiting.getByRole("button", { name: "Submit response & continue" }).click();
  await expect(waiting.getByRole("alert")).toContainText("Test rejection");
  await expect(waiting.getByRole("textbox")).toHaveValue("looks fine");
  await expect(page.locator(".response-receipt")).toHaveCount(0);
  await page.unroute("**/v1/runs/*/panel");
  await waiting.getByRole("button", { name: "Submit response & continue" }).click();

  await expect(panel).toBeHidden();
  await expect(notice).toHaveCount(0);
  // A Web answer says nothing about an assistant waiting in its terminal.
  await expect(page.getByRole("alert", { name: "The assistant is waiting on a prompt" })).toBeVisible();
  await expect(page.locator(".response-receipt")).toContainText("Response received.");
  await expect(page.locator(".response-receipt")).not.toContainText("No more input");
  await page.getByRole("button", { name: "Dismiss confirmation" }).click();
  await expect(page.locator(".response-receipt")).toHaveCount(0);
});

async function waitingQuestions(page: import("@playwright/test").Page, events = true) {
  await test.step("Deploy two Web agents with three questions", async () => {
    await fake.close();
    fake = await startFakeServe({ stepMs: 30, port: FAKE_SERVE_PORT, snapshot: "diagram-web-two.v1.json" });
    await useFakeServe(page);
    await draftUntilProposed(page);
    // Recovery tests need to exclude incidental refreshes from diagram events.
    if (!events) await page.route("**/v1/events", route => route.fulfill({ status: 204 }));
    await deploy(page);
  });

  const notice = page.locator(".response-notice");
  const panel = page.locator("dialog.port-panel");
  await expect(notice).toContainText("3 steps need your response");
  await expect(notice.locator("li")).toHaveCount(3);
  const review = (title: string) => notice.locator("li", { hasText: title }).getByRole("button", { name: "Review" }).click();
  const field = panel.getByRole("textbox");
  const submit = panel.getByRole("button", { name: "Submit response & continue" });
  return { notice, panel, review, field, submit };
}

test("every waiting step stays listed on top until answered, with a next response", async ({ page }) => {
  const { notice, panel, review, field, submit } = await waitingQuestions(page);
  // No timer: it is still there later, and after a panel is closed unanswered.
  await review("flow.reviewer");
  await panel.getByRole("button", { name: "Close", exact: true }).click();
  await page.waitForTimeout(1500);
  await expect(notice.locator("li")).toHaveCount(3);

  await review("flow.reviewer");
  await expect(panel).toContainText("3 responses remaining");
  await field.fill("looks fine");
  await submit.click();
  await expect(notice.locator("li")).toHaveCount(2);
  await expect(notice).not.toContainText("flow.reviewer");

  // The next question opens without a second click or a premature confirmation.
  await expect(page.locator(".response-receipt")).toHaveCount(0);
  for (const [i, title] of ["Provide plan", "Provide result"].entries()) {
    await expect(panel.getByRole("heading")).toHaveText(title);
    await expect(panel).toContainText(i === 0 ? "2 responses remaining" : "1 response remaining");
    await expect(submit).toHaveCount(1);
    await expect(field).toBeFocused();
    await field.fill(`answer ${i}`);
    await submit.click();
  }
  await expect(panel).toBeHidden();
  await expect(page.locator(".response-receipt")).toBeVisible();
  await expect(notice).toHaveCount(0);
});

test("Review selects one task even when the same agent has two drafts", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 800 });
  const { panel, review, field, submit } = await waitingQuestions(page);
  await review("Provide plan");
  await field.fill("Ship on Friday");
  await page.keyboard.press("Escape");
  await review("Provide result");
  await expect(panel.getByRole("heading")).toHaveText("Provide result");
  await expect(submit).toHaveCount(1);
  await expect(field).toBeFocused();
  await expect(field).toHaveValue("");
  await field.fill("Shipped");
  const request = page.waitForRequest(r => r.method() === "POST" && r.url().endsWith("/panel"));
  await submit.click();
  expect((await request).postDataJSON()).toEqual({ task_id: 3, agent: "flow.planner", values: { "flow.result": "Shipped" } });
  await expect(panel.getByRole("heading")).toHaveText("Provide plan");
  await expect(field).toHaveValue("Ship on Friday");
  await expect(field).toBeFocused();
  await page.keyboard.type(".");
  await expect(field).toHaveValue("Ship on Friday.");
});

test("the diagram opens the selected reaction when its agent has multiple questions", async ({ page }) => {
  const { panel, field, submit } = await waitingQuestions(page);
  await page.locator('.omar-reaction.web[data-component="flow.reaction.2"]').dblclick();
  await expect(panel.getByRole("heading")).toHaveText("Provide result");
  await expect(field).toBeFocused();
  await expect(submit).toHaveCount(1);
});

test("a rejected follow-up keeps the draft without the previous receipt", async ({ page }) => {
  const { panel, review, field, submit } = await waitingQuestions(page);
  await review("Provide plan");
  await field.fill("Friday");
  await submit.click();
  await expect(panel).toContainText("Response received");
  await page.route("**/v1/runs/*/panel", route => route.request().method() === "POST"
    ? route.fulfill({ status: 400, json: { error: "Correct the result" } }) : route.continue());
  await field.fill("Draft");
  await submit.click();
  await expect(panel.getByRole("alert")).toContainText("Correct the result");
  await expect(panel).not.toContainText("Response received", { timeout: 1000 });
  await expect(panel).toContainText("2 responses remaining");
  await expect(field).toHaveValue("Draft");
  await expect(field).toBeFocused();
});

test("the next response stays visible when the phone viewport shrinks", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 800 });
  const { notice, panel, review, field, submit } = await waitingQuestions(page);
  await expect(notice.getByRole("button").first()).toBeVisible();
  expect((await notice.getByRole("button").first().boundingBox())!.height).toBeGreaterThanOrEqual(44);
  await review("Provide plan");
  await field.fill("Friday");
  expect((await submit.boundingBox())!.height).toBeGreaterThanOrEqual(44);
  await submit.click();
  await expect(panel.getByRole("heading")).toHaveText("Provide result");
  await expect(field).toBeFocused();
  await page.setViewportSize({ width: 390, height: 490 });
  await page.keyboard.type("Ready");
  await expect(field).toHaveValue("Ready");
  // A sticky footer can cover an input that still passes toBeInViewport.
  await expect.poll(() => field.evaluate(el => {
    const box = el.getBoundingClientRect();
    return document.elementFromPoint(box.left + 20, box.top + 20) === el;
  })).toBe(true);
  await submit.click();
  await expect(panel.getByRole("heading")).toHaveText("Provide critique");
  await field.fill("Approved");
  await submit.click();
  const dismiss = page.getByRole("button", { name: "Dismiss confirmation" });
  await expect(dismiss).toBeVisible();
  expect((await dismiss.boundingBox())!.width).toBeGreaterThanOrEqual(44);
});

for (const failure of ["automatic retry", "manual retry", "stalled reads"] as const) {
  test(`an accepted response survives a failed refresh with ${failure}`, async ({ page }) => {
    const { notice, panel, review, field, submit } = await waitingQuestions(page, false);
    await review("flow.reviewer");
    await field.fill("Ready");
    let posts = 0;
    let failedReads = 0;
    let offline = failure !== "automatic retry";
    await page.route("**/v1/runs/*/panel", route => {
      if (route.request().method() === "POST") posts++;
      else if (posts && (offline || !failedReads)) {
        failedReads++;
        if (failure === "stalled reads") return; // No headers or error until the client aborts.
        return route.fulfill({ status: 503, json: { error: "Temporarily unavailable" } });
      }
      return route.continue();
    });
    await submit.click();
    if (offline) {
      const retry = panel.getByRole("button", { name: "Retry", exact: true });
      await expect(retry).toBeVisible({ timeout: 15_000 });
      await expect(panel).toContainText("Response received.");
      await expect(notice).not.toContainText("flow.reviewer");
      expect(failedReads).toBe(2);
      offline = false;
      await retry.click();
    }
    await expect(panel.getByRole("heading")).toHaveText("Provide plan");
    await expect(field).toBeFocused();
    await expect(panel).toContainText("2 responses remaining");
    expect(failedReads).toBe(failure === "automatic retry" ? 1 : 2);
    expect(posts).toBe(1);
  });
}

test("a delayed connection is solid, with its delay in a break in the line", async ({
  page,
}) => {
  // Captured from a real compile of tests/topology/src/PortManager.omar, whose
  // feedback carries a period so the loop closes over a tick.
  await fake.close();
  fake = (await startFakeServe({
    stepMs: 30,
    port: FAKE_SERVE_PORT,
    snapshot: "diagram-delay.v1.json",
  })) as FakeServe;
  await useFakeServe(page);
  await draftUntilProposed(page);

  // Both connections cost something, and each says what. `after 30s` is a
  // duration; `after 0` costs a microstep, which is a step in order rather
  // than in time and so is named instead of measured.
  const label = page.locator(".omar-edge-delay");
  await expect(label).toHaveCount(2);
  await expect(label).toHaveText(["\u03bcstep", "30s"]);

  // Solid, like any other connection: a stroke that could only say "some
  // delay" and never which is not worth spending the stroke on.
  const dashes = await page
    .locator(".omar-edge.connection")
    .first()
    .evaluate((node) => getComputedStyle(node).strokeDasharray);
  expect(["none", ""]).toContain(dashes);

  // The line breaks around the number rather than running through it, so a
  // connection carrying one is drawn as two paths where a plain one is drawn
  // as a single path. Both of these carry one.
  const connections = await page.locator(".omar-edge.connection").count();
  expect(connections).toBe(4);
});

test("Enter sends, Shift+Enter writes a new line, IME composition never sends", async ({ page }) => {
  await useFakeServe(page);
  const composer = page.getByLabel("Describe a workflow");
  await expect(page.getByLabel("Draft workflow")).toHaveAttribute("title", "Enter to send, Shift+Enter for a new line");
  await expect(composer).toHaveAttribute("title", "Enter to send, Shift+Enter for a new line");

  await composer.fill("first line");
  await composer.press("Shift+Enter");
  await composer.pressSequentially("second line");
  // Still composing: a modified Enter must not send.
  await expect(composer).toHaveValue("first line\nsecond line");
  await expect(page.locator(".messages")).not.toContainText("first line");
  // Enter that confirms an IME candidate must not send either.
  await composer.dispatchEvent("keydown", { key: "Enter", isComposing: true, bubbles: true, cancelable: true });
  await expect(composer).toHaveValue("first line\nsecond line");

  await composer.press("Enter");
  await expect(composer).toHaveValue("");
  await expect(page.locator(".messages")).toContainText("first line second line");
  // The sent message keeps its line break rather than collapsing it.
  const sent = page.locator(".message.operator p").last();
  expect(await sent.evaluate((el) => (el as HTMLElement).innerText)).toBe("first line\nsecond line");
});

test("a question from the assistant shows Input needed until the operator answers", async ({ page }) => {
  await useFakeServe(page);
  const history = page.getByRole("complementary", { name: "Chat history" });
  const status = history.locator('[aria-current="true"] .workflow-status');
  await expect(status).toHaveText("Draft");

  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.keyboard.press("Enter");
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await expect(status).toHaveText("Input needed");
  await expect(status).toHaveClass(/status-input-needed/);
  // Persisted with the conversation: a reload still shows it.
  await page.reload();
  await expect(status).toHaveText("Input needed");

  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.keyboard.press("Enter");
  await expect(status).not.toHaveText("Input needed");
});

test("waiting holds one verb per turn and changes between turns", async ({
  page,
}) => {
  await fake.close();
  fake = (await startFakeServe({ stepMs: 3000, port: FAKE_SERVE_PORT })) as FakeServe;
  await useFakeServe(page);

  const waiting = page.locator(".waiting");
  const verb = waiting.locator(".waiting-verb");

  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.keyboard.press("Enter");
  await expect(waiting).toBeVisible();
  // Seconds under a minute; larger units only appear when they apply.
  await expect(waiting.locator(".waiting-elapsed")).toHaveText(/^\d{1,2}s$/);

  // The word must not change under the operator while one wait is in progress.
  const first = await verb.innerText();
  await expect(waiting.locator(".waiting-elapsed")).toHaveText(/^[1-9]\d*s$/);
  await expect(verb).toHaveText(first);

  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await expect(waiting).toBeHidden();

  // A new turn is a new wait, and reads as one.
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.keyboard.press("Enter");
  await expect(waiting).toBeVisible();
  await expect(verb).not.toHaveText(first);
});

test("operator markdown renders code blocks, inline code, and italics", async ({ page }) => {
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill(
    "Review *carefully* with `planner`\n\n```text\nfirst line\nsecond line\n```",
  );
  await page.getByLabel("Draft workflow").click();
  const body = page.locator(".message.operator .message-body").last();
  await expect(body.locator("em")).toHaveText("carefully");
  await expect(body.locator("em")).toHaveCSS("font-style", "italic");
  await expect(body.locator("p code")).toHaveText("planner");
  await expect(body.locator("pre code")).toHaveText("first line\nsecond line\n");
  await expect(body.locator("p")).toHaveCSS("white-space", "pre-wrap");
});

test("assistant markdown is rendered, not shown as syntax", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);

  const body = page
    .locator(".message.assistant .message-body")
    .filter({ hasText: "three-reaction" });
  await expect(body.locator("strong")).toHaveText("three-reaction");
  await expect(body.locator("li")).toHaveCount(2);
  await expect(body.locator("li code").first()).toHaveText("planner");
  await expect(body.locator("pre code")).toContainText(
    "request -> planner -> reviewer -> result",
  );
  // The raw syntax must not survive into the rendered text.
  await expect(body).not.toContainText("**three-reaction**");
});

test("highlighted message text can be quoted into the next message", async ({ page }) => {
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  const reply = page.locator(".message.assistant:not(.progress) .message-body").first();
  await expect(reply).toContainText("Which agent should own");

  /** Selects `phrase` inside `selector`, as a drag would, then ends the gesture. */
  const highlight = (selector: string, phrase: string) => page.evaluate(([selector, phrase]) => {
    const root = document.querySelector(selector)!;
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    while (walker.nextNode()) {
      const node = walker.currentNode as Text;
      const at = node.data.indexOf(phrase);
      if (at < 0) continue;
      const range = document.createRange();
      range.setStart(node, at);
      range.setEnd(node, at + phrase.length);
      window.getSelection()!.removeAllRanges();
      window.getSelection()!.addRange(range);
      document.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
      return;
    }
    throw new Error(`${phrase} not found`);
  }, [selector, phrase]);

  const button = page.getByRole("button", { name: "Chat about this" });
  // Text outside a message does not offer it.
  await highlight(".composer-footnote", "OMAR can make mistakes");
  await expect(button).toBeHidden();

  await highlight(".message.assistant:not(.progress) .message-body", "Which agent should own");
  await expect(button).toBeVisible();
  // Clearing the selection hides it again.
  await page.evaluate(() => window.getSelection()!.removeAllRanges());
  await expect(button).toBeHidden();

  const comment = page.getByLabel("Comment on the quote");
  const quote = page.locator(".composer-quote");
  // The comment is typed at the passage, not in the composer.
  await highlight(".message.assistant:not(.progress) .message-body", "Which agent should own");
  const at = (await button.boundingBox())!;
  await button.click();
  await expect(button).toBeHidden();
  await expect(comment).toBeFocused();
  const box = (await comment.boundingBox())!;
  expect(Math.abs(box.x + box.width / 2 - (at.x + at.width / 2))).toBeLessThan(40);
  // Escape drops it without quoting anything.
  await comment.fill("never mind");
  await comment.press("Escape");
  await expect(comment).toBeHidden();
  await expect(quote).toHaveCount(0);

  // Enter adds the quote and its comment to the composer, not to the thread.
  const operators = await page.locator(".message.operator").count();
  await highlight(".message.assistant:not(.progress) .message-body", "Which agent should own");
  await button.click();
  await comment.fill("Not the reviewer");
  await comment.press("Enter");
  await expect(comment).toBeHidden();
  await expect(quote).toHaveCount(1);
  await expect(quote.locator("blockquote")).toHaveText("Which agent should own");
  await expect(quote.locator("p")).toHaveText("Not the reviewer");
  await expect(page.locator(".message.operator")).toHaveCount(operators);
  await expect(page.getByLabel("Describe a workflow")).toBeFocused();

  // Removable before sending.
  await page.getByRole("button", { name: "Remove quote" }).click();
  await expect(quote).toHaveCount(0);
  await highlight(".message.assistant:not(.progress) .message-body", "Which agent should own");
  await button.click();
  await comment.fill("Not the reviewer");
  await comment.press("Enter");

  // A second item joins the first rather than replacing it; it may have no comment.
  await highlight(".message.assistant:not(.progress) .message-body", "the planner or the reviewer");
  await button.click();
  await comment.press("Enter");
  await expect(quote).toHaveCount(2);
  await expect(quote.nth(1).locator("blockquote")).toHaveText("the planner or the reviewer");

  const sent = page.waitForRequest((request) => request.method() === "POST" && (request.postData() ?? "").includes("The planner"));
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();
  expect((await sent).postDataJSON().text).toBe(
    "> Which agent should own\n\nNot the reviewer\n\n> the planner or the reviewer\n\nThe planner",
  );
  await expect(quote).toHaveCount(0);
  const operator = page.locator(".message.operator").last();
  await expect(operator.locator(".message-quote")).toHaveText(["Which agent should own", "the planner or the reviewer"]);
  await expect(operator.locator(".message-body")).toHaveText(["Not the reviewer", "The planner"]);
});

test("discarding a design leaves the gate without running anything", async ({
  page,
}) => {
  await useFakeServe(page);
  let admissions = 0;
  page.on("request", (request) => {
    if (request.method() === "POST" && request.url().includes("/v1/runs")) {
      admissions += 1;
    }
  });

  await draftUntilProposed(page);

  await page.getByRole("button", { name: "Discard" }).click();

  await expect(page.getByRole("group", { name: "Deploy design" })).toBeHidden();
  await expect(page.locator(".connection")).toContainText("idle");
  // The conversation is the runtime's record and is not rewritten by declining.
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  expect(admissions, "declining a design must not admit a run").toBe(0);
});

test("an unreachable daemon is reported once, blocks writes, and recovers", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  const send = page.getByRole("button", { name: "Draft workflow" });
  const deploy = page.getByRole("button", { name: "Deploy", exact: true });
  const offline = page.locator(".runtime-offline");

  // Take the daemon away underneath a drafted design: every request to it
  // fails as a dead port's would, and the same daemon answers again after.
  const down = (route: import("@playwright/test").Route) => route.abort("connectionrefused");
  await page.route(`${FAKE_SERVE_URL}/**`, down);

  await expect(page.locator(".daemon")).toHaveClass(/offline/, { timeout: 15_000 });
  await expect(page.locator(".daemon")).toContainText("unreachable");
  // One notice for one cause: the sidebar keeps its last list, dimmed.
  await expect(offline).toHaveCount(1);
  await expect(offline).toContainText("Runtime offline");
  await expect(offline).toContainText("omar up -s");
  await expect(page.getByLabel("Saved chats")).toHaveClass(/stale/);
  await expect(page.locator(".history-error")).toHaveCount(0);
  await expect(page.locator(".connection-error")).toHaveCount(0);
  await expect(page.locator(".composer-status")).toHaveText("Runtime offline");
  // Writes wait; a draft can still be written.
  await expect(deploy).toBeDisabled();
  await expect(send).toBeDisabled();
  await page.getByLabel("Describe a workflow").fill("kept while offline");

  // The runtime comes back just after a health poll has failed, so the next
  // poll is seconds away: only Retry now can find it this quickly.
  await page.waitForEvent("requestfailed", (request) => request.url().endsWith("/health"));
  await page.unroute(`${FAKE_SERVE_URL}/**`, down);
  await offline.getByRole("button", { name: "Retry now" }).click();
  await expect(offline).toHaveCount(0, { timeout: 1_500 });
  await expect(page.getByLabel("Saved chats")).not.toHaveClass(/stale/);
  await expect(send).toBeEnabled();
  await expect(page.getByLabel("Describe a workflow")).toHaveValue("kept while offline");
});

test("a design the compiler rejects is reported and stays unconfirmed", async ({
  page,
}) => {
  await useFakeServe(page);
  await draftUntilProposed(page);

  // Make the daemon reject the program the way omarc would.
  await page.route("**/v1/runs", async (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    await route.fulfill({
      status: 400,
      contentType: "application/json",
      body: JSON.stringify({ error: "omarc failed: expected identifier" }),
    });
  });

  await deploy(page);

  await expect(page.locator(".connection-error")).toContainText("omarc failed");
  // Still at the gate, so the operator can fix and retry rather than losing it.
  await expect(page.locator(".connection")).toContainText("review");
  await expect(
    page.getByRole("button", { name: "Deploy", exact: true }),
  ).toBeVisible();
  // Read and put away; the design stays at the gate.
  await page.getByRole("button", { name: "Dismiss error" }).click();
  await expect(page.locator(".connection-error")).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Deploy", exact: true })).toBeVisible();
});

test("a feedback loop renders, and every arrow still points right", async ({
  page,
}) => {
  // A topology whose reaction both triggers on an action and writes back to it.
  await fake.close();
  fake = (await startFakeServe({
    stepMs: 120,
    port: FAKE_SERVE_PORT,
    snapshot: "diagram-feedback.v1.json",
  })) as FakeServe;

  await useFakeServe(page);
  await draftUntilProposed(page);

  // ELK throws on some cyclic graphs; losing a layout candidate must not lose
  // the diagram.
  await expect(page.locator(".diagram-error")).toHaveCount(0);
  await expect(page.locator(".omar-reaction")).toHaveCount(1);
  const edges = page.locator(".omar-edge");
  await expect(edges).toHaveCount(4);

  // Flow reads left to right, so a feedback edge wraps around rather than
  // doubling back: every arrowhead must sit on a rightward final segment.
  const finals = await edges.evaluateAll((paths) =>
    paths.map((path) => {
      const length = (path as SVGPathElement).getTotalLength();
      const before = (path as SVGPathElement).getPointAtLength(length - 2);
      const end = (path as SVGPathElement).getPointAtLength(length);
      return { dx: end.x - before.x, dy: end.y - before.y };
    }),
  );
  for (const { dx, dy } of finals) {
    expect(
      dx > Math.abs(dy),
      `final segment should run rightward, got dx=${dx} dy=${dy}`,
    ).toBe(true);
  }
});

test("deploying is armed, reversible, and only then shows events", async ({
  page,
}) => {
  await useFakeServe(page);
  let admissions = 0;
  page.on("request", (request) => {
    if (request.method() === "POST" && request.url().includes("/v1/runs")) {
      admissions += 1;
    }
  });
  await draftUntilProposed(page);

  // Nothing is deployed, so there are no events to look at.
  await expect(page.locator(".tabs button")).toHaveText(["Source"]);

  // Arming the deploy does not deploy.
  await page.getByRole("button", { name: "Deploy", exact: true }).click();
  await expect(
    page.getByRole("button", { name: "Confirm deploy" }),
  ).toBeVisible();
  expect(admissions, "arming must not admit a run").toBe(0);

  // And it can be backed out of.
  await page.getByRole("button", { name: "Cancel" }).click();
  await expect(
    page.getByRole("button", { name: "Deploy", exact: true }),
  ).toBeVisible();
  expect(admissions).toBe(0);

  await deploy(page);
  expect(admissions).toBe(1);

  // Deployed: events exist, and the view moves to them.
  await expect(page.locator(".tabs button")).toHaveText(["Source", "Events"]);
  await expect(page.locator(".tabs button.active")).toHaveText("Events");
  await expect(page.locator(".event-strip")).toContainText("run started");
});

test("the source view highlights OMAR, and its pane can be hidden", async ({
  page,
}) => {
  await useFakeServe(page);
  await draftUntilProposed(page);

  await page.getByRole("button", { name: "Show the source pane" }).click();
  const code = page.locator(".source-editor");
  await expect(code).toBeVisible();
  await expect(code.locator(".omar-tok-keyword").first()).toHaveText("team");
  // Backends and types are distinguished, and prompt interpolation stands out.
  await expect(code.locator(".omar-tok-agent").filter({ hasText: "Codex" }).first()).toBeVisible();
  await expect(code.locator(".omar-tok-type").first()).toHaveText("string");
  await expect(code.locator(".omar-tok-interpolation").first()).toContainText("$(");

  // Dragging the divider to the edge collapses the pane and gives the diagram
  // the width; the divider is left behind as the way to bring it back.
  const diagram = page.locator(".diagram-panel");
  const wide = (await diagram.boundingBox())!.width;
  await dragDivider(page, "Resize the source pane", 600);
  await expect(page.locator(".inspector-panel")).toBeHidden();
  expect((await diagram.boundingBox())!.width).toBeGreaterThan(wide);

  await page.getByRole("button", { name: "Show the source pane" }).click();
  await expect(code).toBeVisible();
});

test("the columns can be resized from either divider", async ({ page }) => {
  // Leave room for history plus all three resizable workspace panes.
  await page.setViewportSize({ width: 1440, height: 900 });
  await useFakeServe(page);
  await draftUntilProposed(page);

  // The source pane starts collapsed, so open it before resizing it.
  await page.getByRole("button", { name: "Show the source pane" }).click();
  const builder = page.locator(".builder-panel");
  const inspector = page.locator(".inspector-panel");
  await expect(inspector).toBeVisible();
  const before = {
    builder: (await builder.boundingBox())!.width,
    inspector: (await inspector.boundingBox())!.width,
  };

  // The conversation starts at half the window, so narrow it first — there is
  // no room to widen until something gives.
  await dragDivider(page, "Resize the conversation", -120);
  const narrowed = (await builder.boundingBox())!.width;
  expect(narrowed).toBeLessThan(before.builder - 90);

  // And back the other way.
  await dragDivider(page, "Resize the conversation", 60);
  expect((await builder.boundingBox())!.width).toBeGreaterThan(narrowed + 40);

  // The source divider runs the other way: dragging left widens the pane.
  await dragDivider(page, "Resize the source pane", -80);
  expect((await inspector.boundingBox())!.width).toBeGreaterThan(
    before.inspector + 50,
  );

  // Keyboard works too, so the layout is not mouse-only.
  const widened = (await inspector.boundingBox())!.width;
  const right = page.getByRole("separator", { name: "Resize the source pane" });
  await right.focus();
  await right.press("ArrowRight");
  expect((await inspector.boundingBox())!.width).toBeLessThan(widened);

  // A drag can never squeeze the diagram out of existence.
  const diagram = page.locator(".diagram-panel");
  await dragDivider(page, "Resize the conversation", 4000);
  expect((await diagram.boundingBox())!.width).toBeGreaterThanOrEqual(300);
});

test("a comment after a proposal does not retract the deploy gate", async ({
  page,
}) => {
  await useFakeServe(page);
  await draftUntilProposed(page);

  // Assistants comment right after proposing. Treating that as "still
  // drafting" hid the gate, so the design became undeployable.
  await expect(page.locator(".messages")).toContainText("in your queue for approval");
  await expect(page.getByRole("group", { name: "Deploy design" })).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Deploy", exact: true }),
  ).toBeVisible();
  await expect(page.locator(".connection")).toContainText("review");
});

test("dragging a panel away collapses it, and its divider brings it back", async ({
  page,
}) => {
  await useFakeServe(page);
  await draftUntilProposed(page);

  const conversation = page.locator(".builder-panel");
  const diagram = page.locator(".diagram-panel");
  await expect(conversation).toBeVisible();
  const before = (await diagram.boundingBox())!.width;

  // There are no layout buttons: the divider is the whole control.
  await dragDivider(page, "Resize the conversation", -600);
  await expect(conversation).toBeHidden();
  expect((await diagram.boundingBox())!.width).toBeGreaterThan(before);

  // What is left behind is a slim handle pointing back at what it hides.
  const handle = page.getByRole("button", { name: "Show the conversation" });
  await expect(handle).toBeVisible();
  expect((await handle.boundingBox())!.width).toBeLessThan(24);

  await handle.click();
  await expect(conversation).toBeVisible();
  expect((await conversation.boundingBox())!.width).toBeGreaterThan(200);
});

test("the conversation owns the workspace until a design splits it", async ({
  page,
}) => {
  await useFakeServe(page);

  // Nothing to show beside the conversation yet.
  const conversation = page.locator(".builder-panel");
  const workspace = (await page.locator(".workspace").boundingBox())!;
  expect((await conversation.boundingBox())!.width).toBeGreaterThan(
    workspace.width - 40,
  );
  await expect(page.locator(".diagram-panel")).toHaveCount(0);

  await draftUntilProposed(page);

  // The first design splits the workspace down the middle, diagram on the right.
  const conversationBox = (await conversation.boundingBox())!;
  const diagramBox = (await page.locator(".diagram-panel").boundingBox())!;
  expect(Math.abs(conversationBox.width - workspace.width / 2)).toBeLessThan(60);
  expect(diagramBox.x).toBeGreaterThan(conversationBox.x);
  // And it is a pure diagram: the source pane waits behind its handle.
  await expect(page.locator(".inspector-panel")).toBeHidden();
  await expect(
    page.getByRole("button", { name: "Show the source pane" }),
  ).toBeVisible();
});

test("the studio opens on a centred prompt, then settles into a thread", async ({
  page,
}) => {
  await useFakeServe(page);

  // Nothing said and no topology: the prompt is the whole screen, the way a
  // chat client opens, rather than pinned under an empty thread.
  const composer = page.locator(".prompt-box");
  const viewport = page.viewportSize()!;
  const opening = (await composer.boundingBox())!;
  const middle = opening.y + opening.height / 2;
  expect(Math.abs(middle - viewport.height / 2)).toBeLessThan(viewport.height / 4);
  await expect(page.locator(".builder-panel")).toHaveClass(/opening/);

  // A short box — five lines deep asks for an essay — as wide as the
  // conversation's, so sending the first message does not resize it.
  expect(opening.width).toBe(720);
  expect(opening.height).toBeLessThan(130);
  await expect(composer.locator("textarea")).toHaveCSS("font-size", "16px");

  await composer.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.keyboard.press("Enter");

  // Once there is a conversation it belongs at the bottom, under the thread.
  await expect(page.locator(".messages")).toContainText("Review the release plan");
  await expect(page.locator(".builder-panel")).not.toHaveClass(/opening/);
  await expect(page.locator(".message.operator .message-body p").first()).toHaveCSS("font-size", "16px");
  await expect(page.locator(".message.assistant:not(.progress) .message-body").first()).toHaveCSS("font-size", "16px");
  const threaded = (await composer.boundingBox())!;
  expect(threaded.y).toBeGreaterThan(opening.y + 100);
  expect(threaded.width).toBe(opening.width);

  // And the thread stays a centred column rather than stretching across the
  // window, which is unreadable at this width.
  const message = (await page.locator(".message").first().boundingBox())!;
  expect(message.width).toBeLessThan(viewport.width * 0.6);
  const messageCentre = message.x + message.width / 2;
  const workspace = (await page.locator(".workspace").boundingBox())!;
  expect(Math.abs(messageCentre - (workspace.x + workspace.width / 2))).toBeLessThan(40);
});

test("the workflow's buttons sit with the workflow", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);

  // Deploying acts on the topology, not on the message being written, so the
  // controls belong to the panel drawing it.
  const actions = page.locator(".diagram-heading .workflow-actions");
  await expect(actions.getByRole("button", { name: "Discard" })).toBeVisible();
  await expect(actions.getByRole("button", { name: "Deploy", exact: true })).toBeVisible();
  await expect(page.locator(".composer-actions").getByRole("button", { name: "Deploy" }))
    .toHaveCount(0);

  // Discard and Deploy sit in a row; differing heights read as sloppy.
  const boxes = await Promise.all(
    [
      actions.getByRole("button", { name: "Discard" }),
      actions.getByRole("button", { name: "Deploy", exact: true }),
    ].map(async (button) => (await button.boundingBox())!),
  );
  const [first] = boxes;
  for (const box of boxes) {
    expect(Math.round(box.height)).toBe(Math.round(first.height));
    expect(Math.round(box.y)).toBe(Math.round(first.y));
  }

  // And the stats did not get stranded in the middle by the third child.
  const stats = (await page.locator(".run-stats").boundingBox())!;
  expect(stats.x).toBeGreaterThanOrEqual(
    (await page.locator(".diagram-heading h2").boundingBox())!.x,
  );
  expect(stats.x + stats.width).toBeLessThanOrEqual(first.x + 1);
});

test("a run's controls wait while the runtime is offline", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  await deploy(page);
  // Paused, so the run keeps its controls for as long as the test needs.
  const actions = page.getByRole("group", { name: "Run controls" });
  await actions.getByRole("button", { name: "Pause" }).click();
  await expect(page.locator(".run-stats")).toContainText("paused", { timeout: 5000 });
  const resume = actions.getByRole("button", { name: "Resume" });
  const stop = actions.getByRole("button", { name: "Stop", exact: true });
  await expect(resume).toBeEnabled();

  const down = (route: import("@playwright/test").Route) => route.abort("connectionrefused");
  await page.route(`${FAKE_SERVE_URL}/**`, down);
  await expect(page.locator(".runtime-offline")).toBeVisible({ timeout: 15_000 });
  await expect(resume).toBeDisabled();
  await expect(stop).toBeDisabled();
  await expect(stop).toHaveAttribute("title", "Runtime offline");

  await page.unroute(`${FAKE_SERVE_URL}/**`, down);
  await page.locator(".runtime-offline").getByRole("button", { name: "Retry now" }).click();
  await expect(page.locator(".runtime-offline")).toHaveCount(0);
  await expect(resume).toBeEnabled();
  await expect(stop).toBeEnabled();
});

test("a run can be paused and resumed from the panel that shows it", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  // The run's controls live with its timeline, not in the heading: a pause
  // lands at a tag, a resume continues from one. Before a run, none.
  const actions = page.getByRole("group", { name: "Run controls" });
  await expect(actions).toHaveCount(0);

  await deploy(page);
  const pause = actions.getByRole("button", { name: "Pause" });
  await expect(pause).toBeEnabled();
  await pause.click();

  // A pause lands at the next tag boundary, after a checkpoint, so the
  // button has to say it was heard.
  await expect(actions.getByRole("button", { name: "Pausing…" })).toBeDisabled();
  // A stop still outranks it, in case the capture never lands.
  await expect(actions.getByRole("button", { name: "Stop", exact: true })).toBeEnabled();

  // Parked: the picture stays, labelled paused, and what is left to offer is
  // to continue, or to give the run up (a paused run holds its team).
  await expect(page.locator(".run-stats")).toContainText("paused", { timeout: 5000 });
  const resume = actions.getByRole("button", { name: "Resume" });
  await expect(resume).toBeVisible();
  await expect(actions.getByRole("button", { name: "Stop", exact: true })).toBeEnabled();
  await expect(actions.getByRole("button", { name: "Pause" })).toHaveCount(0);

  // A reload finds the parked run as it was: its diagram server is gone,
  // but serve kept the picture, so the controls and the timeline come back.
  await page.reload();
  await expect(page.locator(".run-stats")).toContainText("paused", { timeout: 5000 });
  await expect(actions.getByRole("button", { name: "Resume" })).toBeVisible();

  // A paused run rolls back from the timeline: checkpoints are marks at the
  // tags they completed, a mark opens a preview of what it holds, and the
  // preview is where "continue from here" is committed.
  await page.getByRole("button", { name: /Run timeline/ }).click();
  const timeline = page.getByLabel("Logical timeline");
  // Ticks stand on the track itself, one per checkpoint.
  await expect(timeline.getByLabel("Checkpoints").getByRole("button")).toHaveCount(2);
  await timeline.getByRole("button", { name: "Checkpoint #1" }).click();
  const preview = timeline.getByLabel("Checkpoint preview");
  await expect(preview).toContainText("Checkpoint #1 · manual");
  await expect(preview).toContainText("after tag");
  // What it holds stays in the file viewer; the preview is the tag and the
  // way back to it, which must be on screen without scrolling the panel.
  await expect(preview).not.toContainText("workspace");
  const rollback = preview.getByRole("button", { name: "Roll back to this checkpoint" });
  await expect(rollback).toBeEnabled();
  await expect(rollback).toBeInViewport();
  await rollback.click();
  // Committed: this checkpoint is now where a resume continues from, and
  // the newer one is still listed — nothing was deleted.
  await expect(preview).toContainText("A resume continues from here.");
  await expect(timeline.getByLabel("Checkpoints").getByRole("button")).toHaveCount(2);

  await resume.click();
  // Back to a live run, with its controls beside the open timeline.
  await expect(actions.getByRole("button", { name: "Pause" })).toBeEnabled();
  await expect(actions.getByRole("button", { name: "Stop", exact: true })).toBeEnabled();
  await expect(actions.getByRole("button", { name: "Resume" })).toHaveCount(0);
});

test("an edited source is applied to the run, and the change marks the timeline", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  await deploy(page);
  // Paused, so the fake's short walk cannot end under the test. Pausing,
  // applying and resuming a running run is the daemon's, and covered against
  // the real one by tests/ci/team_mutation.py.
  const actions = page.getByRole("group", { name: "Run controls" });
  await actions.getByRole("button", { name: "Pause" }).click();
  await expect(page.locator(".run-stats")).toContainText("paused", { timeout: 5000 });
  const apply = actions.getByRole("button", { name: "Apply edits" });
  await expect(apply).toBeEnabled();

  // Nothing edited: nothing to apply, and the run is left alone.
  await apply.click();
  await expect(page.getByText("there is nothing to apply")).toBeVisible();

  // An edit is previewed as the plan the daemon would run, before anything
  // happens to the run.
  await page.getByRole("button", { name: "Show the source pane" }).click();
  await page.getByRole("tab", { name: "Source" }).click();
  const editor = page.getByLabel("OMAR program");
  // The edit is shown against what the run executes as it is typed: a
  // changed line is its old text in red above its new text in green.
  await expect(page.locator(".source-editor .cm-changedLine")).toHaveCount(0);
  await editor.locator(".cm-line", { hasText: "Find risks and omissions" }).click();
  await editor.press("End");
  await editor.pressSequentially(" Note any gaps.");
  const added = page.locator(".source-editor .cm-changedLine");
  await expect(added).toHaveCount(1);
  await expect(added).toContainText("Find risks and omissions in this plan: Note any gaps.");
  await expect(page.locator(".source-editor .cm-deletedChunk")).toHaveText(/^\s*Find risks and omissions in this plan:\s*$/);
  await apply.click();
  const plan = page.getByLabel("Mutation plan");
  // The operator reviews code, not the instructions that carry it out.
  await expect(plan).toContainText("green lines are added, red lines removed");
  await expect(plan).not.toContainText("update_reaction");
  await expect(plan).toContainText("stays paused");
  await plan.getByRole("button", { name: "Apply" }).click();
  await expect(plan).toHaveCount(0);
  await expect(page.getByText("The change was not applied")).toHaveCount(0);
  // Applied to a paused run, it stays paused until resumed.
  await expect(actions.getByRole("button", { name: "Resume" })).toBeVisible();
  // What the run executes now is the edit, so nothing is marked changed.
  await expect(page.locator(".source-editor .cm-changedLine")).toHaveCount(0);

  // On the timeline the change is a mark of its own, in its own colour,
  // whose preview lists what changed; it is where a resume continues.
  await page.getByRole("button", { name: /Run timeline/ }).click();
  const timeline = page.getByLabel("Logical timeline");
  const mark = timeline.getByRole("button", { name: "Checkpoint #3" });
  await expect(mark).toHaveClass(/mutation/);
  await expect(timeline.getByRole("button", { name: "Checkpoint #2" })).not.toHaveClass(/mutation/);
  await mark.click();
  const preview = timeline.getByLabel("Checkpoint preview");
  await expect(preview).toContainText("Checkpoint #3 · mutation");
  await expect(preview.getByLabel("Mutation")).toContainText("update_reaction review.reaction.0");
  await expect(preview).toContainText("A resume continues from here.");

  await actions.getByRole("button", { name: "Resume" }).click();
  await expect(actions.getByRole("button", { name: "Resume" })).toHaveCount(0);
});

test("asked mid-run, the assistant's change is offered as a plan for the live run", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  await deploy(page);
  const actions = page.getByRole("group", { name: "Run controls" });
  // Paused, so the fake's short walk cannot end under the test.
  await actions.getByRole("button", { name: "Pause" }).click();
  await expect(page.locator(".run-stats")).toContainText("paused", { timeout: 5000 });

  // The proposal is a change to this run, not a new design to deploy.
  const ask = async () => {
    await page.getByLabel("Describe a workflow").fill("Tighten the reviewer");
    await page.getByLabel("Draft workflow").click();
  };
  await ask();
  const plan = page.getByLabel("Mutation plan");
  await expect(plan).toContainText("OMAR proposes changes to the run");
  // The change is scrolled into view and marked as added.
  await expect(page.locator(".source-editor .cm-changedLine", { hasText: "tightened by OMAR" })).toBeVisible();
  await expect(page.getByRole("group", { name: "Deploy design" })).toHaveCount(0);

  // Declined, the source is the running program again.
  await plan.getByRole("button", { name: "Decline" }).click();
  await expect(plan).toHaveCount(0);
  await expect(page.getByLabel("OMAR program")).not.toContainText("tightened by OMAR");
  await expect(page.locator(".source-editor .cm-changedLine")).toHaveCount(0);

  // Accepted, it is applied to the run and marks the timeline.
  await ask();
  await plan.getByRole("button", { name: "Apply" }).click();
  await expect(plan).toHaveCount(0);
  await expect(page.getByText("The change was not applied")).toHaveCount(0);
  await expect(actions.getByRole("button", { name: "Resume" })).toBeVisible();
  await page.getByRole("button", { name: /Run timeline/ }).click();
  await expect(page.getByLabel("Logical timeline").getByRole("button", { name: "Checkpoint #3" })).toHaveClass(/mutation/);
  await expect(page.getByLabel("OMAR program")).toContainText("tightened by OMAR");
  // After it, an edit by hand is read against the program the run now has.
  await expect(page.locator(".source-editor .cm-changedLine")).toHaveCount(0);
  const editor = page.getByLabel("OMAR program");
  await editor.locator(".cm-line", { hasText: "tightened by OMAR" }).click();
  await editor.press("End");
  await editor.pressSequentially(" and by hand");
  await expect(page.locator(".source-editor .cm-changedLine")).toContainText("tightened by OMAR and by hand");
});

test("the confirmation chooses what the run keeps and how it checkpoints", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  await page.getByRole("button", { name: "Deploy", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: /Deploy/ });
  // Defaults: files go with the run, and no checkpoints until enabled.
  const keep = dialog.getByRole("checkbox", { name: "Keep workspace files after the run ends" });
  await expect(keep).not.toBeChecked();
  const enable = dialog.getByRole("checkbox", { name: "Enable checkpoints" });
  await expect(enable).not.toBeChecked();
  await expect(dialog.getByLabel("Checkpoint cadence")).toHaveCount(0);
  // Enabled, the cadence starts at every physical hour.
  await enable.check();
  const cadence = dialog.getByLabel("Checkpoint cadence");
  await expect(cadence).toHaveValue("hour");
  // A custom period that adds up to nothing cannot be confirmed.
  await cadence.selectOption("custom");
  await expect(dialog.getByRole("alert")).toContainText("above zero");
  await expect(dialog.getByRole("button", { name: "Confirm deploy" })).toBeDisabled();
  await dialog.getByLabel("Checkpoint clock").selectOption("logical");
  await dialog.getByLabel("Period hours").fill("2");
  await dialog.getByLabel("Period minutes").fill("30");
  await expect(dialog.getByRole("alert")).toHaveCount(0);
  await keep.check();
  await dialog.getByRole("button", { name: "Confirm deploy" }).click();
  await expect(page.locator(".connection")).toContainText("observing");
  // What the daemon was asked for.
  const runs = await (await page.request.get(`${fake.url}/v1/runs`)).json();
  const options = await (await page.request.get(`${fake.url}/v1/runs/${runs.runs[0].run_id}/options`)).json();
  expect(options).toEqual({ keep_workspaces: true, checkpoint_period: "logical:2h30m", sandbox: false, no_sandbox: true });
});

test("checkpoints are off unless enabled", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  await page.getByRole("button", { name: "Deploy", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: /Deploy/ });
  await expect(dialog.getByRole("checkbox", { name: "Enable checkpoints" })).not.toBeChecked();
  await dialog.getByRole("button", { name: "Confirm deploy" }).click();
  await expect(page.locator(".connection")).toContainText("observing");
  const runs = await (await page.request.get(`${fake.url}/v1/runs`)).json();
  const options = await (await page.request.get(`${fake.url}/v1/runs/${runs.runs[0].run_id}/options`)).json();
  expect(options).toEqual({ keep_workspaces: false, checkpoint_period: "off", sandbox: false, no_sandbox: true });
});

test("the file viewer shows the current run's instances only", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  // The workflow is available before deployment; run workspaces are still empty.
  await page.getByRole("button", { name: "Files & versions" }).click();
  const viewer = page.getByRole("dialog", { name: "Files" });
  await expect(viewer.getByRole("tab", { name: "Workflow", exact: true })).toHaveAttribute("aria-selected", "true");
  await viewer.getByRole("tab", { name: "Run workspaces & versions" }).click();
  await expect(viewer).toContainText("No run in this chat yet");
  await viewer.getByRole("button", { name: "Close files" }).click();
  await deploy(page);
  await expect(page.locator(".connection")).toContainText("observing");
  await page.getByRole("button", { name: "Files & versions" }).click();
  const instances = viewer.getByLabel("Team workspace");
  await expect(instances.locator("option")).toHaveCount(1);
  await expect(instances.locator("option")).toContainText("leader");
  await expect(viewer.getByRole("navigation", { name: "Workspace files" })).toContainText("notes.txt");
});

test("a run stuck mid-tag can be hard stopped, after a confirmation", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  await deploy(page);
  const actions = page.getByRole("group", { name: "Run controls" });
  const hard = actions.getByRole("button", { name: "Hard stop" });
  await expect(hard).toBeEnabled();

  // Destructive, so it asks; declining leaves the run alone.
  page.once("dialog", (dialog) => void dialog.dismiss());
  await hard.click();
  await expect(page.locator(".run-stats")).toContainText("running");

  page.once("dialog", (dialog) => {
    expect(dialog.message()).toContain("writes are dropped");
    void dialog.accept();
  });
  await hard.click();
  // An ending the operator asked for, not a failure.
  await expect(page.locator(".run-stats")).toContainText("hard_stopped", { timeout: 5000 });
  await expect(page.locator(".connection")).toContainText("finished", { timeout: 5000 });
  await expect(page.locator(".connection-error")).toHaveCount(0);
  await expect(hard).toHaveCount(0);
});

test("a run can be stopped from the panel that shows it", async ({ page }) => {
  // Until now the only way to end a run started from the UI was to leave the
  // UI and type `omar stop` in a terminal.
  await useFakeServe(page);
  await draftUntilProposed(page);

  // The eyebrow says which topology is on screen: this one has not run.
  await expect(page.locator(".diagram-heading .eyebrow")).toHaveText("PROPOSED TOPOLOGY");
  // Stop belongs to the run's timeline, where a stop lands on a tag.
  const actions = page.getByRole("group", { name: "Run controls" });
  await expect(actions.getByRole("button", { name: "Stop", exact: true })).toHaveCount(0);

  await deploy(page);
  await expect(page.locator(".diagram-heading .eyebrow")).toHaveText("WORKFLOW TOPOLOGY");

  const stop = actions.getByRole("button", { name: "Stop", exact: true });
  await expect(stop).toBeEnabled();
  await stop.click();

  // A graceful stop lands at the next tag boundary, so the button has to say
  // it was heard. One that just went quiet would read as hung.
  await expect(actions.getByRole("button", { name: "Stopping…" })).toBeDisabled();

  // And when the run ends the control goes with it -- there is nothing left to
  // stop, and a button still offering to would be lying.
  await expect(actions.getByRole("button", { name: /Stop/ })).toHaveCount(0, {
    timeout: 5000,
  });

  // A stop is the ending it asked for, not a failure. The run settles to
  // `stopped`, which the client has to both accept as a status and read as an
  // ordinary end -- it did neither, and the run came to rest looking broken.
  await expect(page.locator(".connection")).toContainText("finished", {
    timeout: 5000,
  });
  await expect(page.locator(".connection-error")).toHaveCount(0);
});

test("discarding puts the topology away too", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  await expect(page.locator(".diagram-panel")).toBeVisible();

  await page.getByRole("button", { name: "Discard" }).click();

  // Leaving the diagram up implies a design is still in play.
  await expect(page.locator(".diagram-panel")).toHaveCount(0);
  await expect(page.locator(".builder-panel")).toHaveClass(/solo/);

  // And the next proposal brings it back, split as the first one was.
  await draftUntilProposed(page);
  await expect(page.locator(".diagram-panel")).toBeVisible();
});

test("a discarded design stays discarded after a reload", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  const saved = page.waitForResponse((response) => response.request().method() === "POST" && response.url().endsWith("/v1/workflow"));
  await page.getByRole("button", { name: "Discard" }).click();
  expect((await saved).ok()).toBe(true);

  await page.reload();
  // The transcript is kept; the proposal in it is not offered again.
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await expect(page.locator(".message.assistant").last()).toBeVisible();
  await expect(page.getByRole("group", { name: "Deploy design" })).toBeHidden();
  await expect(page.locator(".diagram-panel")).toHaveCount(0);

  // A newer proposal still shows.
  await draftUntilProposed(page);
  await expect(page.locator(".diagram-panel")).toBeVisible();
});

test("a zoomed diagram stays put while the run updates it", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);

  const view = page.locator(".diagram-canvas > g");
  await expect(view).toBeVisible();
  // Zoom in deliberately, the way an operator inspecting a reaction would.
  await page.getByRole("button", { name: "Zoom in" }).click();
  await page.getByRole("button", { name: "Zoom in" }).click();
  const zoomed = (await view.getAttribute("transform"))!;

  // The run republishes the snapshot on every event; none of that should
  // reclaim the view.
  await deploy(page);
  await expect(page.locator(".connection")).toContainText("finished", {
    timeout: 30_000,
  });
  expect(await view.getAttribute("transform")).toBe(zoomed);

  // Fit is still one click away when it is actually wanted. It eases back
  // rather than cutting, so this settles rather than reading straight away.
  await page.getByRole("button", { name: "Fit" }).click();
  await expect
    .poll(() => view.getAttribute("transform"), { timeout: 3000 })
    .not.toBe(zoomed);
});

test("commentary keeps the wait alive rather than ending it", async ({ page }) => {
  await fake.close();
  fake = (await startFakeServe({ stepMs: 3000, port: FAKE_SERVE_PORT })) as FakeServe;
  await useFakeServe(page);

  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.keyboard.press("Enter");

  // The assistant narrates while it works. That is the point of the feature —
  // ending the wait on it would put the operator back in the dark.
  await expect(page.locator(".message.progress")).toContainText(
    "Reading the ports",
  );
  await expect(page.locator(".waiting")).toBeVisible();
  await expect(page.locator(".connection")).toContainText("drafting");

  // A real reply does end it.
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await expect(page.locator(".waiting")).toBeHidden();
  await expect(page.locator(".connection")).toContainText("idle");

  // Commentary is present but recessive, so it does not compete with the reply.
  const commentary = page.locator(".message.progress").first();
  const reply = page.locator(".message.assistant:not(.progress)").first();
  const sizeOf = async (row: typeof commentary) =>
    row.locator(".message-body").evaluate((el) => getComputedStyle(el).fontSize);
  expect(parseFloat(await sizeOf(commentary))).toBeLessThan(
    parseFloat(await sizeOf(reply)),
  );
});

test("selecting components names them for the assistant", async ({ page }) => {
  await useFakeServe(page);

  // A design has to exist before there is anything to point at.
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  // A message sent mid-reply queues; answer the question first.
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();
  await expect(page.getByRole("group", { name: "Deploy design" })).toBeVisible();

  // Nothing is selected until the operator says so.
  await expect(page.locator(".selection-bar")).toBeHidden();

  const port = page.locator(".omar-port-group").first();
  await port.locator(".omar-port").click();
  await expect(page.locator(".selection-bar")).toContainText("selected");
  await expect(port).toHaveClass(/selected/);

  const reaction = page.locator(".omar-reaction").first();
  await reaction.locator(".omar-reaction-body").click();
  const bar = page.locator(".selection-label");
  const listed = (await bar.textContent()) ?? "";
  expect(listed.startsWith("[") && listed.includes(",")).toBe(true);

  // Clicking again takes it back out.
  await reaction.locator(".omar-reaction-body").click();
  await expect(reaction).not.toHaveClass(/selected/);

  // The selection rides along with the message rather than being decoration.
  let sent: string[] | undefined;
  await page.route("**/v1/chat", async (route) => {
    if (route.request().method() === "POST") {
      sent = JSON.parse(route.request().postData() ?? "{}").selection;
    }
    await route.fallback();
  });
  await page.getByLabel("Describe a workflow").fill("make this one retry");
  await page.getByLabel("Draft workflow").click();

  await expect(page.locator(".messages")).toContainText("make this one retry");
  expect(sent).toHaveLength(1);
  // And the thread keeps it, so the exchange still reads later.
  await expect(page.locator(".message.operator").last()).toContainText(
    `[${sent?.[0]}]`,
  );

  // Sending consumes it; the next message must not inherit it silently.
  await expect(page.locator(".selection-bar")).toBeHidden();
});

test("dragging the canvas pans it rather than selecting what is under it", async ({
  page,
}) => {
  // Selection made the canvas claim the pointer only once a drag starts, since
  // a captured pointer delivers the click to the canvas instead of the node.
  // Panning has to keep working across that change.
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  // A message sent mid-reply queues; answer the question first.
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();
  await expect(page.getByRole("group", { name: "Deploy design" })).toBeVisible();

  const scene = page.locator(".diagram-canvas > g").first();
  const before = await scene.getAttribute("transform");

  // Start the drag on a node, so this also proves a drag is not a click.
  const port = page.locator(".omar-port-group .omar-port").first();
  const box = (await port.boundingBox())!;
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width / 2 + 90, box.y + box.height / 2 + 40, {
    steps: 12,
  });
  await page.mouse.up();

  expect(await scene.getAttribute("transform")).not.toBe(before);
  await expect(page.locator(".selection-bar")).toBeHidden();
});

test("double clicking a running reaction opens its agent's terminal", async ({
  page,
}) => {
  await showTerminal(page);
  await useFakeServe(page);

  // Agents only exist once a run is going, so get there first.
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  // A message sent mid-reply queues; answer the question first.
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();
  await page.getByRole("button", { name: "Deploy", exact: true }).click();
  await page.getByRole("button", { name: "Confirm deploy" }).click();
  await expect(page.locator(".connection")).toContainText("observing");

  const terminal = page.getByRole("dialog");
  await expect(terminal).toBeHidden();

  await page.locator(".omar-reaction .omar-reaction-body").first().dblclick();
  await expect(terminal).toBeVisible();

  // The viewer adopts the agent's geometry rather than imposing its own.
  await expect(terminal).toContainText(/\d+×\d+ · attached/);
  // The agent's screen arrives, and the heading names whose it is.
  await expect(terminal.locator(".xterm")).toContainText("flow.planner");

  // Typing goes up the same socket; the fake echoes it back as screen output.
  await page.keyboard.type("whoami");
  await expect(terminal.locator(".xterm")).toContainText("whoami");

  // Closing detaches and leaves the studio as it was.
  await page.getByRole("button", { name: "Close terminal" }).click();
  await expect(terminal).toBeHidden();
  await expect(page.locator(".connection")).toContainText(/observing|finished/);
});

test("a finished run leaves nothing running and still opens a terminal", async ({
  page,
}) => {
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  // A message sent mid-reply queues; answer the question first.
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();
  await page.getByRole("button", { name: "Deploy", exact: true }).click();
  await page.getByRole("button", { name: "Confirm deploy" }).click();
  await expect(page.locator(".connection")).toContainText("finished");

  // The per-run diagram server dies with the run, so the refetch that follows
  // the closing events can lose the race. The events themselves say what
  // happened, and nothing can still be running once the run is over.
  await expect(page.locator(".omar-reaction.running")).toHaveCount(0);
  const reactions = page.locator(".omar-reaction");
  await expect(reactions).not.toHaveCount(0);
  // Completed is a fact about the tag a task ran at: the last tag's task
  // reads completed, the earlier ones read idle again.
  await expect(reactions.last()).toContainText("completed");
  await expect(reactions.first()).toContainText("idle");

  // The agents outlive the run, so their terminals are still reachable.
  await page.locator(".omar-reaction .omar-reaction-body").first().dblclick();
  await expect(page.getByRole("dialog")).toBeVisible();
});

test("each instance is drawn as its own container", async ({ page }) => {
  // Captured from a real run of a two-team program, so this is the runtime's
  // own answer rather than a hand-written shape.
  await fake.close();
  fake = (await startFakeServe({
    stepMs: 30,
    port: FAKE_SERVE_PORT,
    snapshot: "diagram-two-instances.v1.json",
  })) as FakeServe;
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("smoke test");
  await page.getByLabel("Draft workflow").click();
  await page.getByLabel("Describe a workflow").fill("go");
  await page.getByLabel("Draft workflow").click();

  // One box per instantiation, each titled with the team it came from and
  // the instance.
  const containers = page.locator(".omar-team");
  await expect(containers).toHaveCount(2);
  // The runtime reports instances in name order; the layout places them by
  // data flow, so compare the set rather than the sequence.
  const names = await page.locator(".omar-team-name").allTextContents();
  expect(names.sort()).toEqual(["checker", "producer"]);
  const classes = await page.locator(".omar-team-class").allTextContents();
  expect(classes.sort()).toEqual(["CHECKER", "PRODUCER"]);

  // Ports read locally: the container already says `producer`, so repeating it
  // on every port is what pushed the labels into the shapes.
  const labels = await page.locator(".omar-port-label").allTextContents();
  expect(labels.sort()).toEqual(["draft", "draft", "request", "result"]);

  // And the containers are genuinely apart, not one box drawn twice: the
  // producer's box ends before the checker's begins.
  const spans = await Promise.all(
    (await containers.all()).map(async (box) => (await box.boundingBox())!),
  );
  spans.sort((left, right) => left.x - right.x);
  expect(spans[0].x + spans[0].width).toBeLessThanOrEqual(spans[1].x + 1);
});

test("an edge inside a container is drawn inside it", async ({ page }) => {
  // ELK reports an edge's route relative to the deepest node holding both of
  // its ends, whatever node the edge was declared on. Declaring them all at the
  // root offset every inside-a-container edge by the canvas origin instead, so
  // they were drawn as long diagonals across the whole diagram.
  await fake.close();
  fake = (await startFakeServe({
    stepMs: 30,
    port: FAKE_SERVE_PORT,
    snapshot: "diagram-five-instances.v1.json",
  })) as FakeServe;
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("five containers");
  await page.getByLabel("Draft workflow").click();
  await page.getByLabel("Describe a workflow").fill("go");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".omar-team")).toHaveCount(5);

  const auditor = (await page
    .locator(".omar-team")
    .filter({ hasText: "auditor" })
    .first()
    .boundingBox())!;

  // Every edge from one of the auditor's own ports to its own reaction has to
  // stay within the auditor's box.
  const inside = page.locator(
    '[data-id^="trigger::auditor."][data-id$="auditor.reaction.0"]',
  );
  await expect(inside).not.toHaveCount(0);
  for (const edge of await inside.all()) {
    const box = (await edge.boundingBox())!;
    expect(box.x).toBeGreaterThanOrEqual(auditor.x - 20);
    expect(box.x + box.width).toBeLessThanOrEqual(auditor.x + auditor.width + 20);
  }

  // And no port sits on the container's own title.
  const title = (await page
    .locator(".omar-team")
    .filter({ hasText: "auditor" })
    .locator(".omar-team-kind")
    .first()
    .boundingBox())!;
  for (const label of await page.locator(".omar-port-label").all()) {
    const box = (await label.boundingBox())!;
    const overlaps =
      box.x < title.x + title.width &&
      box.x + box.width > title.x &&
      box.y < title.y + title.height &&
      box.y + box.height > title.y;
    expect(overlaps).toBe(false);
  }
});

test("the composer says which assistant is answering, and can change it", async ({
  page,
}) => {
  await useFakeServe(page);

  // With no run to report on, the corner names the backend instead.
  const trigger = page.getByRole("button", { name: /Codex/ });
  await expect(trigger).toBeVisible();
  await expect(page.locator(".composer-status")).toBeHidden();

  await trigger.click();
  const menu = page.getByRole("menu");
  await expect(menu).toBeVisible();
  // Only connected backends are offered, each with how it is signed in;
  // the rest are a click away on the Backends page.
  await expect(menu.getByRole("menuitem")).toHaveText([
    "Claude CodeClaude Max",
    "CodexChatGPT✓",
    "Connect more backends…",
  ]);

  // It opens upward: it lives at the bottom of the composer.
  const menuBox = (await menu.boundingBox())!;
  const triggerBox = (await trigger.boundingBox())!;
  expect(menuBox.y + menuBox.height).toBeLessThanOrEqual(triggerBox.y + 1);

  // Choosing another restarts the assistant, so it asks first.
  await menu.getByRole("menuitem", { name: /Claude Code/ }).click();
  await expect(page.locator(".backend-confirm")).toContainText(
    "session is lost",
  );
  await page.getByRole("button", { name: "Restart" }).click();

  await expect(page.getByRole("button", { name: /Claude Code/ })).toBeVisible();
});

test("no backend can be chosen before its status is known", async ({ page }) => {
  let answer: () => void = () => {};
  const held = new Promise<void>((resolve) => (answer = resolve));
  // Held from load, when the menu first asks.
  await page.route("**/v1/agent/backends", async (route) => {
    await held;
    await route.continue();
  });
  await useFakeServe(page);

  await page.getByRole("button", { name: /Codex/ }).click();
  const menu = page.getByRole("menu");
  // Still asking: only the current one, so a signed-out one cannot slip
  // through and nothing is listed only to vanish.
  await expect(menu.getByRole("menuitem")).toHaveText([/^Codex/]);
  await expect(menu.getByRole("menuitem", { name: /Claude Code/ })).toHaveCount(0);

  answer();
  await expect(menu.getByRole("menuitem", { name: /Claude Code/ })).toBeEnabled();
  await expect(menu.getByRole("menuitem", { name: /Cursor/ })).toBeHidden();
});

test("the backend menu opens on the status asked at load, and a new ask changes nothing shown", async ({
  page,
}) => {
  // Asked at load, by the menu and by the check for a first sign-in; once
  // those have answered, every later ask hangs.
  let answered = 0;
  page.on("response", (response) => {
    if (response.url().endsWith("/v1/agent/backends")) answered += 1;
  });
  await useFakeServe(page);
  const trigger = page.getByRole("button", { name: /Codex/ });
  await expect(trigger).toBeVisible();
  await expect.poll(() => answered).toBeGreaterThanOrEqual(2);
  let asks = 0;
  await page.route("**/v1/agent/backends", async (route) => {
    asks += 1;
    await new Promise<void>(() => {});
    await route.continue();
  });

  await trigger.click();
  const menu = page.getByRole("menu");
  // Open at once on what load asked, though the open's own ask hangs.
  await expect(menu.getByRole("menuitem")).toHaveText([
    "Claude CodeClaude Max",
    "CodexChatGPT✓",
    "Connect more backends…",
  ]);
  await expect(menu.getByRole("menuitem", { name: /Claude Code/ })).toBeEnabled();
  await expect.poll(() => asks).toBeGreaterThanOrEqual(1);
});

test("a backend the runtime finds signed out is refused with how to sign in", async ({
  page,
}) => {
  await useFakeServe(page);
  // Signed out since the menu last asked; the runtime checks again.
  await page.route("**/v1/agent/backend", (route) =>
    route.fulfill({
      status: 409,
      json: { error: "claude is not signed in; run `omar connect claude`" },
    }),
  );
  await page.getByRole("button", { name: /Codex/ }).click();
  await page.getByRole("menu").getByRole("menuitem", { name: /Claude Code/ }).click();
  await page.getByRole("button", { name: "Restart" }).click();

  await expect(page.locator(".backend-error")).toHaveText(
    "claude is not signed in; run `omar connect claude`",
  );
  await expect(page.getByRole("button", { name: /Codex/ })).toBeVisible();
});

test("a failed status check blocks switching until a retry answers", async ({
  page,
}) => {
  // Failing from load, when the menu first asks.
  await page.route("**/v1/agent/backends", (route) =>
    route.fulfill({ status: 500, json: { error: "boom" } }),
  );
  await useFakeServe(page);

  await page.getByRole("button", { name: /Codex/ }).click();
  const menu = page.getByRole("menu");
  // Only a missing endpoint means an older runtime; a failure is not one.
  await expect(menu.getByRole("alert")).toContainText("Couldn't check backends");
  await expect(menu.getByRole("menuitem", { name: /Claude Code/ })).toHaveCount(0);

  await page.unroute("**/v1/agent/backends");
  await menu.getByRole("button", { name: "Retry" }).click();
  await expect(menu.getByRole("alert")).toBeHidden();
  await expect(menu.getByRole("menuitem", { name: /Claude Code/ })).toBeEnabled();
  await expect(menu.getByRole("menuitem", { name: /Cursor/ })).toBeHidden();
});

test("a backend is connected from the Backends page, in a terminal that closes once it is", async ({
  page,
}) => {
  await useFakeServe(page);
  await page.getByRole("button", { name: /Codex/ }).click();
  await page.getByRole("menuitem", { name: "Connect more backends…" }).click();

  const backends = page.getByRole("dialog", { name: "Backends" });
  await expect(backends).toContainText("2 of 6 connected.");
  await expect(backends.getByRole("listitem")).toHaveText([
    /Claude CodeConnected · Claude Max.*v9\.9\.9 · untested, may break; report issues/,
    /CodexConnected · ChatGPT.*v0\.160\.0/,
    /CursorNot signed in.*Connect/,
    /opencodeUnknown · no answer.*Connect/,
    /piNot installed.*Connect/,
    /agyNot installed.*Connect/,
  ]);

  // The same `omar connect cursor` as on the command line, in a terminal.
  await backends.getByRole("button", { name: "Connect Cursor" }).click();
  const terminal = page.getByRole("dialog", { name: "Terminal for Connect Cursor" });
  await expect(terminal).toContainText("cursor $");
  await page.keyboard.press("Enter");

  // Once cursor reports connected, the terminal goes on its own.
  await expect(terminal).toBeHidden({ timeout: 10_000 });
  await expect(backends.getByRole("listitem").nth(2)).toHaveText(
    /CursorConnected · fake sign-in/,
  );
  await expect(backends).toContainText("3 of 6 connected.");

  await backends.getByRole("button", { name: "Close" }).click();
  await page.getByRole("button", { name: /Codex/ }).click();
  await expect(page.getByRole("menuitem", { name: /Cursor/ })).toBeEnabled();
});

test("a backend is set up for sandboxes from the Backends page", async ({ page }) => {
  await useFakeServe(page);
  await page.getByRole("button", { name: /Codex/ }).click();
  await page.getByRole("menuitem", { name: "Connect more backends…" }).click();

  const backends = page.getByRole("dialog", { name: "Backends" });
  // Each backend says whether sandboxed teams can use it.
  await expect(backends.getByRole("listitem").first()).toHaveText(
    /Claude CodeConnected · Claude MaxSandboxes · not connected/,
  );
  await expect(backends.getByRole("listitem").nth(1)).toHaveText(/Sandboxes · ChatGPT/);
  await expect(backends.getByRole("button", { name: "Set up Codex for sandboxes" })).toHaveCount(0);

  // `omar connect claude --sandbox`, in the same kind of terminal.
  await backends.getByRole("button", { name: "Set up Claude Code for sandboxes" }).click();
  const terminal = page.getByRole("dialog", { name: "Terminal for Set up Claude Code for sandboxes" });
  await expect(terminal).toContainText("claude $");
  await expect(terminal).toContainText("inside a sandbox");
  await page.keyboard.press("Enter");

  // `omar connect --sandbox` checks the key in a sandbox itself; when it
  // ends, so does the terminal, and the row reads the new sign-in.
  await expect(terminal).toBeHidden({ timeout: 10_000 });
  await expect(backends.getByRole("listitem").first()).toHaveText(
    /Claude CodeConnected · Claude MaxSandboxes · anthropic key/,
  );
  await expect(backends.getByRole("button", { name: "Set up Claude Code for sandboxes" })).toHaveCount(0);
});

test("the confirmation opts a run into sandboxes", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  await page.getByRole("button", { name: "Deploy", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: /Deploy/ });
  // Off unless the runtime turns sandboxes on.
  const sandbox = dialog.getByRole("checkbox", { name: "Run each team in a Docker Sandbox" });
  await expect(sandbox).not.toBeChecked();
  await expect(dialog).toContainText("Agents run on this machine");
  await sandbox.check();
  await expect(dialog).toContainText("must be connected for sandboxes");
  await dialog.getByRole("button", { name: "Confirm deploy" }).click();
  await expect(page.locator(".connection")).toContainText("observing");
  const runs = await (await page.request.get(`${fake.url}/v1/runs`)).json();
  const options = await (await page.request.get(`${fake.url}/v1/runs/${runs.runs[0].run_id}/options`)).json();
  expect(options).toMatchObject({ sandbox: true, no_sandbox: false });
  // Each team's box says it runs in a sandbox, and which one.
  const team = page.locator(".omar-team.sandboxed").first();
  await expect(team).toBeVisible();
  await expect(team.locator(".omar-team-sandbox")).toHaveCount(1);
  await expect(team.locator(".omar-team-kind")).toContainText("sandbox");
  await expect(team).toHaveAttribute("data-sandbox", /^omar-team-/);
  await expect(page.getByLabel("Diagram legend")).toContainText("sandbox");
});

test("a run on the host draws no sandbox", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  await page.getByRole("button", { name: "Deploy", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: /Deploy/ });
  await dialog.getByRole("button", { name: "Confirm deploy" }).click();
  await expect(page.locator(".connection")).toContainText("observing");
  await expect(page.locator(".omar-team").first()).toBeVisible();
  await expect(page.locator(".omar-team.sandboxed")).toHaveCount(0);
  await expect(page.getByLabel("Diagram legend")).not.toContainText("sandbox");
});

test("without Docker Sandboxes the confirmation offers none", async ({ page }) => {
  await useFakeServe(page);
  await page.route("**/v1/agent", async (route) => {
    const response = await route.fetch();
    const body = await response.json();
    await route.fulfill({ response, json: { ...body, sandbox: { default: false, installed: false } } });
  });
  await draftUntilProposed(page);
  await page.getByRole("button", { name: "Deploy", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: /Deploy/ });
  await expect(dialog.getByRole("button", { name: "Confirm deploy" })).toBeVisible();
  await expect(dialog.getByRole("checkbox", { name: "Run each team in a Docker Sandbox" })).toHaveCount(0);
});

test("a sign-in whose test prompt fails keeps its terminal open until one works", async ({
  page,
}) => {
  await useFakeServe(page);
  await page.getByRole("button", { name: /Codex/ }).click();
  await page.getByRole("menuitem", { name: "Connect more backends…" }).click();
  const backends = page.getByRole("dialog", { name: "Backends" });
  await backends.getByRole("button", { name: "Connect Cursor" }).click();
  const terminal = page.getByRole("dialog", { name: "Terminal for Connect Cursor" });
  await expect(terminal).toContainText("cursor $");

  // Signed in with a key its vendor rejects: status says connected, the
  // test prompt says otherwise, and the terminal stays for another try.
  await page.keyboard.type("bad");
  await page.keyboard.press("Enter");
  const alert = terminal.getByRole("alert");
  await expect(alert).toContainText(
    "cursor is signed in, but its test prompt failed: 401 Invalid API Key",
    { timeout: 10_000 },
  );
  await expect(terminal).toBeVisible();

  // Signed in again, with a key that works.
  await page.keyboard.type("good");
  await page.keyboard.press("Enter");
  await alert.getByRole("button", { name: "Check again" }).click();
  await expect(terminal).toBeHidden();
  await expect(backends.getByRole("listitem").nth(2)).toHaveText(
    /CursorConnected · fake sign-in/,
  );
  await expect(backends).toContainText("3 of 6 connected.");
});

test("a backend whose test prompt failed can be connected again", async ({ page }) => {
  await useFakeServe(page);
  await page.getByRole("button", { name: /Codex/ }).click();
  await page.getByRole("menuitem", { name: "Connect more backends…" }).click();
  const backends = page.getByRole("dialog", { name: "Backends" });
  await backends.getByRole("button", { name: "Connect Cursor" }).click();
  const terminal = page.getByRole("dialog", { name: "Terminal for Connect Cursor" });
  await expect(terminal).toContainText("cursor $");
  await page.keyboard.type("bad");
  await page.keyboard.press("Enter");
  await expect(terminal.getByRole("alert")).toBeVisible({ timeout: 10_000 });
  await terminal.getByRole("button", { name: "Close" }).click();

  // It reads as connected, but is not counted, and offers Connect again.
  await expect(backends.getByRole("listitem").nth(2)).toHaveText(
    /CursorSigned in, but its test prompt failed.*Connect/,
  );
  await expect(backends).toContainText("2 of 6 connected.");
});

test("a working sign-in is replaced from the Backends page", async ({ page }) => {
  await useFakeServe(page);
  await page.getByRole("button", { name: /Codex/ }).click();
  await page.getByRole("menuitem", { name: "Connect more backends…" }).click();
  const backends = page.getByRole("dialog", { name: "Backends" });
  await expect(backends.getByRole("listitem").nth(1)).toHaveText(
    /CodexConnected · ChatGPT.*Disconnect.*Replace/,
  );

  // `omar connect codex --replace`: signs in again although codex works,
  // and is done when its terminal ends and the new sign-in answers.
  await backends.getByRole("button", { name: "Replace Codex's sign-in" }).click();
  const terminal = page.getByRole("dialog", {
    name: "Terminal for Replace Codex's sign-in",
  });
  await expect(terminal).toContainText("codex $");
  await page.keyboard.type("work");
  await page.keyboard.press("Enter");
  await expect(terminal).toBeHidden({ timeout: 10_000 });
  await expect(backends.getByRole("listitem").nth(1)).toHaveText(
    /CodexConnected · work account/,
  );
  await expect(backends).toContainText("2 of 6 connected.");
});

test("a sign-in is disconnected from the Backends page once confirmed", async ({ page }) => {
  await useFakeServe(page);
  await page.getByRole("button", { name: /Codex/ }).click();
  await page.getByRole("menuitem", { name: "Connect more backends…" }).click();
  const backends = page.getByRole("dialog", { name: "Backends" });

  // The first click only asks.
  await backends.getByRole("button", { name: "Disconnect Codex" }).click();
  await backends.getByRole("button", { name: "Cancel" }).click();
  await expect(backends.getByRole("button", { name: "Sign Codex out" })).toHaveCount(0);
  await backends.getByRole("button", { name: "Disconnect Codex" }).click();
  await backends.getByRole("button", { name: "Sign Codex out" }).click();

  // `omar disconnect codex`, in a terminal that goes once it has run.
  const terminal = page.getByRole("dialog", { name: "Terminal for Disconnect Codex" });
  await expect(terminal).toContainText("codex $");
  await page.keyboard.press("Enter");
  await expect(terminal).toBeHidden({ timeout: 10_000 });
  await expect(backends.getByRole("listitem").nth(1)).toHaveText(
    /CodexNot signed in.*Connect/,
  );
  await expect(backends).toContainText("1 of 6 connected.");
});

test("with no backend connected, the Backends page comes first", async ({ page }) => {
  await page.route("**/v1/agent/backends", (route) =>
    route.fulfill({
      json: {
        backends: ["claude", "codex", "cursor", "opencode", "pi", "agy"].map((name) => ({
          name,
          status: "not_installed",
          login: `omar connect ${name}`,
        })),
      },
    }),
  );
  await useFakeServe(page);

  const backends = page.getByRole("dialog", { name: "Backends" });
  await expect(backends).toContainText(
    "No backend is connected yet. Connect one to start the assistant.",
  );
  await expect(backends.getByRole("button", { name: /^Connect / })).toHaveCount(6);
});

test("settings open the Backends page", async ({ page }) => {
  await useFakeServe(page);
  await expect(page.getByRole("dialog", { name: "Backends" })).toBeHidden();
  await page.getByRole("button", { name: "Settings" }).click();
  await page.getByRole("menuitem", { name: "Connect backends…" }).click();
  await expect(page.getByRole("dialog", { name: "Backends" })).toContainText("2 of 6 connected.");
});

test("the gear's Settings menu opens the assistant's Memory", async ({ page }) => {
  await useFakeServe(page);
  const settings = page.getByRole("button", { name: "Settings" });
  // A gear, not the sun that stood for the theme alone.
  await expect(settings.locator("svg.settings-gear")).toBeVisible();
  // Memory is no longer a button of its own beside it.
  await expect(page.locator(".conversation-actions").getByRole("button", { name: "Memory", exact: true })).toHaveCount(0);
  await settings.click();
  await expect(page.getByRole("menuitemradio", { name: "Dark" })).toBeVisible();
  await page.getByRole("menuitem", { name: "Memory…" }).click();
  const memory = page.getByRole("dialog", { name: "Assistant memory" });
  await expect(memory).toBeVisible();
  await expect(page.getByRole("menu", { name: "Settings" })).toBeHidden();
  // Closed, it opens again from the menu.
  await memory.getByRole("button", { name: "Close" }).click();
  await expect(memory).toBeHidden();
  await settings.click();
  await page.getByRole("menuitem", { name: "Memory…" }).click();
  await expect(memory).toBeVisible();
});

test("a runtime without backend status still switches", async ({ page }) => {
  await useFakeServe(page);
  await page.route("**/v1/agent/backends", (route) =>
    route.fulfill({ status: 404, json: { error: "Not found" } }),
  );

  await page.getByRole("button", { name: /Codex/ }).click();
  await page.getByRole("menu").getByRole("menuitem", { name: /Cursor/ }).click();
  await page.getByRole("button", { name: "Restart" }).click();
  await expect(page.getByRole("button", { name: /Cursor/ })).toBeVisible();
});

test("a chevron names the backend behind its agent", async ({ page }) => {
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  // A message sent mid-reply queues; answer the question first.
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();

  // Which model is behind an agent changes how you read what it did.
  await expect(page.locator(".omar-reaction-meta").first()).toContainText(
    "Codex",
  );
});

test("a design from a runtime without instances still renders", async ({
  page,
}) => {
  // The preview arrives on the chat message, not from the diagram endpoint, so
  // it takes a different path into the renderer. Validating it without keeping
  // what the validation normalises left it missing the fields a newer client
  // expects, and the canvas died on the first one it touched.
  await fake.close();
  fake = (await startFakeServe({
    stepMs: 30,
    port: FAKE_SERVE_PORT,
    snapshot: "diagram-legacy.v1.json",
  })) as FakeServe;
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  // A message sent mid-reply queues; answer the question first.
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();

  await expect(page.getByRole("group", { name: "Deploy design" })).toBeVisible();
  await expect(page.locator(".diagram-error")).toBeHidden();
  // Such a program draws as one container named after itself, as it always did.
  await expect(page.locator(".omar-team")).toHaveCount(1);
  await expect(page.locator(".omar-reaction")).not.toHaveCount(0);
});

test("a message with a selection still reads as a paragraph", async ({
  page,
}) => {
  // The message grid has two columns: a 28px label and the rest. A third child
  // landed the text in the label's column, so it wrapped to a word per line.
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  // A message sent mid-reply queues; answer the question first.
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();
  await expect(page.getByRole("group", { name: "Deploy design" })).toBeVisible();

  await page.locator(".omar-reaction .omar-reaction-body").first().click();
  await expect(page.locator(".selection-bar")).toBeVisible();
  const sentence = "Change this to open code";
  await page.getByLabel("Describe a workflow").fill(sentence);
  await page.getByLabel("Draft workflow").click();

  const message = page.locator(".message.operator").last();
  await expect(message).toContainText(sentence);
  // A sentence that fits on one or two lines, not one line per word.
  const text = message.locator("p").last();
  const box = (await text.boundingBox())!;
  const lineHeight = Number(
    await text.evaluate((el) => parseFloat(getComputedStyle(el).lineHeight)),
  );
  expect(box.height).toBeLessThan(lineHeight * 3);
  // And it uses the width it has rather than the label's column.
  const body = (await message.locator(".message-content").boundingBox())!;
  expect(box.width).toBeGreaterThan(body.width * 0.5);
});

test("Fit eases the view back rather than cutting to it", async ({ page }) => {
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  // A message sent mid-reply queues; answer the question first.
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();

  const scene = page.locator(".diagram-canvas > g").first();
  const scaleOf = async () =>
    Number(
      ((await scene.getAttribute("transform")) ?? "").match(
        /scale\(([\d.]+)\)/,
      )?.[1] ?? 0,
    );

  const fitted = await scaleOf();
  // Zoom well away from the fit so the return has distance to cover.
  for (let i = 0; i < 6; i += 1) {
    await page.getByRole("button", { name: "Zoom out" }).click();
  }
  const zoomedOut = await scaleOf();
  expect(zoomedOut).toBeLessThan(fitted);

  await page.getByRole("button", { name: "Fit" }).click();
  // Sampled mid-flight: on the way back, not already arrived and not still put.
  await page.waitForTimeout(120);
  const midway = await scaleOf();
  expect(midway).toBeGreaterThan(zoomedOut);
  expect(midway).toBeLessThan(fitted);

  // And it does arrive.
  await expect
    .poll(scaleOf, { timeout: 3000 })
    .toBeCloseTo(fitted, 2);
});

/** Straight runs of a path, with the pen tracked through the corner arcs. */
function pathSegments(d: string) {
  const runs: { a: [number, number]; b: [number, number] }[] = [];
  let pen: [number, number] | null = null;
  for (const token of d.match(/[MLQ][^MLQ]*/g) ?? []) {
    const nums = (token.slice(1).trim().match(/-?[\d.]+/g) ?? []).map(Number);
    if (token[0] === "M") {
      pen = [nums[0], nums[1]];
    } else if (token[0] === "L") {
      const next: [number, number] = [nums[0], nums[1]];
      if (pen) runs.push({ a: pen, b: next });
      pen = next;
    } else {
      // Q is the rounded corner itself; the pen ends at its endpoint.
      pen = [nums[2], nums[3]];
    }
  }
  return runs;
}

async function showFanIn(page: import("@playwright/test").Page) {
  await fake.close();
  fake = (await startFakeServe({
    stepMs: 30,
    port: FAKE_SERVE_PORT,
    snapshot: "diagram-fan-in.v1.json",
  })) as FakeServe;
  // eslint-disable-next-line react-hooks/rules-of-hooks -- a page helper, not a hook
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("fan in");
  await page.getByLabel("Draft workflow").click();
  await page.getByLabel("Describe a workflow").fill("go");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".omar-team")).toHaveCount(8);
}

test("every edge runs on an axis", async ({ page }) => {
  // Ports are snapped onto their container's border and spread to clear its
  // title, which moves them off the point ELK routed to. Without squaring the
  // path off afterwards the last hop arrives on a slant.
  await showFanIn(page);

  const paths = await page
    .locator(".omar-edge")
    .evaluateAll((els) => els.map((el) => el.getAttribute("d") ?? ""));
  expect(paths.length).toBeGreaterThan(20);

  const tilted = paths.flatMap((d) =>
    pathSegments(d).filter(
      (run) =>
        Math.abs(run.a[0] - run.b[0]) > 0.6 &&
        Math.abs(run.a[1] - run.b[1]) > 0.6,
    ),
  );
  expect(tilted).toHaveLength(0);
});

test("a wrapped team never strands a port in a row of its own", async ({
  page,
}) => {
  // ELK wraps a long chain into rows, and it layers a team's ports like
  // anything else: inputs first, outputs last. A cut right before the output
  // left it in a row by itself, and the edge into it ran back across the box
  // to reach a port that sits on the border anyway.
  await fake.close();
  fake = (await startFakeServe({
    stepMs: 30,
    port: FAKE_SERVE_PORT,
    snapshot: "diagram-chain.v1.json",
  })) as FakeServe;
  await useFakeServe(page);
  await draftUntilProposed(page);
  await expect(page.locator(".omar-reaction")).toHaveCount(4);

  // The chain is wider than the panel, so the team does wrap.
  const team = (await page.locator(".omar-team-body").first().boundingBox())!;
  const reaction = (await page.locator(".omar-reaction").first().boundingBox())!;
  expect(team.height).toBeGreaterThan(reaction.height * 3);

  // But the edges on its own ports still run forward.
  const ports = ["trigger::pipe.in::pipe.reaction.0", "effect::pipe.reaction.3::pipe.out"];
  for (const id of ports) {
    const d = (await page.locator(`.omar-edge[data-id="${id}"]`).getAttribute("d"))!;
    const backwards = pathSegments(d).filter((run) => run.a[0] - run.b[0] > 0.6);
    expect(backwards, `${id} should not run leftward`).toHaveLength(0);
  }

  // And the edges joining one row to the next run in the gap between them,
  // the way ELK drew them, rather than looping under the whole team.
  const lowest = Math.max(
    ...(await page.locator(".omar-reaction").evaluateAll((els) =>
      els.map((el) => el.getBoundingClientRect().bottom),
    )),
  );
  const edgeBottoms = await page
    .locator(".omar-edge")
    .evaluateAll((els) => els.map((el) => el.getBoundingClientRect().bottom));
  for (const bottom of edgeBottoms) {
    expect(bottom).toBeLessThanOrEqual(lowest + 2);
  }
});

test("settings switch the theme between light and dark, and remember it", async ({
  page,
}) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  await expect(page.locator(".omar-team-body").first()).toBeVisible();

  // Relative luminance of a computed colour, 0 for black and 1 for white.
  // Polled, because fills and backgrounds ease over 260ms.
  const luminance = (selector: string, property = "background-color") =>
    page.locator(selector).first().evaluate((el, property) => {
      const value = getComputedStyle(el).getPropertyValue(property);
      const [r, g, b] = (value.match(/[\d.]+/g) ?? []).map(Number);
      return (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255;
    }, property);

  // Dark is the default, and it covers the diagram as well as the chat: the
  // heading, the paper, and the team boxes are all dark.
  await expect(page.locator("html")).not.toHaveAttribute("data-theme", "light");
  await expect.poll(() => luminance(".builder-panel")).toBeLessThan(0.2);
  await expect.poll(() => luminance(".diagram-panel")).toBeLessThan(0.2);
  await expect.poll(() => luminance(".diagram-heading")).toBeLessThan(0.2);
  await expect.poll(() => luminance(".omar-team-body", "fill")).toBeLessThan(0.2);

  await page.getByRole("button", { name: "Settings" }).click();
  await page.getByRole("menuitemradio", { name: "Light" }).click();
  await expect(page.locator("html")).toHaveAttribute("data-theme", "light");
  await expect.poll(() => luminance(".builder-panel")).toBeGreaterThan(0.8);
  await expect.poll(() => luminance(".prompt-box")).toBeGreaterThan(0.8);
  await expect.poll(() => luminance(".diagram-panel")).toBeGreaterThan(0.8);
  await expect.poll(() => luminance(".diagram-heading")).toBeGreaterThan(0.8);
  await expect.poll(() => luminance(".omar-team-body", "fill")).toBeGreaterThan(0.8);

  // The choice outlives the page, and is applied before React mounts.
  await page.reload();
  await expect(page.locator("html")).toHaveAttribute("data-theme", "light");
  await expect.poll(() => luminance(".builder-panel")).toBeGreaterThan(0.8);

  await page.getByRole("button", { name: "Settings" }).click();
  await page.getByRole("menuitemradio", { name: "Dark" }).click();
  await expect(page.locator("html")).not.toHaveAttribute("data-theme", "light");
  await expect.poll(() => luminance(".builder-panel")).toBeLessThan(0.2);
});

test("a program wider than the panel still fits in it", async ({ page }) => {
  // The fit was clamped by the same floor as the zoom buttons, so a large
  // topology could not be shrunk enough to see whole.
  await showFanIn(page);
  await page.getByRole("button", { name: "Fit" }).click();
  await page.waitForTimeout(600);

  const panel = (await page.locator(".diagram-wrap").boundingBox())!;
  const scene = (await page
    .locator(".diagram-canvas > g")
    .first()
    .boundingBox())!;

  expect(scene.width).toBeLessThanOrEqual(panel.width + 1);
  expect(scene.height).toBeLessThanOrEqual(panel.height + 1);
});

test("every edge at a task card ends on that card's chevron, each at its own point", async ({ page }) => {
  // A task has no ports, so no triangles: a trigger runs straight to the
  // card's left notch and an effect leaves from its right point. Each still
  // ends at its own height, so the fan-in's three inputs do not read as one.
  await showFanIn(page);
  await expect(page.locator(".omar-reaction").first()).toBeVisible();
  await expect(page.locator(".omar-reaction polygon")).toHaveCount(0);

  // Shapes are placed by a transform that transitions, so a card and its
  // line can be sampled mid-flight and read as a few pixels apart. Poll until
  // they agree: the transition is 320ms, and a real regression never converges.
  const strays = () =>
    page.evaluate(() => {
      const found: string[] = [];
      const heights = new Map<string, number[]>();
      for (const path of document.querySelectorAll<SVGPathElement>(".omar-edge.trigger, .omar-edge.effect")) {
        // `trigger::<port>::<task>` arrives at the task's left side;
        // `effect::<task>::<port>` leaves from its right.
        const id = path.getAttribute("data-id")!;
        const trigger = path.classList.contains("trigger");
        const [, a, b] = id.split("::");
        const task = trigger ? b : a;
        const body = document.querySelector<SVGGeometryElement>(
          `.omar-reaction[data-component="${CSS.escape(task)}"] .omar-reaction-body`,
        );
        if (!body) {
          found.push(`${id}: no card for ${task}`);
          continue;
        }
        const raw = path.getPointAtLength(trigger ? path.getTotalLength() : 0);
        const screen = new DOMPoint(raw.x, raw.y).matrixTransform(path.getScreenCTM()!);
        const local = screen.matrixTransform(body.getScreenCTM()!.inverse());
        // On the outline, within a pixel and a half.
        const probe = body.cloneNode() as SVGGeometryElement;
        probe.style.strokeWidth = "3";
        body.parentNode!.appendChild(probe);
        const onOutline = probe.isPointInStroke(new DOMPoint(local.x, local.y));
        probe.remove();
        const box = body.getBBox();
        const rightSide = trigger ? local.x < box.width / 2 : local.x > box.width / 2;
        if (!onOutline || !rightSide) {
          found.push(`${id}: ends at ${local.x.toFixed(1)},${local.y.toFixed(1)} of ${task}, not on its ${trigger ? "notch" : "point"}`);
        }
        const key = `${task}:${trigger}`;
        heights.set(key, [...(heights.get(key) ?? []), Math.round(local.y)]);
      }
      for (const [key, ys] of heights) {
        if (new Set(ys).size !== ys.length) found.push(`${key}: lines share a height ${ys}`);
      }
      return found;
    });
  await expect.poll(strays, { timeout: 4000 }).toEqual([]);
});

test("the timeline projects a program before anything is deployed", async ({
  page,
}) => {
  // The determinism claim, made checkable: what a program will do is decided
  // by the program, so it can be shown before it has done it.
  await useFakeServe(page);
  await draftUntilProposed(page);

  await page.getByRole("button", { name: /Run timeline/ }).click();
  const timeline = page.getByLabel("Logical timeline");
  await expect(timeline).toBeVisible();

  // Nothing has run, and the tags are there anyway.
  await expect(timeline).toContainText("projected");
  await expect(timeline.locator(".timeline-tag")).toHaveText(/^\d+:\d+$/);

  // Stepping moves through tags, and the diagram marks what each one touches.
  const scrubber = timeline.getByLabel("Logical tag");
  await expect(scrubber).toHaveValue("0");
  await expect(page.locator(".omar-reaction.at-tag").first()).toBeVisible();
  await expect(page.locator(".off-tag").first()).toBeVisible();

  await timeline.getByRole("button", { name: "Next tag" }).click();
  await expect(scrubber).toHaveValue("1");
  await timeline.getByRole("button", { name: "Previous tag" }).click();
  await expect(scrubber).toHaveValue("0");

  await timeline.getByRole("button", { name: "Hide" }).click();
  await expect(timeline).toBeHidden();
});

test("the diagram follows the text", async ({ page }) => {
  // An editor whose drawing lags the text is showing a program that no longer
  // exists. The client has no compiler, so the drawing is the one the daemon
  // compiles from what has been typed.
  await useFakeServe(page);
  await draftUntilProposed(page);

  const title = page.locator(".diagram-heading h2");
  await expect(title).toHaveText("ReviewFlow");

  await page.getByRole("button", { name: "Show the source pane" }).click();
  const editor = page.getByLabel("OMAR program");
  await expect(editor).toBeVisible();
  const source = PROPOSED_PROGRAM;
  await editor.fill(source.replace(/\bmain\b/, "main Renamed"));

  // No deploy, no reload: the drawing is recompiled from the text on the pause
  // in typing, and says so.
  await expect(title).toHaveText("Renamed");

  // A half-typed program has no topology to draw. The last good drawing stays
  // rather than the diagram blanking for the whole of an edit.
  await editor.fill("team Broken {");
  await expect(page.locator(".source-errors")).toBeVisible();
  await expect(title).toHaveText("Renamed");

  // Once a run exists the drawing belongs to it. Deploying happens moments
  // after the last edit, so a check can still be in flight when it does -- and
  // an answer that lands afterwards describes text, not the run. Held open here
  // to make that ordering certain rather than lucky.
  await page.route("**/v1/programs/check", async (route) => {
    await new Promise((resume) => setTimeout(resume, 2000));
    await route.continue();
  });
  await editor.fill(source.replace(/\bmain\b/, "main Stale"));
  await deploy(page);

  const stats = page.locator(".run-stats");
  await expect(stats).toContainText(/running|completed/);
  // Past when the held-open check resolves. The run is what is drawn.
  await page.waitForTimeout(3000);
  await expect(title).not.toHaveText("Stale");
  await expect(stats).not.toContainText("ready");
});

test("the assistant terminal remains available before and after a topology opens", async ({ page }) => {
  await showTerminal(page);
  await useFakeServe(page);
  const inspect = page.getByRole("button", { name: "Inspect terminal" });
  await expect(inspect).toBeEnabled();
  await expect(page.locator(".composer-tools").getByRole("button", { name: "Inspect terminal" })).toBeVisible();
  // Files & versions sits beside it, in the same row and at the same height.
  const files = page.locator(".composer-tools").getByRole("button", { name: "Files & versions" });
  await expect(files).toBeEnabled();
  const inspectBounds = (await inspect.boundingBox())!;
  const filesBounds = (await files.boundingBox())!;
  expect(filesBounds.y).toBe(inspectBounds.y);
  expect(filesBounds.height).toBe(inspectBounds.height);
  expect(filesBounds.x).toBeGreaterThan(inspectBounds.x);
  await expect(page.locator(".topbar, .panel-heading, .history-footnote")).toHaveCount(0);
  await expect(page.getByRole("img", { name: "Omar", exact: true })).toBeVisible();
  const backendBounds = (await page.locator(".backend-trigger").boundingBox())!;
  const submitBounds = (await page.getByLabel("Draft workflow").boundingBox())!;
  expect(backendBounds.height).toBe(submitBounds.height);
  // Outline icons in the text color, on one row; the names stay as labels.
  const attachBounds = (await page.locator(".attach-button").boundingBox())!;
  expect(attachBounds.height).toBe(submitBounds.height);
  await expect(page.locator(".attach-button")).toHaveCSS("border-top-style", "solid");
  for (const bounds of [inspectBounds, filesBounds, attachBounds, submitBounds]) {
    expect(Math.abs(bounds.y + bounds.height / 2 - (backendBounds.y + backendBounds.height / 2))).toBeLessThanOrEqual(1);
  }
  for (const button of [inspect, files, page.locator(".backend-trigger")]) {
    await expect(button.locator("svg")).toHaveCount(1);
    await expect(button).not.toContainText(/[A-Za-z]/);
  }
  await page.screenshot({ path: "/tmp/omar-chat-layout-desktop.png" });
  await inspect.click();
  const terminal = page.getByRole("dialog", { name: "Terminal for the assistant" });
  await expect(terminal).toContainText(/\d+×\d+ · attached/);
  await expect(terminal.locator("h2")).toHaveText("assistant");
  await expect(terminal).toContainText("same session the chat talks to");
  await page.getByRole("button", { name: "Close terminal" }).click();

  await draftUntilProposed(page);
  await expect(inspect).toBeEnabled();
  await inspect.click();
  await expect(terminal).toBeVisible();
  await page.getByRole("button", { name: "Close terminal" }).click();
  await expect(page.getByRole("group", { name: "Deploy design" })).toBeVisible();
  await expect(page.locator(".messages")).toContainText("The planner");

  // The terminal belongs to the composer, so folding the chat folds it too.
  await dragDivider(page, "Resize the conversation", -2000);
  await expect(inspect).toBeHidden();
  await page.getByRole("button", { name: "Show the conversation" }).click();
  await expect(inspect).toBeVisible();
  await deploy(page);
  await expect(page.locator(".connection")).toContainText("finished", { timeout: 30_000 });
  await page.setViewportSize({ width: 390, height: 844 });
  const bounds = (await inspect.boundingBox())!;
  expect(bounds.x).toBeGreaterThanOrEqual(0);
  expect(bounds.x + bounds.width).toBeLessThanOrEqual(390);
  await page.screenshot({ path: "/tmp/omar-chat-layout-mobile.png" });
  await inspect.click();
  await expect(terminal).toBeVisible();
});

test("dragging the canvas does not select the diagram", async ({ page }) => {
  // The drag that pans is the same gesture the browser reads as selecting
  // text, and Safari highlighted the whole diagram while panning.
  //
  // Chromium does not reproduce that, so asserting on a selection here would
  // pass with or without the fix. The property that prevents it is what gets
  // pinned instead, on both the canvas and the wrapper the drag can reach.
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  // A message sent mid-reply queues; answer the question first.
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".omar-team")).toHaveCount(1);

  for (const selector of [".diagram-canvas", ".diagram-wrap"]) {
    const userSelect = await page
      .locator(selector)
      .evaluate((el) => getComputedStyle(el).userSelect);
    expect(userSelect).toBe("none");
  }

  // And panning still works, which is the gesture this must not break.
  const scene = page.locator(".diagram-canvas > g").first();
  const before = await scene.getAttribute("transform");
  const canvas = (await page.locator(".diagram-canvas").boundingBox())!;
  await page.mouse.move(canvas.x + 40, canvas.y + canvas.height / 2);
  await page.mouse.down();
  await page.mouse.move(canvas.x + 220, canvas.y + canvas.height / 2, { steps: 12 });
  await page.mouse.up();
  expect(await scene.getAttribute("transform")).not.toBe(before);
});

test("Escape reaches the terminal and only the explicit close chord detaches", async ({ page }) => {
  await showTerminal(page);
  await useFakeServe(page);
  const keys: Buffer[] = [];
  page.on("websocket", (socket) => socket.on("framesent", (frame) => {
    if (Buffer.isBuffer(frame.payload)) keys.push(frame.payload);
  }));
  await page.getByRole("button", { name: "Inspect terminal" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog).toContainText("attached");
  await page.keyboard.press("Escape");
  await expect.poll(() => Buffer.concat(keys).toString()).toBe("\x1b");
  await expect(dialog).toBeVisible();
  await page.keyboard.type("still here");
  await expect.poll(() => Buffer.concat(keys).toString()).toBe("\x1bstill here");
  await page.keyboard.press("Control+Shift+Escape");
  await expect(dialog).toBeHidden();
  expect(Buffer.concat(keys).toString()).toBe("\x1bstill here");
  await page.getByRole("button", { name: "Inspect terminal" }).click();
  await expect(dialog).toBeVisible();
  await page.getByRole("button", { name: "Close terminal" }).click();
  await expect(dialog).toBeHidden();
});

test("an alternate-screen terminal draws at the initial and resized geometry without duplicate or cutoff rows", async ({ page }) => {
  await showTerminal(page);
  await fake.close();
  fake = (await startFakeServe({ port: FAKE_SERVE_PORT, terminalReflow: true })) as FakeServe;
  await useFakeServe(page);
  let initial = { cols: 0, rows: 0 };
  page.on("websocket", (socket) => {
    const url = new URL(socket.url());
    initial = { cols: Number(url.searchParams.get("cols")), rows: Number(url.searchParams.get("rows")) };
  });
  await page.getByRole("button", { name: "Inspect terminal" }).click();
  const rows = page.locator(".xterm-rows");
  await expect(rows).toContainText("BOTTOM");
  expect(initial.cols).toBeGreaterThan(80);
  await expect(rows).toContainText(`FRAME ${initial.cols}x${initial.rows}`);
  for (const width of [900, 1400, 850, 1280]) {
    await page.setViewportSize({ width, height: 720 });
    await expect.poll(async () => {
      const lines = await rows.locator(":scope > div").allTextContents();
      const heading = await page.locator(".terminal-heading").innerText();
      const size = /(\d+)×(\d+)/.exec(heading);
      if (!size) return false;
      const cols = Number(size[1]);
      const height = Number(size[2]);
      return lines.length === height &&
        lines[0].trim() === `FRAME ${cols}x${height}` &&
        lines[1].trim() === `${"x".repeat(cols - 1)}R` &&
        lines[height - 1].trim() === "BOTTOM" &&
        lines.filter((line) => line.includes("FRAME")).length === 1;
    }).toBe(true);
  }
});

test("a drag resizes the view every frame and the session once", async ({
  page,
}) => {
  await showTerminal(page);
  // Reflowing locally is cheap: xterm re-wraps its own buffer. Telling the
  // session is not — it resizes a tmux window and redraws the pane — so a drag
  // that sent one for every pixel would spend the whole drag redrawing.
  //
  // VS Code splits this the same way and for the same reason, debouncing the
  // expensive half by 100ms ("vertical resize is cheap and horizontal resize is
  // expensive due to reflow", terminalResizeDebouncer.ts).
  await fake.close();
  fake = (await startFakeServe({
    stepMs: 3000,
    port: FAKE_SERVE_PORT,
    terminal: { cols: 200, rows: 50 },
  })) as FakeServe;
  await useFakeServe(page);

  // Every geometry the client asks the session for.
  const claims: string[] = [];
  page.on("websocket", (socket) => {
    socket.on("framesent", (frame) => {
      if (typeof frame.payload === "string" && frame.payload.startsWith("{")) {
        claims.push(frame.payload);
      }
    });
  });

  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.keyboard.press("Enter");
  await page.locator(".composer-tools").getByRole("button", { name: "Inspect terminal" }).click();
  await expect(page.getByRole("dialog")).toBeVisible();
  await expect(page.getByRole("dialog")).toContainText("attached");

  const opening = claims.length;

  // A drag: sizes arriving every frame, which is what a mouse produces.
  // `setViewportSize` waits for each one to settle, so it cannot show this.
  await page.evaluate(async () => {
    const panel = document.querySelector(".terminal-panel") as HTMLElement;
    for (let width = 1200; width >= 900; width -= 6) {
      panel.style.width = `${width}px`;
      await new Promise((frame) => requestAnimationFrame(frame));
    }
  });
  await page.waitForTimeout(600);

  const during = claims.length - opening;
  // Before this was split, a fifty-frame drag sent fifty. Heights pass through
  // as they happen and the width lands once, so a purely horizontal drag like
  // this one settles on a single ask.
  expect(during, `sent ${during} geometries for a 50-frame drag`).toBeLessThanOrEqual(3);

  // And the last thing it asked for is the size it ended at, so the session is
  // not left reflowed to something the panel no longer is.
  const settled = JSON.parse(claims.at(-1)!);
  const box = (await page.locator(".terminal-frame").boundingBox())!;
  expect(settled.cols).toBeGreaterThan(0);
  expect(box.width).toBeGreaterThan(0);
  await expect(page.getByRole("dialog")).toContainText(`${settled.cols}×${settled.rows}`);
});

test("the terminal fits the panel and reflows to it", async ({ page }) => {
  await showTerminal(page);
  // Scaling a fixed-size terminal to the panel meant getting a placement right
  // as well as a size, and the placement is what kept spilling off the edge. A
  // terminal that reflows has nothing to place: it is the panel.
  await fake.close();
  fake = (await startFakeServe({
    // Slow enough that the assistant is still drafting, which is when its
    // terminal is offered.
    stepMs: 3000,
    port: FAKE_SERVE_PORT,
    terminal: { cols: 200, rows: 50 },
  })) as FakeServe;
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.keyboard.press("Enter");
  await page.locator(".composer-tools").getByRole("button", { name: "Inspect terminal" }).click();
  await expect(page.getByRole("dialog")).toBeVisible();

  const inside = async () => {
    const frame = (await page.locator(".terminal-frame").boundingBox())!;
    const screen = (await page.locator(".xterm-screen").boundingBox())!;
    const contained =
      screen.x >= frame.x - 1 &&
      screen.y >= frame.y - 1 &&
      screen.x + screen.width <= frame.x + frame.width + 1 &&
      screen.y + screen.height <= frame.y + frame.height + 1;
    // And fills it. Containment alone is not fitting: a terminal left at the
    // 80x24 xterm opens with sits well inside a large panel without ever
    // having measured it, which is exactly what a screen sized by its own
    // content does. Most of the frame rather than all of it, because the
    // scrollbar takes a strip and a partial column cannot be drawn.
    const filled =
      screen.width > frame.width * 0.9 && screen.height > frame.height * 0.9;
    return contained && filled;
  };
  await expect.poll(inside, { timeout: 4000 }).toBe(true);

  // The announced 200x50 is not what it renders: it takes the shape the panel
  // can hold, and the session follows.
  await expect(page.getByRole("dialog")).not.toContainText("200×50");

  // And it keeps fitting when the panel changes under it.
  await page.setViewportSize({ width: 900, height: 640 });
  await expect.poll(inside, { timeout: 4000 }).toBe(true);
});

test("containers do not overlap each other", async ({ page }) => {
  // A 35-instance program captured from the runtime. Containers are the one
  // thing on the canvas that must never intersect: each is a box drawn around
  // an instance, so two that overlap draw one instance's ports and reactions
  // inside another instance's frame.
  await fake.close();
  fake = (await startFakeServe({
    stepMs: 30,
    port: FAKE_SERVE_PORT,
    snapshot: "diagram-grand-test.v1.json",
  })) as FakeServe;
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("smoke test");
  await page.getByLabel("Draft workflow").click();
  await page.getByLabel("Describe a workflow").fill("go");
  await page.getByLabel("Draft workflow").click();

  const boxes = page.locator(".omar-team-body");
  await expect(boxes).toHaveCount(35);

  // Read the layout's own coordinates rather than screen rects: the canvas is
  // scaled to fit, and rounding a scaled rect can invent or hide a 1px kiss.
  // Siblings only: a team can instantiate a team, and a container drawn inside
  // its parent overlaps it by design.
  const rects = await boxes.evaluateAll((nodes) =>
    nodes.map((node) => ({
      parent: node.parentElement?.getAttribute("data-parent") ?? "",
      x: Number(node.getAttribute("x")),
      y: Number(node.getAttribute("y")),
      w: Number(node.getAttribute("width")),
      h: Number(node.getAttribute("height")),
    })),
  );

  const overlaps: string[] = [];
  for (let a = 0; a < rects.length; a += 1) {
    for (let b = a + 1; b < rects.length; b += 1) {
      const p = rects[a];
      const q = rects[b];
      if (p.parent !== q.parent) continue;
      // Touching edges are fine; sharing area is not.
      const wide = Math.min(p.x + p.w, q.x + q.w) - Math.max(p.x, q.x);
      const tall = Math.min(p.y + p.h, q.y + q.h) - Math.max(p.y, q.y);
      if (wide > 1 && tall > 1) {
        overlaps.push(`${a}×${b} (${Math.round(wide)}×${Math.round(tall)}px)`);
      }
    }
  }
  expect(overlaps, `overlapping containers: ${overlaps.join(", ")}`).toEqual([]);
});

test("a timer is drawn as a clock, not as a port", async ({ page }) => {
  // Captured from a real run: `timer t(0, 10ns)` firing on its own, with no
  // input to the program at all.
  await fake.close();
  fake = (await startFakeServe({
    stepMs: 30,
    port: FAKE_SERVE_PORT,
    snapshot: "diagram-timer.v1.json",
  })) as FakeServe;
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("smoke test");
  await page.getByLabel("Draft workflow").click();
  await page.getByLabel("Describe a workflow").fill("go");
  await page.getByLabel("Draft workflow").click();

  // A clock face with a hand, named locally and showing its schedule.
  const timer = page.locator(".omar-timer-group");
  await expect(timer).toHaveCount(1);
  await expect(timer.locator(".omar-timer-face")).toBeVisible();
  await expect(timer.locator(".omar-timer-label")).toHaveText("t");
  // Its schedule in the units it was written in, not the nanoseconds the wire
  // carries.
  await expect(timer.locator(".omar-timer-meta")).toHaveText("0, every 10ns");

  // And not as a port. A timer drawn as one would be an inlet nothing feeds.
  await expect(page.locator(".omar-port-group")).toHaveCount(1);
  await expect(page.locator(".omar-port-label")).toHaveText("note");

  // The trigger edge starts at the clock, so the reaction is visibly driven by
  // it rather than floating unconnected.
  const edges = await page.locator(".omar-edge").count();
  expect(edges).toBeGreaterThan(0);

  // The snapshot's tag is the tag it last fired at, so the face reads as
  // firing rather than idling, and its one hand sweeps a full turn: the hand
  // is keyed on the firing tag so the sweep plays once per firing.
  await expect(timer).toHaveClass(/firing/);
  await expect(timer.locator(".omar-timer-hand")).toHaveCount(1);
  const hands = timer.locator(".omar-timer-hands");
  await expect(hands).toHaveAttribute("data-fired", /^\d+:\d+$/);
  expect(await hands.evaluate((node) => getComputedStyle(node).animationName)).toBe("omar-timer-sweep");

  // The run is live, so physical time to the next firing is counted down
  // under the schedule. This one fires every 10ns, which is long past by the
  // time anything is drawn, so the reading is that it is due.
  await expect(page.locator(".diagram-heading .eyebrow")).toHaveText("WORKFLOW TOPOLOGY");
  await expect(timer.locator(".omar-timer-countdown")).toHaveText("due");
});

test("a team inside a team is drawn as a box inside a box", async ({ page }) => {
  // Captured from a real run of a Pipeline that instantiates two Stages.
  await fake.close();
  fake = (await startFakeServe({
    stepMs: 30,
    port: FAKE_SERVE_PORT,
    snapshot: "diagram-nested.v1.json",
  })) as FakeServe;
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("smoke test");
  await page.getByLabel("Draft workflow").click();
  await page.getByLabel("Describe a workflow").fill("go");
  await page.getByLabel("Draft workflow").click();

  // Wait for the layout before reading it: `allTextContents` does not.
  await expect(page.locator(".omar-team-body")).toHaveCount(3);
  const names = await page.locator(".omar-team-name").allTextContents();
  expect(names.sort()).toEqual(["draft", "refine", "run"]);

  // Nesting is the whole point: the two stages must sit *inside* the pipeline,
  // not beside it. Drawn as siblings the picture would say the program has
  // three peers, which is the shape hierarchy exists to stop it claiming.
  const boxes = await page
    .locator(".omar-team-body")
    .evaluateAll((nodes) =>
      nodes.map((node) => ({
        x: Number(node.getAttribute("x")),
        y: Number(node.getAttribute("y")),
        w: Number(node.getAttribute("width")),
        h: Number(node.getAttribute("height")),
      })),
    );
  expect(boxes).toHaveLength(3);
  const outer = boxes.reduce((a, b) => (a.w * a.h > b.w * b.h ? a : b));
  const inner = boxes.filter((box) => box !== outer);
  for (const box of inner) {
    expect(
      box.x >= outer.x &&
        box.y >= outer.y &&
        box.x + box.w <= outer.x + outer.w &&
        box.y + box.h <= outer.y + outer.h,
      `stage ${JSON.stringify(box)} is not inside pipeline ${JSON.stringify(outer)}`,
    ).toBe(true);
  }
  // And the two stages are siblings, so they must not overlap each other.
  const [a, b] = inner;
  const wide = Math.min(a.x + a.w, b.x + b.w) - Math.max(a.x, b.x);
  const tall = Math.min(a.y + a.h, b.y + b.h) - Math.max(a.y, b.y);
  expect(wide > 1 && tall > 1).toBe(false);
});

test("chat history restores messages and proposals after switching and reloading", async ({ page }) => {
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  await useFakeServe(page);
  await draftUntilProposed(page);
  const history = page.getByRole("complementary", { name: "Chat history" });
  await expect(history).toBeVisible();
  const sidebarBounds = (await history.boundingBox())!;
  const workspaceBounds = (await page.locator(".workspace").boundingBox())!;
  expect(sidebarBounds.x + sidebarBounds.width).toBeLessThanOrEqual(workspaceBounds.x);
  await expect(page.getByRole("dialog", { name: "Chat history" })).toHaveCount(0);
  await expect(history.getByRole("list", { name: "Saved chats" })).toContainText("Review the release plan");
  await history.getByRole("button", { name: "New workflow" }).click();
  await expect(history).toBeVisible();
  await expect(page.locator(".messages")).not.toContainText("Review the release plan");
  await expect(page.getByRole("group", { name: "Deploy design" })).toBeHidden();
  await page.getByLabel("Describe a workflow").fill("Prepare a product launch");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await page.reload();
  await expect(page.locator(".messages")).toContainText("Prepare a product launch");
  await expect(page.locator(".messages")).not.toContainText("Review the release plan");

  await history.getByLabel("Search workflows").fill("release");
  await expect(history.getByRole("listitem")).toHaveCount(1);
  await history.getByRole("button", { name: /Review the release plan/ }).click();
  await expect(page.locator(".messages")).toContainText("The planner");
  await expect(page.locator(".messages")).not.toContainText("Prepare a product launch");
  await expect(page.getByRole("group", { name: "Deploy design" })).toBeVisible();
  await page.getByRole("button", { name: "Show the source pane" }).click();
  await expect(page.locator(".source-editor")).toContainText("team ReviewFlow[");
  await expect(page.locator(".connection")).toHaveText("review");
  await page.screenshot({ path: "/tmp/omar-history-sidebar-desktop.png" });
  expect(errors).toEqual([]);
  // Merely reopening history must never deploy a saved proposal.
  const runs = await page.request.get(`${FAKE_SERVE_URL}/v1/runs`);
  expect((await runs.json()).runs).toHaveLength(0);
  await page.getByLabel("Describe a workflow").fill("Keep the same requirements and add a final review");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".messages")).toContainText("Keep the same requirements");
  await expect(history.locator('[aria-current="true"]')).toContainText("Review the release plan");
  // The list folds from its divider, like the other columns, and leaves a
  // handle at the edge that brings it back.
  const divider = page.getByRole("separator", { name: "the workflow list" });
  await divider.hover();
  await divider.getByRole("button", { name: "Hide the workflow list" }).click();
  await expect(history).toHaveCount(0);
  const handle = page.getByRole("button", { name: "Show the workflow list" });
  await expect(handle).toBeFocused();
  await handle.click();
  await expect(history).toBeVisible();
  await expect(page.getByRole("group", { name: "Deploy design" })).toBeVisible();
});

test("chat history reports load failures and allows switching during a reply", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await fake.close();
  fake = (await startFakeServe({ stepMs: 3000, port: FAKE_SERVE_PORT })) as FakeServe;
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  await page.getByRole("button", { name: "Open chat history" }).click();
  const history = page.getByRole("dialog", { name: "Chat history" });
  await expect(history.getByRole("button", { name: "New workflow" })).toBeEnabled();
  await expect(history).toContainText("Thinking");
  const bounds = (await history.boundingBox())!;
  expect(bounds.x).toBeGreaterThanOrEqual(0);
  expect(bounds.x + bounds.width).toBeLessThanOrEqual(390);
  await page.keyboard.press("Escape");
  await expect(history).toBeHidden();
  await expect(page.getByRole("button", { name: "Open chat history" })).toBeFocused();
  // Esc closed the drawer, and only that: the reply is still coming.
  await expect(page.locator(".messages .turn-interrupted")).toHaveCount(0);
  await page.route("**/v1/chats", (route) => route.fulfill({ status: 500, contentType: "application/json", body: JSON.stringify({ error: "Cannot read saved chats" }) }));
  await page.getByRole("button", { name: "Open chat history" }).click();
  await expect(history.getByRole("alert")).toContainText("Cannot read saved chats");
  await page.unroute("**/v1/chats");
  await history.getByRole("button", { name: "Retry", exact: true }).click();
  await expect(history.getByRole("alert")).toBeHidden();
  await expect(history.getByRole("list", { name: "Saved chats" })).toContainText("Review the release plan");
});


test("chat history keeps tab selections independent and refreshes background chats", async ({ page, context }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  const history = page.getByRole("complementary", { name: "Chat history" });
  await expect(history.locator('[aria-current="true"]')).toContainText("Review the release plan");
  const second = await context.newPage();
  try {
    await useFakeServe(second);
    await second.getByRole("complementary", { name: "Chat history" }).getByRole("button", { name: "New workflow", exact: true }).click();
    await expect(history.locator('[aria-current="true"]')).toContainText("Review the release plan");
    await expect(page.locator(".messages")).toContainText("Review the release plan");
    await second.getByLabel("Describe a workflow").fill("Plan the next release");
    await second.getByLabel("Draft workflow").click();
    await expect(history.locator('[aria-current="true"]')).toContainText("Review the release plan");
    await expect(history.getByRole("listitem").first()).toContainText("Plan the next release");
    await expect(history.getByRole("listitem").first()).not.toContainText(/Current/);
    await history.getByLabel("Search workflows").fill("nothing matches");
    await expect(history).toContainText("No workflows found");
    await history.getByLabel("Search workflows").fill("");
    await expect(history.getByRole("listitem")).toHaveCount(2);
    await page.reload();
    await expect(history.locator('[aria-current="true"]')).toContainText("Review the release plan");
  } finally { await second.close(); }
});

test("chat history drawer closes after selecting a chat and responds to viewport changes", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await useFakeServe(page);
  await expect(page.getByRole("dialog", { name: "Chat history" })).toHaveCount(0);
  await page.getByRole("button", { name: "Open chat history" }).click();
  const drawer = page.getByRole("dialog", { name: "Chat history" });
  await expect(drawer).toBeVisible();
  const bounds = (await drawer.boundingBox())!;
  expect(bounds.x).toBe(0);
  expect(bounds.width).toBeLessThan(390);
  await expect(drawer.getByRole("list", { name: "Saved chats" })).not.toBeEmpty();
  await page.screenshot({ path: "/tmp/omar-history-sidebar-mobile.png" });
  await drawer.getByRole("button", { name: "New workflow", exact: true }).click();
  await expect(drawer).toBeHidden();
  await expect(page.getByRole("button", { name: "Open chat history" })).toBeFocused();
  await page.setViewportSize({ width: 1440, height: 900 });
  await expect(page.getByRole("complementary", { name: "Chat history" })).toBeVisible();
  await page.getByLabel("Describe a workflow").fill("Composer remains usable beside history");
  await expect(page.getByLabel("Describe a workflow")).toBeFocused();
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(page.getByRole("dialog", { name: "Chat history" })).toHaveCount(0);
});

test("switching chats while thinking preserves both replies", async ({ page }) => {
  await fake.close();
  fake = (await startFakeServe({ stepMs: 3000, port: FAKE_SERVE_PORT })) as FakeServe;
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("First workspace");
  await page.getByLabel("Draft workflow").click();
  const history = page.getByRole("complementary", { name: "Chat history" });
  await expect(page.locator(".connection")).toContainText("drafting");
  await history.getByRole("button", { name: "New workflow", exact: true }).click();
  await expect(page.locator(".messages")).not.toContainText("First workspace");
  await page.getByLabel("Describe a workflow").fill("Second workspace");
  await page.getByLabel("Draft workflow").click();
  await history.getByRole("button", { name: /First workspace/ }).click();
  await expect(page.locator(".messages")).toContainText("First workspace");
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await expect(page.locator(".messages")).not.toContainText("Second workspace");
  await history.getByRole("button", { name: /Second workspace/ }).click();
  await expect(page.locator(".messages")).toContainText("Second workspace");
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await expect(page.locator(".messages")).not.toContainText("First workspace");
});

test("two chats keep live topologies when switching and reloading", async ({ page }) => {
  await fake.close();
  fake = (await startFakeServe({ stepMs: 2500, liveChatReplayDelayMs: 1500, port: FAKE_SERVE_PORT })) as FakeServe;
  await useFakeServe(page);
  const history = page.getByRole("complementary", { name: "Chat history" });
  const draft = async (name: string) => {
    await page.getByLabel("Describe a workflow").fill(name);
    await page.getByLabel("Draft workflow").click();
    await expect(page.locator(".messages")).toContainText("Which agent should own");
    await page.getByLabel("Describe a workflow").fill("The planner");
    await page.getByLabel("Draft workflow").click();
    await page.getByRole("button", { name: "Deploy", exact: true }).click();
    await page.getByRole("button", { name: "Confirm deploy" }).click();
    await expect(page.locator(".connection")).toContainText("observing");
  };
  await draft("Topology A");
  await history.getByRole("button", { name: "New workflow", exact: true }).click();
  await draft("Topology B");
  await page.getByLabel("Describe a workflow").fill("Continue monitoring B");
  await page.getByLabel("Draft workflow").click();
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toBeVisible();
  await expect(history.getByRole("button", { name: /Topology A/ })).toContainText("Running");
  await expect(history.getByRole("button", { name: /Topology B/ })).toContainText("Running");
  // Keep the existing shell, sidebar and canvas through the deliberately slow
  // replay. Remounting any of them flashes an empty chat before the topology.
  const retained = await page.evaluateHandle(() => [
    document.querySelector(".studio-shell"),
    document.querySelector(".chat-history"),
    document.querySelector(".diagram-canvas"),
  ]);
  const width = (await page.locator(".builder-panel").boundingBox())!.width;
  await history.getByRole("button", { name: /Topology A/ }).click();
  await expect(page.locator(".messages")).toContainText("Topology B");
  await expect(page.locator(".workspace")).toHaveAttribute("aria-busy", "true");
  await expect(page.locator(".messages")).toContainText("Topology A");
  await expect(page.locator(".workspace")).toHaveAttribute("aria-busy", "false");
  expect(await retained.evaluate((nodes) => nodes.every((node) => node?.isConnected))).toBe(true);
  expect((await page.locator(".builder-panel").boundingBox())!.width).toBe(width);
  await retained.dispose();
  // A second selection cancels a slow first selection without letting its
  // replay replace the chat that the operator most recently chose.
  await history.getByRole("button", { name: /Topology B/ }).click();
  await expect(page.locator(".workspace")).toHaveAttribute("aria-busy", "true");
  await history.getByRole("button", { name: /Topology A/ }).click();
  await expect(page.locator(".workspace")).toHaveAttribute("aria-busy", "false");
  await expect(page.locator(".messages")).toContainText("Topology A");
  await expect(page.locator(".messages")).not.toContainText("Topology B");
  await expect(page.locator(".connection")).toContainText("observing");
  // The state event is delayed: replayed proposals must not expose a deploy
  // gate while the client waits to reconnect the live diagram.
  await expect(page.getByRole("group", { name: "Deploy design" })).toBeHidden();
  await page.reload();
  await expect(page.locator(".connection")).toContainText("observing");
  await expect(history.locator('[aria-current="true"]')).toContainText("Topology A");
  await history.getByRole("button", { name: /Topology B/ }).click();
  await expect(page.locator(".connection")).toContainText("observing");
  await expect(page.locator(".messages")).not.toContainText("Topology A");
  await expect(history.getByRole("button", { name: /Topology A/ })).toContainText("Running");
  await expect(page.locator(".omar-reaction")).not.toHaveCount(0);
  await expect(history.locator(".workflow-status.status-running").first()).toHaveCSS("font-weight", "650");
  await expect(history.locator(".workflow-status.status-running").first()).toHaveCSS("color", "rgb(175, 141, 255)");
  await page.screenshot({ path: "/tmp/omar-live-chats.png" });
});

test("an undeployed proposal remains actionable after a finished run and chat switching", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  await page.getByRole("button", { name: "Deploy", exact: true }).click();
  await page.getByRole("button", { name: "Confirm deploy" }).click();
  await expect(page.locator(".connection")).toContainText("finished");
  await page.getByLabel("Describe a workflow").fill("Propose a revised workflow");
  await page.getByLabel("Draft workflow").click();
  const controls = page.getByRole("group", { name: "Deploy design" });
  await expect(controls).toBeVisible();
  const history = page.getByRole("complementary", { name: "Chat history" });
  await history.getByRole("button", { name: "New workflow", exact: true }).click();
  await history.getByRole("button", { name: /Review the release plan/ }).click();
  await expect(controls).toBeVisible();
  await expect(controls.getByRole("button", { name: "Deploy", exact: true })).toBeEnabled();
  await expect(controls.getByRole("button", { name: "Discard", exact: true })).toBeVisible();
  await page.reload();
  await expect(controls).toBeVisible();
});

test("a new proposal replaces a finished run despite delayed run and diagram responses", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  const chat = await (await page.request.get(`${fake.url}/v1/chat`)).json();
  const program = chat.messages.find((message: { design?: { program: string } }) => message.design).design.program
    .replace(/\bmain\s+\w+/, "main RevisedFlow");
  let release!: () => void;
  const gate = new Promise<void>((resolve) => { release = resolve; });
  let held = 0;
  let delivered = 0;
  await page.route(/\/v1\/(?:diagram|runs\/[^/?]+)(?:\?.*)?$/, async (route) => {
    const response = await route.fetch();
    const body = await response.json();
    if (body.status === "completed") {
      held += 1;
      await gate;
      await route.fulfill({ response });
      delivered += 1;
    } else {
      await route.fulfill({ response });
    }
  });
  try {
    await deploy(page);
    await expect(page.locator(".connection")).toContainText("finished");
    // Hold both the final record and its diagram after the completion event.
    await expect.poll(() => held).toBeGreaterThanOrEqual(2);
    const proposal = await page.request.post(`${fake.url}/v1/agent/proposals`, {
      data: { token: fake.agentToken, program, summary: "A revised design", inputs: {} },
    });
    expect(proposal.ok()).toBeTruthy();
    await expect(page.locator(".diagram-heading h2")).toHaveText("RevisedFlow");
    await expect(page.locator(".diagram-heading .eyebrow")).toHaveText("PROPOSED TOPOLOGY");
    await expect(page.getByRole("group", { name: "Deploy design" })).toBeVisible();
    await expect(page.locator(".tabs button")).toHaveText(["Source"]);
    release();
    await expect.poll(() => delivered).toBe(held);
    await page.evaluate(() => new Promise<void>((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
    await expect(page.locator(".connection")).toContainText("review");
    await expect(page.locator(".diagram-heading h2")).toHaveText("RevisedFlow");
    await expect(page.locator(".diagram-heading .eyebrow")).toHaveText("PROPOSED TOPOLOGY");
    // Editing must also project the new design, with no old run retaining ownership.
    await page.getByRole("button", { name: "Show the source pane" }).click();
    await page.getByLabel("OMAR program").fill(program.replace("main RevisedFlow", "main EditedFlow"));
    await expect(page.locator(".diagram-heading h2")).toHaveText("EditedFlow");
  } finally {
    release();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test("a delayed deploy response cannot replace the chat selected afterward", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  let release!: () => void;
  let admitted!: () => void;
  let delivered!: () => void;
  const gate = new Promise<void>((resolve) => { release = resolve; });
  const admission = new Promise<void>((resolve) => { admitted = resolve; });
  const delivery = new Promise<void>((resolve) => { delivered = resolve; });
  await page.route("**/v1/runs", async (route) => {
    if (route.request().method() !== "POST") return route.continue();
    const response = await route.fetch();
    admitted();
    await gate;
    await route.fulfill({ response });
    delivered();
  });
  await page.getByRole("button", { name: "Deploy", exact: true }).click();
  await page.getByRole("button", { name: "Confirm deploy" }).click();
  await admission;
  try {
    const history = page.getByRole("complementary", { name: "Chat history" });
    await history.getByRole("button", { name: "New workflow", exact: true }).click();
    await expect(page.locator(".workspace")).toHaveAttribute("aria-busy", "false");
    await expect(page.locator(".messages")).not.toContainText("Review the release plan");
    release();
    await delivery;
    await page.getByLabel("Describe a workflow").fill("A separate conversation");
    await page.getByLabel("Draft workflow").click();
    await expect(page.locator(".messages")).toContainText("Which agent should own");
    await expect(page.locator(".diagram-panel")).toHaveCount(0);
    await expect(page.getByRole("button", { name: "Stop", exact: true })).toHaveCount(0);
  } finally {
    release();
  }
});


test("failed manual handoffs explain the cause and can restart after reload", async ({ page }) => {
  await fake.close();
  fake = (await startFakeServe({
    stepMs: 120,
    port: FAKE_SERVE_PORT,
    snapshot: "diagram-web.v1.json",
    webFailure: "'flow.reviewer' did not answer within 300s, and contract 'critique' requires an effect",
  })) as FakeServe;
  await useFakeServe(page);
  await draftUntilProposed(page);
  await deploy(page);
  const feedback = page.locator(".run-failure");
  await expect(feedback).toContainText("No response was submitted for flow.reviewer within 5 minutes");
  await expect(page.locator(".omar-reaction.running")).toHaveCount(0);
  await expect(page.locator(".response-notice")).toBeHidden();
  await dragDivider(page, "Resize the conversation", -600);
  await expect(feedback).toBeVisible();
  const again = page.getByRole("button", { name: "Run again", exact: true });
  await again.click();
  const dialog = page.getByRole("dialog", { name: /Run ReviewFlow again/ });
  await expect(dialog).toContainText("from the beginning");
  // No run-wide step limit: a step's deadline is the workflow's `within`.
  await expect(dialog.getByLabel("Default step timeout")).toHaveCount(0);
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(again).toBeFocused();
  const previous = (await (await page.request.get(`${fake.url}/v1/runs`)).json()).runs;
  expect(previous).toHaveLength(1);
  await page.reload();
  await expect(feedback).toBeVisible();
  await again.click();
  await expect(dialog.getByLabel("Retry unanswered steps after")).toHaveValue("300");
  await dialog.getByLabel("Retry unanswered steps after").selectOption("900");
  const admission = page.waitForRequest((request) => request.method() === "POST" && request.url().endsWith("/v1/runs"));
  await dialog.getByRole("button", { name: "Confirm deploy" }).click();
  const body = (await admission).postDataJSON();
  expect(body.timeout_seconds).toBeUndefined();
  expect(body.retry_seconds).toBe(900);
  expect(body.inputs["flow.request"]).toBe("Review the release plan");
  await expect(feedback).toBeVisible();
  const restarted = (await (await page.request.get(`${fake.url}/v1/runs`)).json()).runs;
  expect(restarted).toHaveLength(2);
  expect(restarted[1].run_id).not.toBe(previous[0].run_id);
});

for (const viewport of [{ width: 1280, height: 900 }, { width: 390, height: 844 }]) {
  test(`workflow sorting menu orders real rows and supports keyboard dismissal at ${viewport.width}px`, async ({ page }) => {
    await page.setViewportSize(viewport);
    const browserErrors: string[] = [];
    page.on("pageerror", (error) => browserErrors.push(error.message));
    const fixtures = [
      { title: "Zulu running", status: "running" },
      { title: "Bravo failed", status: "failed" },
      { title: "alpha draft", status: "draft" },
      { title: "Delta paused", status: "paused" },
      { title: "Echo completed", status: "completed" },
      { title: "Omega running", status: "running" },
      { title: "Foxtrot stopped", status: "stopped" },
    ];
    await page.route("**/v1/chats", async (route) => {
      if (route.request().method() !== "GET") return route.continue();
      const response = await route.fetch();
      const data = await response.json();
      const template = data.conversations[0];
      data.conversations = fixtures.map((fixture, index) => ({
        ...template,
        id: `sort-${index}`,
        title: fixture.title,
        updated_at: Date.UTC(2026, 9, 6, 12, index),
        busy: false,
        run: fixture.status === "draft" ? null : { id: `run-${index}`, team: "Review flow", status: fixture.status },
      }));
      await route.fulfill({ response, json: data });
    });
    await useFakeServe(page);
    if (viewport.width < 900) await page.getByRole("button", { name: "Open chat history" }).click();
    const history = page.getByRole(viewport.width < 900 ? "dialog" : "complementary", { name: "Chat history" });
    const titles = history.locator(".workflow-title");
    const trigger = history.getByRole("button", { name: "Sort workflows", exact: true });
    const menu = history.getByRole("menu", { name: "Sort workflows" });
    await expect(titles).toHaveText(["Foxtrot stopped", "Omega running", "Echo completed", "Delta paused", "alpha draft", "Bravo failed", "Zulu running"]);
    await trigger.click();
    await expect(menu.getByRole("menuitemradio", { name: "Recent activity" })).toHaveAttribute("aria-checked", "true");
    await menu.getByRole("menuitemradio", { name: "Name A–Z" }).click();
    await expect(menu).toBeHidden();
    await expect(trigger).toBeFocused();
    await expect(titles).toHaveText(["alpha draft", "Bravo failed", "Delta paused", "Echo completed", "Foxtrot stopped", "Omega running", "Zulu running"]);
    await trigger.press("ArrowDown");
    await expect(menu.getByRole("menuitemradio", { name: "Name A–Z" })).toBeFocused();
    await page.keyboard.press("ArrowDown");
    await page.keyboard.press("Enter");
    await expect(titles).toHaveText(["Omega running", "Zulu running", "Bravo failed", "alpha draft", "Delta paused", "Foxtrot stopped", "Echo completed"]);
    await trigger.click();
    await expect(menu.getByRole("menuitemradio", { name: "Status", exact: true })).toHaveAttribute("aria-checked", "true");
    const menuBox = (await menu.boundingBox())!;
    expect(menuBox.x).toBeGreaterThanOrEqual(0);
    expect(menuBox.x + menuBox.width).toBeLessThanOrEqual(viewport.width);
    await page.screenshot({ path: `/tmp/omar-sort-menu-${viewport.width}.png` });
    await page.keyboard.press("Escape");
    await expect(menu).toBeHidden();
    await expect(history).toBeVisible();
    await expect(trigger).toBeFocused();
    await trigger.click();
    await history.getByRole("textbox", { name: "Search workflows" }).click();
    await expect(menu).toBeHidden();
    await history.getByRole("textbox", { name: "Search workflows" }).fill("running");
    await expect(titles).toHaveText(["Omega running", "Zulu running"]);
    await history.getByRole("textbox", { name: "Search workflows" }).fill("");
    fixtures[5].status = "failed";
    await expect(titles).toHaveText(["Zulu running", "Omega running", "Bravo failed", "alpha draft", "Delta paused", "Foxtrot stopped", "Echo completed"]);
    await trigger.click();
    await menu.getByRole("menuitemradio", { name: "Recent activity" }).click();
    await expect(titles).toHaveText(["Foxtrot stopped", "Omega running", "Echo completed", "Delta paused", "alpha draft", "Bravo failed", "Zulu running"]);
    expect(browserErrors).toEqual([]);
  });
}

test("workflow names save on Enter or blur, cancel on Escape, and survive reload", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  const history = page.getByRole("complementary", { name: "Chat history" });
  await history.locator(".workflow-title").dblclick();
  const name = history.getByRole("textbox", { name: "Workflow name", exact: true });
  const longTitle = "Set up Raisi Wire as ChatGPT → Claude Code → ChatGPT";
  await name.fill(longTitle);
  await name.press("Enter");
  const title = history.locator(".workflow-title");
  await expect(title).toHaveText(longTitle);
  for (const width of [1512, 1280]) {
    await page.setViewportSize({ width, height: 900 });
    await expect(title).toHaveCSS("text-overflow", "ellipsis");
    expect(await title.evaluate((element) => element.scrollWidth > element.clientWidth)).toBe(true);
    expect(await history.getByRole("list", { name: "Saved chats" }).evaluate((element) => element.scrollWidth <= element.clientWidth)).toBe(true);
  }
  await title.dblclick();
  await expect(name).toHaveValue(longTitle);
  const editor = (await name.boundingBox())!;
  const chevron = (await history.locator(".workflow-name svg").boundingBox())!;
  expect(editor.x + editor.width).toBeLessThan(chevron.x);
  await name.fill("Launch review");
  await name.press("Enter");
  await expect(history.locator(".workflow-title")).toHaveText("Launch review");
  // The top bar shows the title alone, with no "Workflow builder /" prefix.
  await expect(page.locator(".conversation-crumb")).toHaveText("Launch review");
  // The sidebar heading is just "Workflows": no WORKSPACE label, no count.
  await expect(history.locator(".sidebar-heading")).toHaveText("Workflows");
  await history.locator(".workflow-title").dblclick();
  await name.fill("Cancelled title");
  await name.press("Escape");
  await expect(history.locator(".workflow-title")).toHaveText("Launch review");
  await history.locator(".workflow-title").dblclick();
  await name.fill("Launch approvals");
  await history.getByRole("textbox", { name: "Search workflows" }).click();
  await expect(history.locator(".workflow-title")).toHaveText("Launch approvals");
  await page.reload();
  await expect(history.locator(".workflow-title")).toHaveText("Launch approvals");
  await history.getByRole("textbox", { name: "Search workflows" }).fill("approvals");
  await expect(history.locator(".workflow-title")).toHaveCount(1);
  await history.getByRole("textbox", { name: "Search workflows" }).fill("absent");
  await expect(history).toContainText("No workflows found");
});

test("splitter hover collapse and double-click reset keep the composer reachable", async ({ page }) => {
  await page.setViewportSize({ width: 1512, height: 900 });
  await useFakeServe(page);
  await draftUntilProposed(page);
  const divider = page.getByRole("separator", { name: "Resize the conversation" });
  const before = (await page.locator(".builder-panel").boundingBox())!;
  await dragDivider(page, "Resize the conversation", 90);
  await divider.dblclick({ position: { x: 2, y: 20 } });
  await expect.poll(async () => (await page.locator(".builder-panel").boundingBox())!.width).toBeCloseTo(before.width, 0);
  await divider.hover();
  await divider.getByRole("button", { name: "Hide the conversation" }).click();
  await expect(page.getByRole("button", { name: "Show the conversation" })).toBeVisible();
  await page.getByRole("button", { name: "Show the conversation" }).click();
  await expect(page.getByLabel("Describe a workflow")).toBeVisible();
});

test("step configuration validates real source edits and never starts a run", async ({ page }) => {
  await page.setViewportSize({ width: 1512, height: 900 });
  await useFakeServe(page);
  await draftUntilProposed(page);
  let admissions = 0;
  page.on("request", (request) => { if (request.method() === "POST" && request.url().endsWith("/v1/runs")) admissions++; });
  await page.locator(".omar-reaction").first().press("Enter");
  const inspector = page.getByRole("complementary", { name: "Step details" });
  const editPrompt = inspector.getByRole("button", { name: "Edit prompt", exact: true });
  await editPrompt.click();
  await expect(inspector.getByLabel("Step prompt")).toBeFocused();
  await inspector.getByLabel("Step prompt").fill("Discard this edit");
  await inspector.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(editPrompt).toBeFocused();
  await editPrompt.click();
  await expect(inspector.getByLabel("Step prompt")).toHaveValue(/Draft a concrete plan/);
  let releaseValidation: (() => void) | undefined;
  await page.route("**/v1/programs/check", async (route) => {
    if (String(route.request().postDataJSON().program).includes("ClaudeCode") && !releaseValidation) await new Promise<void>((resolve) => { releaseValidation = resolve; });
    return route.continue();
  });
  await inspector.getByLabel("Step execution agent").selectOption("ClaudeCode");
  await inspector.getByRole("button", { name: "Cancel", exact: true }).click();
  await inspector.getByRole("button", { name: "Apply configuration" }).click();
  await expect(page.getByRole("button", { name: "Deploy", exact: true })).toBeDisabled();
  releaseValidation?.();
  await expect(inspector.getByRole("button", { name: "Apply configuration", exact: true })).toBeDisabled();
  await editPrompt.click();
  await inspector.getByLabel("Step prompt").fill('Read $(request), then produce a "reviewed" plan.');
  await inspector.getByRole("button", { name: "Save", exact: true }).click();
  await expect(editPrompt).toBeVisible();
  await editPrompt.click();
  await expect(inspector.getByLabel("Step prompt")).toHaveValue('Read $(request), then produce a "reviewed" plan.');
  await inspector.getByRole("button", { name: "Cancel", exact: true }).click();
  await inspector.getByRole("button", { name: "Open source", exact: true }).click();
  const program = page.getByRole("textbox", { name: "OMAR program", exact: true });
  await expect(program).toContainText(/planner\s+: ClaudeCode/);
  await expect(program).toContainText(/\\"reviewed\\"/);
  await page.getByRole("separator", { name: "Resize the source pane" }).hover();
  await page.getByRole("button", { name: "Hide the source pane" }).click();
  await page.route("**/v1/programs/check", (route) => {
    if (String(route.request().postDataJSON().program).includes("Rejected edit")) return route.fulfill({ json: { ok: false, errors: ["The selected input is not declared."] } });
    return route.continue();
  });
  await page.locator(".omar-reaction").first().press("Enter");
  await editPrompt.click();
  await inspector.getByLabel("Step prompt").fill("Rejected edit");
  await inspector.getByRole("button", { name: "Save", exact: true }).click();
  await expect(inspector.getByRole("alert")).toContainText("not declared");
  await inspector.getByRole("button", { name: "Add connection", exact: true }).click();
  await inspector.getByLabel("Input connection").selectOption("critique");
  await inspector.getByRole("button", { name: "Add selected connection" }).click();
  await expect(inspector.getByRole("button", { name: "Remove input critique" })).toBeVisible();
  await inspector.getByRole("button", { name: "Remove input critique" }).click();
  await expect(page.locator(".connection")).toHaveText("review");
  expect(admissions).toBe(0);
  await page.screenshot({ path: "/tmp/omar-spec-configuration.png" });
});

test("workspace files refresh, preview snapshots, and dismiss on backdrop or Escape", async ({ page }) => {
  let refreshes = 0;
  let releaseRefresh: (() => void) | undefined;
  // The viewer lists the current run's workspaces, not the chat's history.
  await page.route("**/v1/runs/*/workspaces", async (route) => {
    refreshes++;
    if (refreshes === 2) await new Promise<void>((resolve) => { releaseRefresh = resolve; });
    return route.fulfill({ json: { workspaces: [{ id: "work-one", instance: "flow", deployment_id: "test", restored_from: null }] } });
  });
  await page.route("**/v1/workspaces/**", async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path.endsWith("/work-one")) return route.fulfill({ json: { snapshots: [{ id: "snap-one", label: "Initial workspace", created_at: 1700000000, sequence: 1 }] } });
    if (path.endsWith("/browse")) return route.fulfill({ json: { entries: [{ name: "CLAUDE.md", kind: "file", size: 32 }], truncated: false } });
    if (path.endsWith("/preview")) return route.fulfill({ json: { kind: "text", text: route.request().postDataJSON().snapshot ? "Saved instructions" : "Current instructions", size: 32 } });
    if (path.endsWith("/raw")) return route.fulfill({ body: "Saved instructions", headers: { "content-type": "text/plain", "content-disposition": "attachment; filename*=UTF-8''CLAUDE.md" } });
    return route.fulfill({ status: 404, json: { error: "Unexpected workspace operation" } });
  });
  await useFakeServe(page);
  await draftUntilProposed(page);
  await deploy(page);
  await expect(page.locator(".connection")).toContainText("observing");
  await page.getByRole("button", { name: "Files & versions" }).click();
  const modal = page.getByRole("dialog", { name: "Files" });
  await modal.getByRole("button", { name: /CLAUDE.md/ }).click();
  await expect(modal.getByLabel("File preview")).toContainText("Current instructions");
  await modal.getByLabel("File version").selectOption("snap-one");
  await expect(modal).toContainText("Saved version · read-only");
  await modal.getByRole("button", { name: /CLAUDE.md/ }).click();
  await expect(modal.getByLabel("File preview")).toContainText("Saved instructions");
  // The version shown is the one downloaded, whole.
  const widget = modal.getByLabel("File preview").getByRole("group", { name: "File CLAUDE.md" });
  await expect(widget).toContainText("MD · 32 B");
  const download = widget.getByRole("link", { name: "Download CLAUDE.md" });
  await expect(download).toHaveAttribute("href", /\/v1\/workspaces\/work-one\/raw\?path=CLAUDE.md&snapshot=snap-one&download=1$/);
  await expect(widget.getByRole("link", { name: "CLAUDE.md", exact: true })).toHaveAttribute("target", "_blank");
  const saved = page.waitForEvent("download");
  await download.click();
  expect((await saved).suggestedFilename()).toBe("CLAUDE.md");
  await modal.getByRole("button", { name: "Refresh", exact: true }).click();
  await expect(modal.getByRole("button", { name: "Refreshing…" })).toBeDisabled();
  releaseRefresh?.();
  await expect(modal.getByRole("button", { name: "Refresh", exact: true })).toBeEnabled();
  await page.screenshot({ path: "/tmp/omar-spec-files.png" });
  await page.mouse.click(5, 5);
  await expect(modal).toBeHidden();
  await expect(page.getByRole("button", { name: "Files & versions" })).toBeFocused();
  await page.getByRole("button", { name: "Files & versions" }).click();
  await page.keyboard.press("Escape");
  await expect(modal).toBeHidden();
});

test("companion proposal files can be viewed and reach checks and deployment", async ({ page, request }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  const files = { "schemas/decision.json": '{"type":"string","enum":["approved"]}' };
  const program = `type Decision from "./schemas/decision.json"

team Review[worker : Stub] {
  input request : string
  output result : Decision
  task worker(request) -> result "Review $(request)"
}

main ReviewRun { review = Review() }`;
  const result = await request.post(`${fake.url}/v1/agent/proposals`, { data: {
    token: fake.agentToken, program,
    files, summary: "A proposal with a schema", inputs: { "review.request": "hello" },
  } });
  expect(result.ok()).toBeTruthy();
  await expect(page.getByText("A proposal with a schema", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Files & versions" }).click();
  const dialog = page.getByRole("dialog", { name: "Files" });
  await dialog.getByRole("button", { name: "schemas/decision.json", exact: true }).click();
  await expect(dialog.getByLabel("File preview")).toContainText(files["schemas/decision.json"]);
  await dialog.getByRole("button", { name: "program.omar", exact: true }).click();
  await expect(dialog.getByLabel("File preview")).toContainText("main ReviewRun");
  await dialog.getByRole("button", { name: "Close files" }).click();
  await page.getByRole("button", { name: "Show the source pane" }).click();
  const check = page.waitForRequest((r) => r.url().endsWith("/v1/programs/check") && r.postDataJSON()?.files?.["schemas/decision.json"] === files["schemas/decision.json"]);
  await page.getByLabel("OMAR program").fill(program.replace('"Review $(request)"', '"Edited $(request)"'));
  await check;
  const deployment = page.waitForRequest((r) => r.url().endsWith("/v1/runs") && r.method() === "POST");
  await deploy(page);
  expect((await deployment).postDataJSON().files).toEqual(files);
});


test("workflow tabs support keyboard navigation and saved VS Code edits reach deployment", async ({ page }) => {
  let workspacePayload: {program: string; files?: Record<string, string>} | undefined;
  const savedFiles = { "schemas/edited.json": '{"type":"string"}' };
  await page.route("**/v1/workspaces/workflow", (route) => {
    workspacePayload = route.request().postDataJSON();
    return route.fulfill({ json: { workspace: { id: "workflow-test" } } });
  });
  await page.route("**/v1/workspaces/workflow-test/editor", (route) => route.fulfill({ json: { url: "about:blank" } }));
  await page.route("**/v1/workspaces/workflow-test/workflow", (route) => route.fulfill({ json: { program: workspacePayload!.program, files: savedFiles } }));
  await useFakeServe(page);
  await draftUntilProposed(page);
  await page.getByRole("button", { name: "Files & versions" }).click();
  const dialog = page.getByRole("dialog", { name: "Files" });
  const workflow = dialog.getByRole("tab", { name: "Workflow", exact: true });
  const workspaces = dialog.getByRole("tab", { name: "Run workspaces & versions" });
  await expect(workflow).toHaveAttribute("aria-selected", "true");
  const editorButton = dialog.getByRole("button", { name: "Open in Web VS Code", exact: true });
  const before = await editorButton.boundingBox();
  expect(before).not.toBeNull();
  await workflow.press("ArrowRight");
  await expect(editorButton).toBeVisible();
  const after = await editorButton.boundingBox();
  expect(after?.x).toBeCloseTo(before!.x, 0);
  expect(after?.y).toBeCloseTo(before!.y, 0);
  await expect(workspaces).toBeFocused();
  await expect(workspaces).toHaveAttribute("aria-selected", "true");
  await workspaces.press("ArrowLeft");
  await expect(workflow).toBeFocused();
  const popup = page.waitForEvent("popup");
  await dialog.getByRole("button", { name: "Open in Web VS Code", exact: true }).click();
  const editor = await popup;
  await expect(dialog.getByRole("link", { name: "Reopen editor" })).toBeVisible();
  expect(workspacePayload?.program).toContain("main");
  await dialog.getByRole("button", { name: "Apply saved changes" }).click();
  await dialog.getByRole("button", { name: "schemas/edited.json", exact: true }).click();
  await expect(dialog.getByLabel("File preview")).toContainText(savedFiles["schemas/edited.json"]);
  await editor.close();
  await dialog.getByRole("button", { name: "Close files" }).click();
  const deployment = page.waitForRequest((r) => r.url().endsWith("/v1/runs") && r.method() === "POST");
  await deploy(page);
  expect((await deployment).postDataJSON().files).toEqual(savedFiles);
});

test("workflow source and filename restore after reload without changing the transcript", async ({ page }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  await expect(page.locator(".messages")).toContainText("It is in your queue for approval.");
  const before = await (await page.request.get(`${fake.url}/v1/chat`)).json();
  await page.getByRole("button", {name:"Show the source pane"}).click();
  const source = page.getByRole("textbox", {name:"OMAR program"});
  const edited = "// saved edit\n" + before.messages.findLast((message: { design?: { program: string } }) => message.design)?.design.program;
  await source.fill(edited);
  await page.getByRole("textbox", {name:"Program file name"}).fill("edited.omar");
  await expect(page.locator(".workflow-save")).toHaveText("Saved");
  await page.reload();
  await expect(page.locator(".diagram-panel")).toBeVisible();
  await page.getByRole("button", {name:"Show the source pane"}).click();
  await expect(source).toContainText("// saved edit");
  await expect(page.getByRole("textbox", {name:"Program file name"})).toHaveValue("edited.omar");
  const after = await (await page.request.get(`${fake.url}/v1/chat`)).json();
  expect(after.messages).toEqual(before.messages);
});


test("workflows can be archived, undone, and restored after reload with their saved drafts", async ({ page, context }) => {
  await useFakeServe(page);
  await draftUntilProposed(page);
  await expect(page.locator(".messages")).toContainText("It is in your queue for approval.");
  const original = await (await page.request.get(`${fake.url}/v1/chat`)).json();
  const second = await context.newPage();
  try {
    await useFakeServe(second);
    await expect(second.locator(".messages")).toContainText("Review the release plan");
    const history = page.getByRole("complementary", {name:"Chat history"});
    await history.locator(".workflow-row").filter({hasText:"Review the release plan"}).getByRole("button", {name:"Archive workflow",exact:true}).click();
    await expect(history.getByRole("list", {name:"Saved chats"})).not.toContainText("Review the release plan");
    await expect(history.getByRole("status")).toContainText("Workflow archived");
    await expect(second.locator(".messages")).not.toContainText("Review the release plan");
    await history.getByRole("button", {name:"Undo",exact:true}).click();
    await expect(history.getByRole("list", {name:"Saved chats"})).toContainText("Review the release plan");
    await history.locator(".workflow-row").filter({hasText:"Review the release plan"}).getByRole("button", {name:"Archive workflow",exact:true}).click();
    await page.reload();
    await history.getByRole("button", {name:"Archive",exact:true}).click();
    await expect(history.getByRole("list", {name:"Archive"})).toContainText("Review the release plan");
    await history.getByRole("button", {name:"Restore workflow",exact:true}).click();
    await history.getByRole("button", {name:"Back to workflows",exact:true}).click();
    await history.getByRole("button", {name:/Review the release plan/}).click();
    await expect(page.locator(".messages")).toContainText("Review the release plan");
    await expect(page.locator(".diagram-panel")).toBeVisible();
    const restored = await (await page.request.get(`${fake.url}/v1/chat`)).json();
    expect(restored.id).toBe(original.id);
    expect(restored.messages).toEqual(original.messages);
  } finally { await second.close(); }
});

test("workflow archive failures keep the row and running workflows cannot be archived", async ({page}) => {
  await fake.close();
  fake = (await startFakeServe({stepMs:120,port:FAKE_SERVE_PORT,snapshot:"diagram-web.v1.json"})) as FakeServe;
  await useFakeServe(page);
  await draftUntilProposed(page);
  const history = page.getByRole("complementary", {name:"Chat history"});
  await page.route("**/v1/chats/*/archive", route => route.fulfill({status:409,json:{error:"Stop this workflow before archiving it."}}));
  await history.getByRole("button", {name:"Archive workflow",exact:true}).click();
  await expect(history.getByRole("alert")).toContainText("Stop this workflow");
  await expect(history.getByRole("list", {name:"Saved chats"})).toContainText("Review the release plan");
  await page.unroute("**/v1/chats/*/archive");
  await page.getByRole("button", {name:"Deploy",exact:true}).click();
  await page.getByRole("button", {name:"Confirm deploy",exact:true}).click();
  await expect(history.getByRole("button", {name:"Archive workflow",exact:true})).toBeDisabled();
});

for (const width of [1280, 390]) {
  test(`archive separates restoration from confirmed permanent deletion at ${width}px`, async ({page}) => {
    await page.setViewportSize({width, height: 900});
    await useFakeServe(page);
    await draftUntilProposed(page);
    await expect(page.locator(".messages")).toContainText("It is in your queue for approval.");
    // The workflow list opens from the chat pane's header.
    if (width < 761) await page.getByRole("navigation", {name:"Panes"}).getByRole("button", {name:"Chat"}).click();
    if (width < 901) await page.getByRole("button", {name:"Open chat history", exact:true}).click();
    const history = page.locator("#chat-history");
    const archive = history.getByRole("button", {name:"Archive",exact:true});
    await expect(archive).toHaveCSS("border-top-width", "0px");
    await expect(archive).toHaveCSS("background-color", "rgba(0, 0, 0, 0)");
    await expect(history.getByRole("button", {name:"Delete workflow permanently"})).toHaveCount(0);
    await history.getByRole("button", {name:"Archive workflow",exact:true}).click();
    // Mobile selection may close the drawer after archiving the selected chat.
    if (width < 901) {
      await expect(history).not.toBeVisible();
      await page.getByRole("button", {name:"Open chat history",exact:true}).click();
    }
    await archive.click();
    const row = history.locator(".archived-workflow").filter({hasText:"Review the release plan"});
    await row.getByRole("button", {name:"Delete workflow permanently"}).click();
    const confirm = page.getByRole("dialog", {name:"Delete workflow?",exact:true});
    await expect(confirm).toContainText("Review the release plan");
    await expect(confirm.getByRole("button", {name:"Cancel",exact:true})).toBeFocused();
    await confirm.getByRole("button", {name:"Cancel",exact:true}).click();
    await expect(confirm).toHaveCount(0);
    await expect(row).toBeVisible();
    await row.getByRole("button", {name:"Delete workflow permanently"}).click();
    await page.keyboard.press("Escape");
    await expect(confirm).toHaveCount(0);
    await row.getByRole("button", {name:"Delete workflow permanently"}).click();
    await page.route("**/v1/chats/*/delete", route => route.fulfill({status:500,json:{error:"Could not save history."}}));
    await confirm.getByRole("button", {name:"Delete permanently",exact:true}).click();
    await expect(confirm.getByRole("alert")).toHaveText("Could not save history.");
    await expect(row).toBeVisible();
    await page.unroute("**/v1/chats/*/delete");
    await confirm.getByRole("button", {name:"Delete permanently",exact:true}).click();
    await expect(confirm).toHaveCount(0);
    await expect(row).toHaveCount(0);
    await expect(history.getByRole("button", {name:"Undo",exact:true})).toHaveCount(0);
    await page.reload();
    if (width < 901) await page.getByRole("button", {name:"Open chat history",exact:true}).click();
    await archive.click();
    await expect(history).toContainText("No archived workflows.");
  });
}

test("a design's safety properties show their Lean proofs and single out what they are about", async ({ page }) => {
  await useFakeServe(page);
  await page.getByLabel("Describe a workflow").fill("Review the release plan, and prove it is safe");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();
  await expect(page.getByRole("group", { name: "Deploy design" })).toBeVisible();

  // Lean's verdicts arrive with the design: two proved, one not.
  await page.getByRole("button", { name: "Show the source pane" }).click();
  const tab = page.getByRole("tab", { name: /Properties/ });
  await expect(tab).toContainText("2/3");
  await tab.click();
  const panel = page.getByRole("tabpanel", { name: "Formal properties" });
  await expect(panel).toContainText("2 of 3 proved by Lean");
  const items = panel.locator(".property");
  await expect(items).toHaveCount(3);
  await expect(items.nth(0).locator(".property-status")).toHaveText("Proved");
  await expect(items.nth(2).locator(".property-status")).toHaveText("Not proved");

  // Nothing is singled out until a property is chosen.
  await expect(page.locator(".off-focus")).toHaveCount(0);
  await items.nth(0).locator(".property-summary").click();
  const proof = items.nth(0).getByLabel("Lean proof");
  await expect(proof).toContainText("theorem critique_comes_from_reviewer");
  await expect(proof.locator(".omar-tok-keyword").first()).toHaveText("theorem");
  await expect(proof.locator(".omar-tok-string").first()).toHaveText('"flow.critique"');
  // It is about the critique and the reviewer that writes it; the planner's
  // two reactions and the other ports step back.
  await expect(page.locator(".omar-reaction.in-focus")).toHaveCount(1);
  await expect(page.locator(".omar-reaction.off-focus")).toHaveCount(2);
  await expect(page.locator(".omar-action-group.in-focus")).toHaveCount(1);
  await expect(page.locator(".omar-team.in-focus")).toHaveCount(1);

  // One that does not hold says where Lean stopped.
  await items.nth(2).locator(".property-summary").click();
  await expect(items.nth(2).getByLabel("What Lean objected to")).toContainText("unsolved goals");
  await expect(items.nth(2).locator(".lean-line.has-problem").first()).toBeVisible();
  await items.nth(2).locator(".property-summary").click();
  await expect(page.locator(".off-focus")).toHaveCount(0);

  // An edited program is not what Lean checked; checking again is one click.
  await page.getByRole("tab", { name: "Source" }).click();
  const editor = page.getByLabel("OMAR program");
  await editor.locator(".cm-line", { hasText: "Find risks and omissions" }).click();
  await editor.press("End");
  await editor.pressSequentially(" Note any gaps.");
  await tab.click();
  await expect(panel.getByRole("status")).toContainText("The source has changed");
  await panel.getByRole("button", { name: "Check again" }).click();
  await expect(panel.getByRole("status")).toHaveCount(0);
  const asked = await (await fetch(`${FAKE_SERVE_URL}/v1/proofs`)).json();
  expect(asked.checks).toBe(1);

  // The proofs open in Web VS Code, one Lean file a property.
  const popup = page.waitForEvent("popup");
  await panel.getByRole("button", { name: "Open in Web VS Code" }).click();
  const opened = await popup;
  await expect(opened).toHaveURL(/\/fake-editor\/proofs$/);
  const workspace = (await (await fetch(`${FAKE_SERVE_URL}/v1/proofs`)).json()).workspace;
  expect(workspace.properties.map((file: { name: string }) => file.name)).toEqual([
    "critique_comes_from_reviewer", "answer_only_after_critique", "plan_always_reviewed",
  ]);
  expect(workspace.properties[0].source).toContain("def topology : Omar.Reactor.Topology");
  await opened.close();
});

for (const viewport of [{ width: 1440, height: 900 }, { width: 1280, height: 800 }]) {
  test(`the confirmation fits a ${viewport.width}x${viewport.height} window without scrolling`, async ({ page }) => {
    await page.setViewportSize(viewport);
    await useFakeServe(page);
    await draftUntilProposed(page);
    await page.getByRole("button", { name: "Deploy", exact: true }).click();
    const dialog = page.getByRole("dialog", { name: /Deploy/ });
    // Every section shows: the fake daemon has Docker Sandboxes installed.
    await expect(dialog.getByRole("checkbox", { name: "Run each team in a Docker Sandbox" })).toBeVisible();
    await expect(dialog.getByRole("button", { name: "Confirm deploy" })).toBeInViewport({ ratio: 1 });
    const overflow = await dialog.evaluate((element) => element.scrollHeight - element.clientHeight);
    expect(overflow).toBeLessThanOrEqual(0);
    // Opening a custom period grows the dialog; Confirm stays on screen.
    await dialog.getByRole("checkbox", { name: "Enable checkpoints" }).check();
    await dialog.getByLabel("Checkpoint cadence").selectOption("custom");
    await expect(dialog.getByRole("button", { name: "Confirm deploy" })).toBeInViewport({ ratio: 1 });
  });
}
