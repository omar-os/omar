/**
 * What the composer sends: quotes and comments ahead of the operator's words, attached
 * images' paths after them, and the thread splitting the quotes back out.
 */

import assert from "node:assert/strict";
import test from "node:test";

import { attachmentName, attachmentRefusal, draftKey, enterSends, loadDraft, saveDraft, splitAttachments, splitQuotes, withAttachments, withQuotes } from "../app/lib/composer.ts";

test("a quote without a comment is a single blockquote ahead of the message", () => {
  assert.equal(withQuotes([{ quote: "Which agent", comment: "" }], "The planner"), "> Which agent\n\nThe planner");
  assert.equal(withQuotes([], "plain"), "plain");
});

test("each quote is followed by its comment, then the message", () => {
  const text = withQuotes(
    [{ quote: "first line\nsecond line", comment: "too vague" }, { quote: "another", comment: " keep this " }],
    "Fix both",
  );
  assert.equal(text, "> first line\n> second line\n\ntoo vague\n\n> another\n\nkeep this\n\nFix both");
  assert.deepEqual(splitQuotes(text), [
    { kind: "quote", text: "first line\nsecond line" },
    { kind: "text", text: "too vague" },
    { kind: "quote", text: "another" },
    { kind: "text", text: "keep this\n\nFix both" },
  ]);
});

test("quotes with comments can be sent without a message of their own", () => {
  assert.equal(withQuotes([{ quote: "q", comment: "c" }], ""), "> q\n\nc");
});

test("consecutive quotes stay separate, and a fenced > is not a quote", () => {
  assert.deepEqual(splitQuotes("> a\n\n> b\n\nbody"), [
    { kind: "quote", text: "a" },
    { kind: "quote", text: "b" },
    { kind: "text", text: "body" },
  ]);
  assert.deepEqual(splitQuotes("no quote\n```\n> prompt\n```"), [{ kind: "text", text: "no quote\n```\n> prompt\n```" }]);
});

test("a ~~~ or longer fence keeps its > lines and shorter fences inside it", () => {
  const tilde = "see\n~~~\n> prompt\n~~~";
  assert.deepEqual(splitQuotes(tilde), [{ kind: "text", text: tilde }]);
  const long = "````md\n```\n> prompt\n```\n````\n> after";
  assert.deepEqual(splitQuotes(long), [
    { kind: "text", text: "````md\n```\n> prompt\n```\n````" },
    { kind: "quote", text: "after" },
  ]);
});

test("a message's indentation survives, so indented code stays code", () => {
  assert.deepEqual(splitQuotes("    let x = 1;\n    x += 1;\n"), [{ kind: "text", text: "    let x = 1;\n    x += 1;" }]);
  assert.deepEqual(splitQuotes("> q\n\n    code"), [{ kind: "quote", text: "q" }, { kind: "text", text: "    code" }]);
});

test("an image can be sent without words", () => {
  assert.equal(withAttachments("", ["/a/1.png"]), "[Attached image: /a/1.png]");
  assert.deepEqual(splitAttachments(withAttachments("", ["/a/1.png"])), { body: "", paths: ["/a/1.png"] });
});

test("attached images' paths follow the message", () => {
  assert.equal(withAttachments("Look", []), "Look");
  assert.equal(
    withAttachments("Look", ["/home/a/1.png", "/home/a/2.jpg"]),
    "Look\n\n[Attached image: /home/a/1.png]\n[Attached image: /home/a/2.jpg]",
  );
});

test("attached images' paths are split off the end for display", () => {
  const text = withAttachments("Look", ["/home/a/1.png", "/home/a/2.jpg"]);
  assert.deepEqual(splitAttachments(text), { body: "Look", paths: ["/home/a/1.png", "/home/a/2.jpg"] });
  assert.deepEqual(splitAttachments("[Attached image: /x.png] mid-text"), { body: "[Attached image: /x.png] mid-text", paths: [] });
});

