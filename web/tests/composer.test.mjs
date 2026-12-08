/**
 * What the composer sends: quotes ahead of the operator's words, attached
 * images' paths after them, and the thread splitting the quotes back out.
 */

import assert from "node:assert/strict";
import test from "node:test";

import { attachmentRefusal, splitQuotes, withAttachments, withQuotes } from "../app/lib/composer.ts";

test("one quote is sent as a single blockquote, as before", () => {
  assert.equal(withQuotes(["Which agent"], "The planner"), "> Which agent\n\nThe planner");
  assert.equal(withQuotes([], "plain"), "plain");
});

test("several quotes are sent as separate blockquotes and split back apart", () => {
  const text = withQuotes(["first line\nsecond line", "another"], "Both of these");
  assert.equal(text, "> first line\n> second line\n\n> another\n\nBoth of these");
  assert.deepEqual(splitQuotes(text), { quotes: ["first line\nsecond line", "another"], body: "Both of these" });
});

test("a message without a leading quote is all body", () => {
  assert.deepEqual(splitQuotes("no quote\n> later"), { quotes: [], body: "no quote\n> later" });
});

test("attached images' paths follow the message", () => {
  assert.equal(withAttachments("Look", []), "Look");
  assert.equal(
    withAttachments("Look", ["/home/a/1.png", "/home/a/2.jpg"]),
    "Look\n\n[Attached image: /home/a/1.png]\n[Attached image: /home/a/2.jpg]",
  );
});

test("only images the runtime accepts, under its size cap, can be attached", () => {
  assert.equal(attachmentRefusal({ name: "a.png", type: "image/png", size: 1024 }), null);
  assert.match(attachmentRefusal({ name: "a.svg", type: "image/svg+xml", size: 10 }), /not a PNG/);
  assert.match(attachmentRefusal({ name: "big.png", type: "image/png", size: 11 * 1024 * 1024 }), /larger than 10 MB/);
});
