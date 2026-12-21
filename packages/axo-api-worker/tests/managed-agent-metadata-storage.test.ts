import assert from "node:assert/strict";
import { test } from "node:test";
import { clientSessionSchema } from "@axo/protocol";
import { ManagedAgentMetadata } from "../src/mcp/agent-metadata";
import type { HostCommandOutcome } from "../src/host-do";
import { sqlStorage } from "./sql-storage";

const id = "00000000-0000-4000-8000-000000000001";
const agent = { id, name: "Builder", harness: "pi", status: "working", createdAt: "2026-12-21T00:00:00.000Z",
  updatedAt: "2026-12-21T00:00:00.000Z", lastActivityAt: "2026-12-21T00:00:00.000Z" };
function input(name: string, args: Record<string, unknown>) {
  return { accountId: "account", clientId: "client", access: "all" as const, deadlineMs: 1_000,
    frame: { jsonrpc: "2.0", id: 1, method: "tools/call", params: { name, arguments: args } } };
}
function response(data: Record<string, unknown>): HostCommandOutcome {
  return { result: { response: { jsonrpc: "2.0", id: 1, result: { structuredContent: data, content: [] } } } };
}
function data(outcome: HostCommandOutcome) {
  assert.ok("result" in outcome);
  return (outcome.result as { response: { result: { structuredContent: { agent: typeof agent & { purpose?: string; statusText?: string }; error?: { code: string } } } } }).response.result.structuredContent;
}

test("SQLite overlay and clear tombstones survive re-instantiation independently of daemon metadata", async () => {
  const sql = sqlStorage();
  ManagedAgentMetadata.migrate(sql);
  const notices: string[] = [];
  let store = new ManagedAgentMetadata(sql, () => [], id => notices.push(id));
  const forward = async () => response({ agent });
  const updated = data(await store.call(input("agents_update", { agentId: id, purpose: " Ship ", statusText: " Testing " }), true, forward)).agent;
  assert.equal(updated.purpose, "Ship");
  assert.equal(updated.statusText, "Testing");
  assert.equal(updated.status, "working");
  assert.equal(updated.lastActivityAt, agent.lastActivityAt);
  store = new ManagedAgentMetadata(sql, () => [], id => notices.push(id));
  const offline = async (): Promise<HostCommandOutcome> => { throw new Error("Must not forward while offline"); };
  assert.equal(data(await store.call(input("agents_get", { agentId: id }), false, offline)).agent.purpose, "Ship");
  await store.call(input("agents_update", { agentId: id, purpose: null }), false, offline);
  store = new ManagedAgentMetadata(sql, () => [], id => notices.push(id));
  const cleared = data(await store.call(input("agents_get", { agentId: id }), true, forward)).agent;
  assert.equal(Object.hasOwn(cleared, "purpose"), false);
  assert.equal(cleared.statusText, "Testing");
  assert.deepEqual(notices, [id, id]);
  await store.call(input("agents_update", { agentId: id, statusText: "Testing" }), true, forward);
  assert.deepEqual(notices, [id, id], "unchanged metadata does not broadcast again");
});

test("create metadata idempotency rejects changed input, recovers an ambiguous create, and never resets subsequent edits", async () => {
  const sql = sqlStorage();
  ManagedAgentMetadata.migrate(sql);
  const store = new ManagedAgentMetadata(sql, () => [], () => {});
  const create = input("agents_create", { idempotencyKey: "create-key", harness: "pi", purpose: " Original ", statusText: "Starting" });
  let calls = 0;
  const unknown = async (): Promise<HostCommandOutcome> => { calls++; return { error: { code: -32004, message: "Reply lost; call may have run" } }; };
  await store.call(create, true, unknown);
  const recover = async () => { calls++; return response({ agent, created: false }); };
  assert.equal(data(await store.call(create, true, recover)).agent.purpose, "Original");
  await store.call(input("agents_update", { agentId: id, purpose: null, statusText: "Done" }), true, async () => response({ agent }));
  const replay = data(await store.call(create, true, recover)).agent;
  assert.equal(Object.hasOwn(replay, "purpose"), false);
  assert.equal(replay.statusText, "Done");
  const conflict = data(await store.call(input("agents_create", { idempotencyKey: "create-key", harness: "pi", purpose: "Different" }), true, recover));
  assert.equal(conflict.error?.code, "idempotencyConflict");
  assert.equal(calls, 3, "conflicting metadata never reaches the daemon");
});

test("offline MCP reads preserve Antigravity session identity without implying availability", async () => {
  const sql = sqlStorage();
  ManagedAgentMetadata.migrate(sql);
  const session = clientSessionSchema.parse({
    hostId: id, sessionId: id, epoch: null, head: 0, status: null,
    metadata: { name: null, emoji: null, folderName: null, hasAgent: true, agent: "agy",
      createdAt: null, lastMessageAt: null, archived: false },
  });
  const store = new ManagedAgentMetadata(sql, () => [session], () => {});
  const result = data(await store.call(input("agents_get", { agentId: id }), false, async () => {
    throw new Error("Unexpected offline forwarding");
  }));
  assert.equal(result.agent.harness, "agy");
  assert.equal(result.agent.status, "unavailable");
});

test("concurrent creates for one principal and key serialize across daemon awaits", async () => {
  const sql = sqlStorage();
  ManagedAgentMetadata.migrate(sql);
  const store = new ManagedAgentMetadata(sql, () => [], () => {});
  const create = input("agents_create", { idempotencyKey: "worker-key", harness: "pi" });
  let active = 0;
  let peak = 0;
  const forward = async () => {
    active++;
    peak = Math.max(peak, active);
    await Promise.resolve();
    active--;
    return response({ agent, created: false });
  };
  const results = await Promise.all([store.call(create, true, forward), store.call(create, true, forward)]);
  assert.equal(peak, 1);
  for (const result of results) assert.equal(data(result).agent.id, id);
});

test("cloud attachment identity survives the metadata TTL and a HostDO restart", async () => {
  const sql = sqlStorage();
  ManagedAgentMetadata.migrate(sql);
  const open = () => new ManagedAgentMetadata(sql, () => [], () => {});
  const attach = (sessionId?: string) => ({ ...input("agents_create", {
    idempotencyKey: "durable-attach", harness: "pi", sessionId,
  }), cloudCreate: true });
  const forward = async () => response({ agent: { ...agent, sessionId: id }, created: false });
  const first = open();
  await first.call(attach(id), true, forward);
  sql.exec("UPDATE managed_agent_creations SET created_at=0");
  const restored = open();
  const conflict = await restored.call(attach(), true, forward);
  assert.equal(data(conflict).error?.code, "idempotencyConflict");
  assert.equal(data(await restored.call(attach(id), true, forward)).agent.id, id);
});
