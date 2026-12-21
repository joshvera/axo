import assert from "node:assert/strict";
import { test } from "node:test";
import { projectRequestSchema } from "../src/projects.ts";
import { sessionMetadataSchema } from "../src/session-sync.ts";

const metadata = { name: null, emoji: null, folderName: null, hasAgent: true, createdAt: null, lastMessageAt: null, archived: false };
test("session agent is reported explicitly and old metadata remains unknown", () => {
  assert.equal(sessionMetadataSchema.parse(metadata).agent, undefined);
  for (const agent of ["pi", "codex", "opencode", "claude-code", "agy"])
    assert.equal(sessionMetadataSchema.parse({ ...metadata, agent }).agent, agent);
  assert.equal(sessionMetadataSchema.safeParse({ ...metadata, agent: "invented" }).success, false);
});

test("Antigravity project defaults use the host model", () => {
  const update = { op: "update", id: "00000000-0000-4000-8000-000000000001", revision: 0 };
  const model = { provider: "local", id: "small" };
  assert.ok(projectRequestSchema.safeParse({ ...update, sessionModel: { agent: "agy" } }).success);
  assert.equal(projectRequestSchema.safeParse({ ...update, sessionModel: { agent: "agy", model } }).success, false);
  assert.ok(projectRequestSchema.safeParse({ ...update, sessionModel: { agent: "codex", model } }).success);
});
