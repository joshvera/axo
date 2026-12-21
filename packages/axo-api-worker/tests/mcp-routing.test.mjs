import assert from "node:assert/strict";
import { test } from "node:test";
import { EXTENSION_ID } from "../../../mcp/managed-agents/schema/draft/schema.ts";
import { newSessionToken, formatSessionToken } from "../src/auth/session.ts";
import { callAccountTool, serveAccountManagedAgentsMcp, serveHostManagedAgentsMcp } from "../src/mcp/account-tools.ts";

const accountId = "00000000-0000-4000-8000-000000000001";
const projectId = "00000000-0000-4000-8000-000000000002";

function fleet({ alpha = ["pi"], beta = ["agy"], rejectCreate = false, cloud = false } = {}) {
  const hosts = [
    { label: "alpha", hostKind: cloud ? "cloud" : "mac", hostId: "00000000-0000-4000-8000-000000000003" },
    { label: "beta", hostId: "00000000-0000-4000-8000-000000000004" },
  ];
  const creates = [];
  const manager = {
    verifySession: async () => ({ digest: "test" }),
    clientHosts: async () => hosts,
    projectRequest: async () => ({ result: { revision: 1, projects: [{ id: projectId, sessionModel: { agent: "agy" } }] } }),
  };
  const exports = {
    AxoAccountManager: { getByName: () => manager },
    AxoHostDO: { getByName(name) {
      const host = hosts.find(h => name === accountId + ":" + h.hostId);
      assert.ok(host);
      const catalog = host.label === "alpha" ? alpha : beta;
      return { async presence() { return { online: catalog !== "offline" }; }, async mcpCall({ frame }) {
        const first = host.label === "alpha";
        if (frame.method === "server/discover" || frame.method === "initialize") {
          if (catalog === "failed") return { error: { code: -32005, message: "Unavailable" } };
          const extension = catalog === "broken-extension" ? null : catalog === "legacy" || catalog === "absent" ? {} : {
            harnesses: catalog?.map(item => typeof item === "string" ? { id: item, deliveries: ["turn"] } : item) ?? null,
          };
          const capabilities = catalog === "absent" ? {} : {
            extensions: { [EXTENSION_ID]: {} },
            [first ? "extensions" : "experimental"]: { [EXTENSION_ID]: extension },
          };
          return { result: { response: { result: { capabilities } } } };
        }
        if (frame.params.name === "agents_create") creates.push([host.label, frame.params.arguments.harness]);
        if (rejectCreate) return { error: { code: -32005, message: "Lost response" } };
        return { result: { response: { result: { structuredContent: { created: true, agent: { id: "child" } } } } } };
      } };
    } },
  };
  const create = args => callAccountTool({ accountId, clientId: "test-client", sessionDigest: "test",
    name: "agents_create", args: { idempotencyKey: "create-child", ...args }, env: {}, exports, ctx: { exports } });
  const discover = async (method, host) => {
    const request = new Request("https://test.invalid/mcp", {
      method: "POST",
      headers: { Authorization: "Bearer " + formatSessionToken(newSessionToken(accountId)) },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method }),
    });
    const env = { OAUTH_CLIENT_ID: "test", SESSION_SECRET: "x".repeat(32) };
    const response = host
      ? await serveHostManagedAgentsMcp(request, env, exports, { exports }, host)
      : await serveAccountManagedAgentsMcp(request, env, exports, { exports });
    assert.equal(response.status, 200);
    const { result } = await response.json();
    if (!host && method === "server/discover") {
      assert.equal(result.capabilities.experimental, undefined);
    } else if (!host) {
      assert.deepEqual(result.capabilities.experimental, result.capabilities.extensions);
    }
    return result.capabilities.extensions[EXTENSION_ID].harnesses;
  };
  return { creates, create, discover };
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

test("creation without a harness or project default never reaches a host", async () => {
  const { create, creates } = fleet();
  const result = await create({});
  assert.deepEqual(creates, []);
  assert.equal(result.structuredContent.error.code, "invalidArgument");
});
for (const catalog of ["failed", "offline", [], null, "broken-extension", [{ id: "pi" }]]) {
  test(`fleet discovery never invents harnesses for ${JSON.stringify(catalog)} hosts`, async () => {
    const { discover, create, creates } = fleet({ alpha: catalog, beta: catalog });
    for (const method of ["initialize", "server/discover"]) assert.deepEqual(await discover(method), []);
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
    assert.deepEqual(await offline.discover(method, "alpha"), []);
    assert.deepEqual(await cloud.discover(method, "alpha"), [{ id: "pi", deliveries: ["turn"] }]);
  }
});

test("fleet keeps the selected host’s deliveries and model limits for duplicate harnesses", async () => {
  const selected = { id: "agy", deliveries: ["followUp", "turn"], models: ["neon"], instructions: false };
  const { create, creates, discover } = fleet({ alpha: [selected], beta: ["agy"] });
  assert.deepEqual(await discover("server/discover"), [selected]);
  await create({ harness: "agy" });
  assert.deepEqual(creates, [["alpha", "agy"]]);
});
