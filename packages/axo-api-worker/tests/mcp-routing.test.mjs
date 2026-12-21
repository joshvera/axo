import assert from "node:assert/strict";
import { test } from "node:test";
import { EXTENSION_ID, ExtensionSettingsSchema } from "../../../mcp/managed-agents/schema/draft/schema.ts";
import { cloudHostId } from "../src/cloud-host.ts";
import { ManagedAgentMetadata } from "../src/mcp/agent-metadata.ts";
import { sqlStorage } from "./sql-storage.ts";
import { cloudMcpCall } from "../src/cloud-agent/mcp.ts";
import { cloudRuntimeFixture } from "./cloud-runtime-fixture.ts";
import { newSessionToken, formatSessionToken } from "../src/auth/session.ts";
import { callAccountTool, serveAccountManagedAgentsMcp, serveHostManagedAgentsMcp } from "../src/mcp/account-tools.ts";

const accountId = "00000000-0000-4000-8000-000000000001";
const projectId = "00000000-0000-4000-8000-000000000002";

const directory = accountId + ":" + await cloudHostId(accountId);

function fleet({ placementSql = sqlStorage(), alpha = ["pi"], beta = ["agy"], rejectCreate = false, cloud = false, saved = true, native = true, sessionModel = { agent: "agy" }, createResult } = {}) {
  const registry = new ManagedAgentMetadata(placementSql, () => [], () => {});
  const hosts = [
    { label: "alpha", hostKind: cloud ? "cloud" : "mac", hostId: "00000000-0000-4000-8000-000000000003" },
    { label: "beta", hostId: "00000000-0000-4000-8000-000000000004" },
  ];
  const cloudFixture = cloud ? cloudRuntimeFixture() : undefined;
  const cloudRuntime = cloudFixture?.runtime;
  if (cloud) ManagedAgentMetadata.migrate(placementSql);
  const creates = [];
  const writes = [];
  const requests = [];
  const manager = {
    verifySession: async () => ({ digest: "test" }),
    clientHosts: async () => hosts,
    projectRequest: async () => ({ result: { revision: 1, projects: [{ id: projectId, sessionModel }] } }),
  };
  const exports = {
    AxoAccountManager: { getByName: () => manager },
    AxoHostDO: { getByName(name) {
      if (name === directory) return {
        mcpCall: input => registry.call(input, true, () => { throw new Error("Placement cannot reach a daemon"); }),
      };
      const host = hosts.find(h => name === accountId + ":" + h.hostId);
      assert.ok(host);
      const catalog = host.label === "alpha" ? alpha : beta;
      return { async command(method, params) {
        writes.push([method, params]);
        return { result: { saved } };
      }, async presence() { return { online: catalog !== "offline" }; }, async mcpCall(input) {
        const { frame } = input;
        if (host.hostKind === "cloud") return registry.call(input, true, request => cloudMcpCall(cloudRuntime, request.frame));
        const first = host.label === "alpha";
        if (frame.method === "server/discover" || frame.method === "initialize") {
          if (catalog === "failed") return { error: { code: -32005, message: "Unavailable" } };
          const extension = catalog === "broken-extension" ? null : catalog === "legacy" || catalog === "absent" ? {} : {
            isolation: first ? "workspace" : "none",
            delete: first ? ["archive", "erase"] : ["archive"],
            history: ["messages"],
            harnesses: Array.isArray(catalog) ? catalog.map(item => typeof item === "string" ? { id: item, deliveries: ["turn"] } : item) : null,
          };
          const capabilities = catalog === "no-installed" ? {
            experimental: { "dev.joshvera.axo/no-installed-agents": {} },
          } : catalog === "absent" ? {} : {
            extensions: { [EXTENSION_ID]: {} },
            [first ? "extensions" : "experimental"]: { [EXTENSION_ID]: extension },
          };
          return { result: { response: { result: { capabilities } } } };
        }
        if (frame.method === "tools/list") {
          const properties = native ? { model: { type: "string" }, thinkingLevel: { type: "string" } } : {};
          return { result: { response: { result: { tools: [{ name: "agents_create", inputSchema: { properties } }] } } } };
        }
        if (frame.params.name === "sessions_create") {
          return { result: { response: { result: { structuredContent: { created: true, session: { id: "log" } } } } } };
        }
        if (frame.params.name === "agents_create") {
          creates.push([host.label, frame.params.arguments.harness]);
          requests.push(frame.params.arguments);
          if (createResult) return { result: { response: { result: createResult } } };
        }
        if (rejectCreate) return { error: { code: -32005, message: "Lost response" } };
        return { result: { response: { result: { structuredContent: { created: true, agent: { id: "child" } } } } } };
      } };
    } },
  };
  const create = (args, clientId = "test-client") => callAccountTool({ accountId, clientId, sessionDigest: "test",
    name: "agents_create", args: { idempotencyKey: "create-child", ...args }, env: {}, exports, ctx: { exports } });
  const rpc = async (method, host, params) => {
    const request = new Request("https://test.invalid/mcp", {
      method: "POST",
      headers: { Authorization: "Bearer " + formatSessionToken(newSessionToken(accountId)) },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
    });
    const env = { OAUTH_CLIENT_ID: "test", SESSION_SECRET: "x".repeat(32) };
    const response = host
      ? await serveHostManagedAgentsMcp(request, env, exports, { exports }, host)
      : await serveAccountManagedAgentsMcp(request, env, exports, { exports });
    assert.equal(response.status, 200);
    const { result } = await response.json();
    return result;
  };
  const settings = async (method, host) => {
    const result = await rpc(method, host);
    if (!host && method === "server/discover") {
      assert.equal(result.capabilities.experimental, undefined);
    } else if (!host) {
      assert.deepEqual(result.capabilities.experimental, result.capabilities.extensions);
    }
    const managed = result.capabilities.extensions?.[EXTENSION_ID];
    if (managed === undefined) {
      assert.equal(result.capabilities.experimental?.[EXTENSION_ID], undefined);
      assert.ok(result.capabilities.tools);
      return undefined;
    }
    assert.ok(managed.harnesses.length > 0, "managed-agents requires a nonempty catalog");
    ExtensionSettingsSchema.parse(managed);
    return managed;
  };
  const discover = async (method, host) => (await settings(method, host))?.harnesses;
  const createSession = () => callAccountTool({ accountId, clientId: "test-client", sessionDigest: "test",
    name: "sessions_create", args: { idempotencyKey: "create-log" }, env: {}, exports, ctx: { exports } });
  return { cloudFixture, cloudRuntime, rpc, requests, writes, creates, create, createSession, discover, settings };
}

