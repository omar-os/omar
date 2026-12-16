/**
 * Where Mission Control opens and saves files: a reply's attachments and the
 * artifacts panel's files, and how their sizes read.
 */

import assert from "node:assert/strict";
import test from "node:test";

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
