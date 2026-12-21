import assert from "node:assert/strict";
import { test } from "node:test";
import { EXTENSION_ID } from "../../../mcp/managed-agents/schema/draft/schema.ts";
import { callAccountTool } from "../src/mcp/account-tools.ts";

const accountId = "00000000-0000-4000-8000-000000000001";
const projectId = "00000000-0000-4000-8000-000000000002";

function fleet({ alpha = ["pi"], beta = ["agy"] } = {}) {
  const hosts = [
    { label: "alpha", hostId: "00000000-0000-4000-8000-000000000003" },
    { label: "beta", hostId: "00000000-0000-4000-8000-000000000004" },
  ];
  const creates = [];
  const manager = {
    clientHosts: async () => hosts,
    projectRequest: async () => ({ result: { revision: 1, projects: [{ id: projectId, sessionModel: { agent: "agy" } }] } }),
  };
  const exports = {
    AxoAccountManager: { getByName: () => manager },
    AxoHostDO: { getByName(name) {
      const host = hosts.find(h => name === accountId + ":" + h.hostId);
      assert.ok(host);
      return { async mcpCall({ frame }) {
        const first = host.label === "alpha";
        if (frame.method === "server/discover") {
          const catalog = first ? alpha : beta;
          if (catalog === "failed") return { error: { code: -32005, message: "Unavailable" } };
          const extension = catalog === "legacy" || catalog === "absent" ? {} : {
            harnesses: catalog?.map(id => ({ id, deliveries: ["turn"] })) ?? null,
          };
          const capabilities = catalog === "absent" ? {} : {
            extensions: { [EXTENSION_ID]: {} },
            [first ? "extensions" : "experimental"]: { [EXTENSION_ID]: extension },
          };
          return { result: { response: { result: { capabilities } } } };
        }
        if (frame.params.name === "agents_create") creates.push([host.label, frame.params.arguments.harness]);
        return { result: { response: { result: { structuredContent: { created: true, agent: { id: "child" } } } } } };
      } };
    } },
  };
  const create = args => callAccountTool({ accountId, clientId: "test-client", sessionDigest: "test",
    name: "agents_create", args: { idempotencyKey: "create-child", ...args }, env: {}, exports, ctx: { exports } });
  return { creates, create };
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