test("automatic creation selects a host advertising the requested or inherited harness", async () => {
  for (const args of [{ harness: "agy" }, { projectId }, { harness: "agy", workspace: "/tmp" }]) {
    const { create, creates } = fleet();
    await create(args);
    assert.deepEqual(creates, [["beta", "agy"]]);
  }
});

test("an explicit workspace stays on its host and an explicit harness overrides project defaults", async () => {
  for (const args of [{ harness: "agy", workspace: "file://alpha/tmp" }, { projectId, harness: "pi" }]) {
    const { create, creates } = fleet();
    await create(args);
    assert.deepEqual(creates, [["alpha", args.harness]]);
  }
});

test("an unadvertised harness does not dispatch a create", async () => {
  const { create, creates } = fleet();
  const result = await create({ harness: "codex" });
  assert.deepEqual(creates, []);
  assert.equal(result.structuredContent.error.code, "agentUnavailable");
});

test("legacy discovery without a harness catalog cannot authorize automatic agy creation", async () => {
  const { create, creates } = fleet({ alpha: "absent", beta: "legacy" });
  const result = await create({ harness: "agy" });
  assert.deepEqual(creates, []);
  assert.equal(result.structuredContent.error.code, "agentUnavailable");
});

test("successful discovery without a catalog preserves the four legacy harnesses", async () => {
  for (const harness of ["pi", "codex", "opencode", "claude-code"]) {
    for (const beta of ["absent", "legacy"]) {
      const { create, creates } = fleet({ alpha: [], beta });
      await create({ harness });
      assert.deepEqual(creates, [["beta", harness]]);
    }
  }
});

test("an advertised match takes precedence over a legacy fallback", async () => {
  const { create, creates } = fleet({ alpha: "legacy", beta: ["codex"] });
  await create({ harness: "codex" });
  assert.deepEqual(creates, [["beta", "codex"]]);
});

test("failed discovery and malformed catalogs do not enable legacy fallback", async () => {
  const { create, creates } = fleet({ alpha: "failed", beta: null });
  const result = await create({ harness: "pi" });
  assert.deepEqual(creates, []);
  assert.equal(result.structuredContent.error.code, "agentUnavailable");
});

