/**
 * Where Mission Control opens and saves files: a reply's attachments and the
 * artifacts panel's files, how their sizes and types read, and where a reply
 * places its files.
 */

import assert from "node:assert/strict";
import test from "node:test";

import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import Markdown from "react-markdown";

import { FILE_TAG, fileKind, fileTypeLabel, isShownImage, linkedFile, placeFiles } from "../app/lib/files.ts";
import { chatFileUrl, formatFileSize, workspaceFileUrl } from "../app/lib/runtime-client.ts";

test("a reply's file opens from its id, and saves with download", () => {
  const id = "6f1c8a2e-0000-4000-8000-000000000000";
  assert.equal(chatFileUrl("http://127.0.0.1:7300/", id), `http://127.0.0.1:7300/v1/chat/files/${id}`);
  assert.equal(chatFileUrl("http://127.0.0.1:7300/chats/c1", id, true), `http://127.0.0.1:7300/chats/c1/v1/chat/files/${id}?download=1`);
});

test("an artifact's path and version are encoded into its download", () => {
  assert.equal(
    workspaceFileUrl("http://127.0.0.1:7300", "work-one", "out/my plan&notes.pdf", ""),
    "http://127.0.0.1:7300/v1/workspaces/work-one/raw?path=out%2Fmy+plan%26notes.pdf",
  );
  assert.equal(
    workspaceFileUrl("http://127.0.0.1:7300", "work-one", "a.pdf", "snap-1", true),
    "http://127.0.0.1:7300/v1/workspaces/work-one/raw?path=a.pdf&snapshot=snap-1&download=1",
  );
});

test("file sizes read in bytes, KB or MB", () => {
  assert.equal(formatFileSize(512), "512 B");
  assert.equal(formatFileSize(1536), "1.5 KB");
  assert.equal(formatFileSize(5 * 1024 * 1024), "5.0 MB");
});

test("each file gets a generic icon for its kind, and its extension as its type", () => {
  assert.equal(fileKind("ios-plan.pdf"), "document");
  assert.equal(fileKind("chart.PNG"), "image");
  assert.equal(fileKind("logs.tar.gz"), "archive");
  assert.equal(fileKind("out/results.csv"), "code");
  assert.equal(fileKind("Makefile"), "other");
  assert.equal(fileKind(".env"), "other");
  assert.equal(fileTypeLabel("ios-plan.pdf"), "PDF");
  assert.equal(fileTypeLabel("Makefile"), "File");
});

const plan = { id: "f-plan", name: "ios plan.pdf", size: 598 };
const data = { id: "f-data", name: "results.csv", size: 2048 };
const logs = { id: "f-logs", name: "logs.zip", size: 10 };

test("a file: link names an attached file by its name, encoded or not", () => {
  assert.equal(linkedFile("file:ios%20plan.pdf", [plan, data]), plan);
  assert.equal(linkedFile("file:ios plan.pdf", [plan, data]), plan);
  assert.equal(linkedFile("file:results.csv", [plan, data]), data);
  assert.equal(linkedFile("file:missing.pdf", [plan, data]), null);
  assert.equal(linkedFile("https://example.com/results.csv", [plan, data]), null);
});

test("images the runtime serves for display are shown; SVG and the rest are not", () => {
  for (const name of ["a.png", "a.JPG", "a.jpeg", "a.gif", "out/a.webp"]) assert.equal(isShownImage(name), true, name);
  for (const name of ["a.svg", "a.pdf", "a.bmp", "png", ".png"]) assert.equal(isShownImage(name), false, name);
});

/** A reply as Mission Control renders it, with each banner as `[BANNER name]`. */
function render(text, files) {
  return renderToStaticMarkup(createElement(Markdown, {
    rehypePlugins: [placeFiles(files)],
    components: { [FILE_TAG]: ({ node }) => `[BANNER ${files.find((f) => f.id === node.properties.dataFileId).name}]` },
  }, text));
}

test("a placed file renders where the reply links it, and the rest follow the text", () => {
  const html = render(
    "Here is [the plan](<file:ios plan.pdf>) for review.\n\nThe numbers are in [the data](file:results.csv).\n\nThat's all.",
    [plan, data, logs],
  );
  assert.equal(
    html,
    "<p>Here is [BANNER ios plan.pdf] for review.</p>\n<p>The numbers are in [BANNER results.csv].</p>\n<p>That&#x27;s all.</p>[BANNER logs.zip]",
  );
});

test("a file: link naming no attached file is its text, not a banner or a link", () => {
  const html = render("See [the old plan](file:old.pdf) and `[code](file:ios%20plan.pdf)`.", [plan]);
  assert.equal(html, "<p>See the old plan and <code>[code](file:ios%20plan.pdf)</code>.</p>[BANNER ios plan.pdf]");
  assert.equal(render("No files, [but a link](file:plan.pdf).", []), "<p>No files, but a link.</p>");
});

test("markdown image syntax places an attached file with its caption", () => {
  const chart = { id: "f-chart", name: "my chart.png", size: 9 };
  const html = renderToStaticMarkup(createElement(Markdown, {
    rehypePlugins: [placeFiles([chart, plan])],
    components: { [FILE_TAG]: ({ node }) => `[${node.properties.dataFileId}|${node.properties.dataAlt ?? ""}]` },
  }, "Before\n\n![Build times](<file:my chart.png>)\n\n![gone](file:old.png) now"));
  assert.equal(
    html,
    '<p>Before</p>\n<p>[f-chart|Build times]</p>\n<p>gone now</p>[f-plan|]',
  );
});

test("an image that is not an attached file is its alt text, wherever it stands", () => {
  for (const [text, html] of [
    ["![remote](https://example.com/logo.svg)", "<p>remote</p>"],
    ["![relative](out/a.png) and ![root](/a.png)", "<p>relative and root</p>"],
    ["**![bold](https://example.com/a.png)**", "<p><strong>bold</strong></p>"],
    ["[![linked](https://example.com/a.png)](https://example.com)", '<p><a href="https://example.com">linked</a></p>'],
    ["[![nested](https://example.com/a.png)](file:gone.pdf)", "<p>nested</p>"],
    ["![ref][r]\n\n[r]: https://example.com/a.png", "<p>ref</p>"],
  ]) assert.equal(render(text, []), html);
});

test("a link around a placed file gives way to it, and its other words stay", () => {
  assert.equal(render("[![plan](<file:ios plan.pdf>)](?chat=another)", [plan]), "<p>[BANNER ios plan.pdf]</p>");
  assert.equal(render("[see **![plan](<file:ios plan.pdf>)**](https://example.com)", [plan]), "<p>see <strong>[BANNER ios plan.pdf]</strong></p>");
  assert.equal(render("[![plan](<file:ios plan.pdf>)](file:gone.pdf)", [plan]), "<p>[BANNER ios plan.pdf]</p>");
});
