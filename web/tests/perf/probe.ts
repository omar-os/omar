/**
 * What the browser did between an action and its result, from the DevTools
 * protocol: each request's wait for a connection, and bytes received. Long
 * tasks come from a PerformanceObserver installed before the app loads.
 */

import type { BrowserContext, CDPSession, Page } from "@playwright/test";

export type RequestRecord = {
  tab: number;
  method: string;
  path: string;
  /** Since the action, ms. */
  startedAt: number;
  /** Queued in the browser plus stalled waiting for a socket, ms. */
  blockedMs: number;
  /** Request sent to headers received, ms; null if none arrived. */
  waitMs: number | null;
  bytes: number;
  /** Still open when the window closed (a stream, or stuck). */
  open: boolean;
};

type Pending = RequestRecord & { id: string; wallStart: number; monoStart: number };

/** Records network activity of every tab given, between `start` and `stop`. */
export class NetworkProbe {
  private sessions: CDPSession[] = [];
  private requests = new Map<string, Pending>();
  private recording = false;
  private t0 = 0;

  async attach(pages: Page[], context: BrowserContext): Promise<void> {
    for (const [tab, page] of pages.entries()) {
      const session = await context.newCDPSession(page);
      await session.send("Network.enable");
      const key = (id: string) => `${tab}:${id}`;
      session.on("Network.requestWillBeSent", (event) => {
        if (!this.recording) return;
        const url = new URL(event.request.url);
        if (!url.protocol.startsWith("http")) return;
        this.requests.set(key(event.requestId), {
          id: event.requestId, tab, method: event.request.method, path: url.pathname,
          startedAt: Math.round(event.wallTime * 1000 - this.t0), wallStart: event.wallTime * 1000,
          monoStart: event.timestamp, blockedMs: 0, waitMs: null, bytes: 0, open: true,
        });
      });
      session.on("Network.responseReceived", (event) => {
        const request = this.requests.get(key(event.requestId));
        const timing = event.response.timing;
        if (!request || !timing) return;
        // Queueing ends at `requestTime`; stalling ends at the first of DNS,
        // connect or send. Both are time spent waiting, not working.
        const firstPhase = [timing.dnsStart, timing.connectStart, timing.sendStart].find((value) => value >= 0) ?? 0;
        request.blockedMs = Math.round((timing.requestTime - request.monoStart) * 1000 + firstPhase);
        request.waitMs = Math.round(timing.receiveHeadersEnd - timing.sendEnd);
      });
      // A stream's bytes are its events: Chrome's per-chunk counts for an
      // EventSource are not reliable. Other responses count at loadingFinished.
      session.on("Network.eventSourceMessageReceived", (event) => {
        const request = this.requests.get(key(event.requestId));
        if (request) request.bytes += event.data.length + event.eventName.length + event.eventId.length;
      });
      session.on("Network.loadingFinished", (event) => {
        const request = this.requests.get(key(event.requestId));
        if (!request) return;
        request.bytes += event.encodedDataLength;
        request.open = false;
      });
      session.on("Network.loadingFailed", (event) => {
        const request = this.requests.get(key(event.requestId));
        if (request) request.open = false;
      });
      this.sessions.push(session);
    }
  }

  start(): void {
    this.requests.clear();
    this.recording = true;
    this.t0 = Date.now();
  }

  /** A request still waiting for a socket has no timing yet: its wait so far counts. */
  stop(): RequestRecord[] {
    this.recording = false;
    const now = Date.now();
    return [...this.requests.values()].map((pending) => {
      const { tab, method, path, startedAt, waitMs, bytes, open } = pending;
      const blockedMs = waitMs === null && open ? Math.round(now - pending.wallStart) : pending.blockedMs;
      return { tab, method, path, startedAt, blockedMs, waitMs, bytes, open };
    });
  }

  async detach(): Promise<void> {
    await Promise.all(this.sessions.map((session) => session.detach().catch(() => {})));
    this.sessions = [];
  }
}

/** Installed with `addInitScript`, so it observes from the first task. */
export function installLongTaskObserver(): void {
  const tasks: { start: number; duration: number }[] = [];
  (window as unknown as { __longTasks: typeof tasks }).__longTasks = tasks;
  try {
    new PerformanceObserver((list) => {
      for (const entry of list.getEntries()) tasks.push({ start: entry.startTime, duration: entry.duration });
    }).observe({ type: "longtask", buffered: true });
  } catch { /* not supported: reads as none */ }
}

/** Long tasks on `page` since `since` (performance.now() ms). */
export async function longTasks(page: Page, since: number): Promise<{ count: number; totalMs: number; maxMs: number; blockingMs: number }> {
  const tasks = await page.evaluate((since) => (window as unknown as { __longTasks?: { start: number; duration: number }[] }).__longTasks?.filter((task) => task.start >= since) ?? [], since);
  const durations = tasks.map((task) => task.duration);
  return {
    count: durations.length,
    totalMs: Math.round(durations.reduce((sum, value) => sum + value, 0)),
    maxMs: Math.round(Math.max(0, ...durations)),
    // Total blocking time: the part of each long task past 50 ms.
    blockingMs: Math.round(durations.reduce((sum, value) => sum + Math.max(0, value - 50), 0)),
  };
}

/** What Chrome does to a background tab's document; headless pages are all foreground. */
export async function setVisibility(page: Page, state: "visible" | "hidden"): Promise<void> {
  await page.evaluate((state) => {
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => state });
    Object.defineProperty(document, "hidden", { configurable: true, get: () => state === "hidden" });
    document.dispatchEvent(new Event("visibilitychange"));
  }, state);
}