test("default creation never falls back to an incompatible host", async () => {
  const { create, creates } = fleet();
  const result = await create({});
  assert.deepEqual(creates, []);
  assert.equal(result.structuredContent.error.code, "agentUnavailable");
});
for (const catalog of ["no-installed", "failed", "offline", [], null, "broken-extension", [{ id: "pi" }]]) {
  test(`fleet discovery never invents harnesses for ${JSON.stringify(catalog)} hosts`, async () => {
    const { discover, create, creates } = fleet({ alpha: catalog, beta: catalog });
    for (const method of ["initialize", "server/discover"]) assert.equal(await discover(method), undefined);
    const result = await create({ harness: "pi" });
    assert.deepEqual(creates, []);
    assert.equal(result.structuredContent.error.code, "agentUnavailable");
  });
}

test("fleet advertises the union of installed harnesses and routes each to its host", async () => {
  const alpha = ["pi", "opencode"];
  const beta = ["codex", "claude-code", "agy"];
  const { discover } = fleet({ alpha, beta });
  const expected = [...alpha, ...beta].map(id => ({ id, deliveries: ["turn"] }));
  for (const method of ["initialize", "server/discover"]) assert.deepEqual(await discover(method), expected);
  for (const { id } of expected) {
    const { create, creates } = fleet({ alpha, beta });
    await create({ harness: id });
    assert.deepEqual(creates, [[alpha.includes(id) ? "alpha" : "beta", id]]);
  }
});

test("one failed probe preserves a healthy host and a lost create never reroutes", async () => {
  const { discover, create, creates } = fleet({ alpha: "failed", beta: ["agy"] });
  assert.deepEqual(await discover("initialize"), [{ id: "agy", deliveries: ["turn"] }]);
  await create({ projectId });
  assert.deepEqual(creates, [["beta", "agy"]]);
  const lost = fleet({ alpha: ["agy"], beta: ["agy"], rejectCreate: true });
  await lost.create({ harness: "agy" });
  assert.deepEqual(lost.creates, [["alpha", "agy"]]);
});

test("per-host discovery reports no offline harnesses and the cloud host’s actual catalog", async () => {
  const offline = fleet({ alpha: "offline" });
  const cloud = fleet({ cloud: true });
  for (const method of ["initialize", "server/discover"]) {
    assert.equal(await offline.discover(method, "alpha"), undefined);
    const managed = await cloud.settings(method, "alpha");
    assert.equal(managed.isolation, "none");
    assert.deepEqual(managed.delete, ["archive"]);
    assert.deepEqual(managed.history, ["messages", "tools"]);
    assert.deepEqual(managed.harnesses, [
      { id: "pi", deliveries: ["turn", "steer", "followUp", "interrupt"], instructions: true },
    ]);
  }
});

test("fleet keeps the selected host’s deliveries and model limits for duplicate harnesses", async () => {
  const selected = { id: "agy", deliveries: ["followUp", "turn"], models: ["neon"], instructions: false };
  const { create, creates, discover } = fleet({ alpha: [selected], beta: ["agy"] });
  assert.deepEqual(await discover("server/discover"), [selected]);
  await create({ harness: "agy" });
  assert.deepEqual(creates, [["alpha", "agy"]]);
});

test("a fleet only promises isolation and deletion common to both hosts", async () => {
  const { settings } = fleet();
  for (const method of ["initialize", "server/discover"]) {
    const managed = await settings(method);
    assert.equal(managed.isolation, "none");
    assert.deepEqual(managed.delete, ["archive"]);
  }
});

test("an online host without installed agents can store a log but cannot run an agent", async () => {
  const { createSession, create, creates } = fleet({ alpha: "offline", beta: "no-installed" });
  const log = await createSession();
  assert.equal(log.structuredContent.session?.id, "beta:log", JSON.stringify(log));
  const agent = await create({ harness: "pi" });
  assert.equal(agent.structuredContent.error.code, "agentUnavailable");
  assert.deepEqual(creates, []);
});

test("log-only creation fails when every host is offline", async () => {
  const { createSession } = fleet({ alpha: "offline", beta: "offline" });
  assert.equal((await createSession()).isError, true);
});