test("only names the runtime gives saved images are served", () => {
  const id = "0b7f0a52-3c8e-4f8a-9a34-5b2a3c4d5e6f";
  assert.equal(attachmentName(`/home/u/.omar/ea/1/attachments/${id}.png`), `${id}.png`);
  assert.equal(attachmentName(`C:\\omar\\attachments\\${id}.webp`), `${id}.webp`);
  assert.equal(attachmentName("/etc/passwd"), null);
  assert.equal(attachmentName(`/x/${id}.bad.ext`), null);
  assert.equal(attachmentName(`/x/${id}.png/..`), null);
});

test("all file types share the runtime size cap", () => {
  assert.equal(attachmentRefusal({ name: "a.png", type: "image/png", size: 1024 }), null);
  assert.equal(attachmentRefusal({ name: "a.svg", type: "image/svg+xml", size: 10 }), null);
  assert.match(attachmentRefusal({ name: "big.png", type: "image/png", size: 11 * 1024 * 1024 }), /larger than 10 MB/);
  // A desktop drag may carry no type; the name decides.
  assert.equal(attachmentRefusal({ name: "Shot.JPG", type: "", size: 10 }), null);
  assert.equal(attachmentRefusal({ name: "notes", type: "", size: 10 }), null);
});

test("Enter sends on a desktop and is a new line on a touch screen", () => {
  const key = (init = {}) => ({ key: "Enter", shiftKey: false, ctrlKey: false, metaKey: false, isComposing: false, keyCode: 13, ...init });
  assert.equal(enterSends(key(), false), true);
  assert.equal(enterSends(key(), true), false);
  // Shift+Enter is a new line everywhere; Ctrl/Cmd+Enter sends everywhere,
  // which is how an iPad's hardware keyboard sends.
  for (const touch of [false, true]) {
    assert.equal(enterSends(key({ shiftKey: true }), touch), false);
    assert.equal(enterSends(key({ metaKey: true }), touch), true);
    assert.equal(enterSends(key({ ctrlKey: true }), touch), true);
    // Mid-IME composition Enter picks a candidate.
    assert.equal(enterSends(key({ isComposing: true }), touch), false);
    assert.equal(enterSends(key({ keyCode: 229 }), touch), false);
    assert.equal(enterSends(key({ key: "a" }), touch), false);
  }
});

/** An in-memory Storage, for the draft functions. */
function memoryStorage() {
  const items = new Map();
  return { items, getItem: (key) => items.get(key) ?? null, setItem: (key, value) => items.set(key, String(value)), removeItem: (key) => items.delete(key) };
}

test("a chat's draft is kept per session and chat, and forgotten once empty", () => {
  const storage = memoryStorage();
  const draft = { text: "half a thought", quotes: [{ quote: "q", comment: "c" }], attachments: [{ name: "a.png", path: "/x/a.png", isImage: true }] };
  saveDraft(storage, "http://127.0.0.1:7461", "chat-1", draft);
  assert.deepEqual(loadDraft(storage, "http://127.0.0.1:7461", "chat-1"), draft);
  assert.equal(loadDraft(storage, "http://127.0.0.1:7461", "chat-2"), null);
  assert.equal(loadDraft(storage, "http://127.0.0.1:7462", "chat-1"), null);
  // Sending empties the composer, which forgets the draft.
  saveDraft(storage, "http://127.0.0.1:7461", "chat-1", { text: "", quotes: [], attachments: [] });
  assert.equal(storage.items.size, 0);
});

test("a damaged or unreadable draft reads as none", () => {
  const storage = memoryStorage();
  storage.setItem(draftKey("s", "c"), "{not json");
  assert.equal(loadDraft(storage, "s", "c"), null);
  storage.setItem(draftKey("s", "c"), JSON.stringify({ text: 3, quotes: [{ quote: 1 }], attachments: [{ name: "a" }] }));
  assert.equal(loadDraft(storage, "s", "c"), null);
  assert.equal(loadDraft(null, "s", "c"), null);
  const throwing = { getItem() { throw new Error("SecurityError"); }, setItem() { throw new Error("QuotaExceededError"); }, removeItem() {} };
  assert.equal(loadDraft(throwing, "s", "c"), null);
  assert.doesNotThrow(() => saveDraft(throwing, "s", "c", { text: "x", quotes: [], attachments: [] }));
});
