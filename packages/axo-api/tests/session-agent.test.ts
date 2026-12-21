import assert from "node:assert/strict";
import { test } from "node:test";
import { projectRequestSchema } from "../src/projects.ts";
import { clientHelloResultSchema, clientHostHelloResultSchema, clientSessionsParamsSchema, sessionMetadataSchema } from "../src/session-sync.ts";

const metadata = { name: null, emoji: null, folderName: null, hasAgent: true, createdAt: null, lastMessageAt: null, archived: false };
test("session agent is reported explicitly and old metadata remains unknown", () => {
  assert.equal(sessionMetadataSchema.parse(metadata).agent, undefined);
  for (const agent of ["pi", "codex", "opencode", "claude-code", "agy"])
    assert.equal(sessionMetadataSchema.parse({ ...metadata, agent }).agent, agent);
  assert.equal(sessionMetadataSchema.safeParse({ ...metadata, agent: "invented" }).success, false);
});

test("Antigravity projects accept Helium Medium or the host model", () => {
  const update = { op: "update", id: "00000000-0000-4000-8000-000000000001", revision: 0 };
  const model = { provider: "local", id: "small" };
  const coordinatorModel = { agent: "agy", model: { provider: "antigravity", id: "gemini-helium" }, thinkingLevel: "medium" };
  assert.ok(projectRequestSchema.safeParse({ ...update, coordinatorModel }).success);
  assert.ok(projectRequestSchema.safeParse({ ...update, sessionModel: { agent: "agy" } }).success);
  assert.equal(projectRequestSchema.safeParse({ ...update, sessionModel: { agent: "agy", model } }).success, false);
  assert.ok(projectRequestSchema.safeParse({ ...update, sessionModel: { agent: "codex", model } }).success);
});

test("relayed, direct and live session listings preserve mixed agent identities and unknown metadata", () => {
  const hostId = "00000000-0000-4000-8000-000000000001";
  const sessions = ["pi", "agy", undefined].map((agent, index) => ({
    hostId, sessionId: "00000000-0000-4000-8000-00000000000" + (index + 2),
    metadata: agent ? { ...metadata, agent } : metadata, epoch: null, head: 0, status: null,
  }));
  assert.deepEqual(clientHelloResultSchema.parse({ hosts: [], sessions }).sessions, sessions);
  assert.deepEqual(clientHostHelloResultSchema.parse({ online: true, hostGeneration: hostId, sessions }).sessions, sessions);
  assert.deepEqual(clientSessionsParamsSchema.parse({ hostId, sessions }).sessions, sessions);
});