test("a cloud-only fleet advertises and routes its installed Pi harness", async () => {
  const { discover, create } = fleet({ cloud: true, beta: "offline" });
  const harnesses = await discover("server/discover");
  assert.deepEqual(harnesses.map(harness => harness.id), ["pi"]);
  const result = await create({ harness: "pi", model: "automodel" });
  assert.match(result.structuredContent.agent.id, /^alpha:/);
  const replay = await create({ harness: "pi", model: "automodel" });
  assert.equal(replay.structuredContent.created, false);
});

test("new workers route by Codex default and confirm settings without a project", async () => {
  for (const [args, id, thinkingLevel] of [
    [{}, "gpt-6.3-astra", "medium"],
    [{ model: "custom" }, "custom", "medium"],
    [{ harness: "codex", effort: "low" }, "gpt-6.3-astra", "low"],
    [{ model: "codex/custom", thinkingLevel: "high" }, "custom", "high"],
  ]) {
    const { create, creates, requests, writes } = fleet({ beta: ["codex"] });
    const result = await create(args);
    assert.deepEqual(creates, [["beta", "codex"]]);
    assert.ok(!result.isError, JSON.stringify(result));
    assert.deepEqual(requests, [{ idempotencyKey: "create-child", harness: "codex", model: `codex/${id}`, thinkingLevel }]);
    assert.deepEqual(writes, []);
  }
});

test("reject invalid settings before allocating a worker", async () => {
  for (const args of [{ effort: "loud" }, { model: "codex/" }, { harness: "agy", model: "codex/custom" }, { harness: "agy", effort: "high" },
    { effort: "high", thinkingLevel: "low" }]) {
    const { create, creates } = fleet({ alpha: ["codex"] });
    assert.equal((await create(args)).isError, true);
    assert.deepEqual(creates, []);
  }
});

for (const cloud of [false, true]) {
  test(`${cloud ? "cloud" : "legacy"} creation rejects unsupported settings before allocation, even on retry`, async () => {
    const { create, creates, writes, cloudRuntime } = fleet({ native: false, cloud, saved: false });
    for (const effort of ["low", "low", "high"]) {
      const result = await create({ harness: "pi", effort });
      assert.equal(result.structuredContent.error?.code, "unsupported", JSON.stringify(result));
    }
    assert.deepEqual(creates, []);
    assert.deepEqual(writes, []);
    assert.equal(cloudRuntime?.creation("create-child"), undefined);
  });
}

test("a Pi override applies only caller settings, including a model ID containing slashes", async () => {
  const { create, requests, writes } = fleet();
  const result = await create({ harness: "pi", model: "local/team/custom" });
  assert.ok(!result.isError);
  assert.deepEqual(requests, [{ idempotencyKey: "create-child", harness: "pi", model: "local/team/custom" }]);
  assert.deepEqual(writes, []);
});

test("pinned AGY creation sends Helium and medium to native create exactly once", async () => {
  const { rpc, creates, requests, writes } = fleet({ native: true, alpha: ["agy"] });
  const args = { idempotencyKey: "helium-worker", harness: "agy", model: "antigravity/gemini-helium" };
  const result = await rpc("tools/call", "beta", {
    name: "agents_create", arguments: { ...args, effort: "medium" },
  });
  assert.ok(!result.isError, JSON.stringify(result));
  assert.deepEqual(creates, [["beta", "agy"]]);
  assert.deepEqual(requests, [{ ...args, thinkingLevel: "medium" }]);
  assert.deepEqual(writes, []);
});

test("native create forwards effective settings and propagates conflicts without retrying", async () => {
  const error = { code: "idempotencyConflict", message: "different request", retry: "never" };
  const { create, requests, writes } = fleet({ native: true, alpha: ["codex"],
    createResult: { isError: true, structuredContent: { error } } });
  const result = await create({ effort: "high" });
  assert.deepEqual(result.structuredContent.error, error);
  assert.deepEqual(requests, [{ idempotencyKey: "create-child", harness: "codex",
    model: "codex/gpt-6.3-astra", thinkingLevel: "high" }]);
  assert.deepEqual(writes, []);
});

test("project AGY replay preserves the native request without writing session settings", async () => {
  const sessionModel = { agent: "agy", model: { provider: "antigravity", id: "gemini-helium" }, thinkingLevel: "medium" };
  const { create, requests, writes } = fleet({ native: true, sessionModel,
    createResult: { structuredContent: { created: false, agent: { id: "child" } } } });
  const result = await create({ projectId, workspace: "file://beta/tmp" });
  assert.equal(result.structuredContent.created, false);
  assert.deepEqual(requests, [{ idempotencyKey: "create-child", harness: "agy", workspace: "/tmp",
    model: "antigravity/gemini-helium", thinkingLevel: "medium" }]);
  assert.deepEqual(writes, []);
});

