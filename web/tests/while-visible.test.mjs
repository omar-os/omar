/**
 * Every tab holds a chat stream, and a browser gives a host 6 HTTP/1.1
 * connections across all tabs: six streams left a chat switch queued behind
 * them for ~14 s. A hidden tab gives its stream's connection back.
 */

import assert from "node:assert/strict";
import test from "node:test";

import { whileVisible } from "../app/lib/while-visible.ts";

function page(visibilityState = "visible") {
  const target = new EventTarget();
  return Object.assign(target, {
    visibilityState,
    show() { this.visibilityState = "visible"; this.dispatchEvent(new Event("visibilitychange")); },
    hide() { this.visibilityState = "hidden"; this.dispatchEvent(new Event("visibilitychange")); },
  });
}

function streams() {
  const log = { opened: 0, closed: 0, hidden: 0 };
  const open = () => { log.opened += 1; return () => { log.closed += 1; }; };
  return { log, open, onHidden: () => { log.hidden += 1; } };
}

test("a visible tab holds its stream until stopped", () => {
  const tab = page();
  const { log, open, onHidden } = streams();
  const stop = whileVisible(open, onHidden, tab);
  assert.deepEqual(log, { opened: 1, closed: 0, hidden: 0 });
  stop();
  assert.deepEqual(log, { opened: 1, closed: 1, hidden: 0 });
});

test("hiding the tab closes its stream, and showing it opens a new one", () => {
  const tab = page();
  const { log, open, onHidden } = streams();
  const stop = whileVisible(open, onHidden, tab);
  tab.hide();
  assert.deepEqual(log, { opened: 1, closed: 1, hidden: 1 });
  tab.show();
  assert.deepEqual(log, { opened: 2, closed: 1, hidden: 1 });
  stop();
  assert.deepEqual(log, { opened: 2, closed: 2, hidden: 1 });
});

test("a tab opened in the background connects only once shown", () => {
  const tab = page("hidden");
  const { log, open, onHidden } = streams();
  const stop = whileVisible(open, onHidden, tab);
  assert.equal(log.opened, 0);
  tab.show();
  assert.equal(log.opened, 1);
  stop();
  assert.equal(log.closed, 1);
});

test("once stopped, visibility changes open nothing", () => {
  const tab = page();
  const { log, open, onHidden } = streams();
  whileVisible(open, onHidden, tab)();
  tab.hide();
  tab.show();
  assert.deepEqual(log, { opened: 1, closed: 1, hidden: 0 });
});