test("an ambiguous create stays on its original host after restart and harness drift", async () => {
  const placementSql = sqlStorage();
  const first = fleet({ placementSql, alpha: ["agy"], rejectCreate: true });
  const args = { harness: "agy" };
  assert.equal((await first.create(args)).isError, true);
  assert.deepEqual(first.creates, [["alpha", "agy"]]);
  const retry = fleet({ placementSql, alpha: ["pi"] });
  await retry.create(args);
  assert.deepEqual(retry.creates, [["alpha", "agy"]]);
  const changed = await retry.create({ ...args, workspace: "file://beta/tmp" });
  assert.equal(changed.structuredContent.error.code, "idempotencyConflict");
  await retry.create(args, "different-client");
  assert.deepEqual(retry.creates, [["alpha", "agy"], ["beta", "agy"]]);
  const offline = fleet({ placementSql, alpha: "offline" });
  assert.equal((await offline.create(args)).structuredContent.error.code, "agentUnavailable");
  assert.deepEqual(offline.creates, []);
});

test("competing automatic placements never dispatch the same client key to two hosts", async () => {
  const placementSql = sqlStorage();
  const left = fleet({ placementSql, alpha: ["agy"] });
  const right = fleet({ placementSql, alpha: ["pi"] });
  const results = await Promise.all([left.create({ harness: "agy" }), right.create({ harness: "agy" })]);
  assert.ok(results.some(result => !result.isError));
  assert.equal(new Set([...left.creates, ...right.creates].map(([host]) => host)).size, 1);
});

test("cloud replay cannot report success after the original model change failed to commit", async () => {
  const { create, cloudFixture, cloudRuntime } = fleet({ cloud: true });
  cloudFixture.failAt(1);
  const args = { harness: "pi", model: "automodel" };
  assert.equal((await create(args)).isError, true);
  const id = cloudRuntime.creation("create-child");
  assert.ok(id, "the session was allocated before the model transcript write failed");
  const replay = await create(args);
  assert.equal(replay.isError, true, JSON.stringify(replay));
  assert.match(replay.structuredContent.error.message, /confirm/);
  assert.equal(cloudRuntime.creation("create-child"), id);
});

test("cloud attachment replay binds the original session and rejects new-session mode", async () => {
  const { create, cloudRuntime } = fleet({ cloud: true });
  const a = await cloudRuntime.create("A");
  const b = await cloudRuntime.create("B");
  const args = { harness: "pi", sessionId: `alpha:${a.sessionId}` };
  const first = await create(args);
  assert.equal(first.structuredContent.created, false);
  assert.equal(first.structuredContent.agent.sessionId, args.sessionId);
  const conflict = await create({ ...args, sessionId: `alpha:${b.sessionId}` });
  assert.equal(conflict.structuredContent.error?.code, "idempotencyConflict", JSON.stringify(conflict));
  const omitted = await create({ harness: "pi" });
  assert.equal(omitted.structuredContent.error?.code, "idempotencyConflict", JSON.stringify(omitted));
  assert.equal(cloudRuntime.list().length, 2);
  const retry = await create({ harness: "pi", sessionId: a.sessionId, workspace: "file://alpha" });
  assert.equal(retry.structuredContent.created, false);
  assert.equal(retry.structuredContent.agent.sessionId, args.sessionId);
});

test("a cloud creation key rejects changed model before lookup and cannot become an attachment", async () => {
  const { create, cloudRuntime } = fleet({ cloud: true });
  const args = { harness: "pi", model: "automodel" };
  const first = await create(args);
  assert.equal(first.structuredContent.created, true);
  const id = first.structuredContent.agent.sessionId;
  for (const changed of [{ model: "missing/model" }, {}, { sessionId: id }, { model: "automodel", name: "Changed" }]) {
    const conflict = await create({ harness: "pi", ...changed });
    assert.equal(conflict.structuredContent.error?.code, "idempotencyConflict", JSON.stringify(conflict));
  }
  const replay = await create(args);
  assert.equal(replay.structuredContent.created, false);
  assert.equal(replay.structuredContent.agent.sessionId, id);
  assert.equal(cloudRuntime.list().length, 1);
});
