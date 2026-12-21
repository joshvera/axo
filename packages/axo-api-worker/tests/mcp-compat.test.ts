import assert from "node:assert/strict";
import { test } from "node:test";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StreamableHTTPClientTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js";
import { InitializeResultSchema, ListToolsResultSchema } from "@modelcontextprotocol/sdk/types.js";
import { harness, signInNative } from "./harness";

test("server/discover negotiates protocol version from header, echoes MCP-Protocol-Version, and avoids duplicating experimental", async (t) => {
  const h = await harness();
  t.after(() => h.close());
  const native = await signInNative(h, "mcp-discover");

  for (const params of [{}, undefined]) {
    const response = await fetch(new URL("mcp", h.url), {
      method: "POST",
      headers: {
        ...native.headers,
        "Content-Type": "application/json",
        Accept: "application/json, text/event-stream",
        "MCP-Protocol-Version": "2026-07-28",
      },
      body: JSON.stringify({
        jsonrpc: "2.0",
        id: 1,
        method: "server/discover",
        ...(params !== undefined ? { params } : {}),
      }),
    });
    assert.equal(response.status, 200);
    assert.equal(response.headers.get("mcp-protocol-version"), "2026-07-28");
    const payload = (await response.json()) as { result?: Record<string, unknown>; error?: unknown };
    assert.equal(payload.error, undefined);
    assert.ok(payload.result);
    assert.equal(InitializeResultSchema.safeParse(payload.result).success, true);
    const caps = payload.result.capabilities as Record<string, unknown>;
    assert.ok(caps.extensions && typeof caps.extensions === "object");
    assert.equal(caps.experimental, undefined, "server/discover should not duplicate extensions into experimental");
  }
});

test("initialize preserves 2025-06-18 backward compatibility with experimental capabilities", async (t) => {
  const h = await harness();
  t.after(() => h.close());
  const native = await signInNative(h, "mcp-init-legacy");

  const response = await fetch(new URL("mcp", h.url), {
    method: "POST",
    headers: {
      ...native.headers,
      "Content-Type": "application/json",
      Accept: "application/json, text/event-stream",
    },
    body: JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "initialize",
      params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "legacy", version: "1" } },
    }),
  });
  assert.equal(response.status, 200);
  assert.equal(response.headers.get("mcp-protocol-version"), "2025-06-18");
  const payload = (await response.json()) as { result?: { protocolVersion: string; capabilities: Record<string, unknown> } };
  assert.equal(payload.result?.protocolVersion, "2025-06-18");
  assert.ok(payload.result?.capabilities.experimental);
  assert.ok(payload.result?.capabilities.extensions);
});

test("tools/list passes MCP SDK schema and emits no top-level inputSchema combinators", async (t) => {
  const h = await harness();
  t.after(() => h.close());
  const native = await signInNative(h, "mcp-tools");

  for (const path of ["mcp", "mcp/managed-agents"]) {
    const response = await fetch(new URL(path, h.url), {
      method: "POST",
      headers: {
        ...native.headers,
        "Content-Type": "application/json",
        Accept: "application/json, text/event-stream",
        "MCP-Protocol-Version": "2026-07-28",
      },
      body: JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/list", params: {} }),
    });
    assert.equal(response.status, 200);
    assert.equal(response.headers.get("mcp-protocol-version"), "2026-07-28");
    const payload = (await response.json()) as { result?: { tools: Array<{ name: string; inputSchema: Record<string, unknown> }> } };
    assert.equal(ListToolsResultSchema.safeParse(payload.result).success, true);
    const tools = payload.result?.tools ?? [];
    assert.ok(tools.length > 0);
    for (const tool of tools) {
      assert.equal(tool.inputSchema.type, "object", `${tool.name} inputSchema.type`);
      assert.equal(tool.inputSchema.anyOf, undefined, `${tool.name} must not have top-level anyOf`);
      assert.equal(tool.inputSchema.oneOf, undefined, `${tool.name} must not have top-level oneOf`);
      assert.equal(tool.inputSchema.allOf, undefined, `${tool.name} must not have top-level allOf`);
    }
  }
});

test("@modelcontextprotocol/sdk Client connects via StreamableHTTP (2025-11-25) and lists tools", async (t) => {
  const h = await harness();
  t.after(() => h.close());
  const native = await signInNative(h, "mcp-sdk-e2e");

  const transport = new StreamableHTTPClientTransport(new URL("mcp", h.url), {
    requestInit: { headers: native.headers },
  });
  const client = new Client({ name: "mcp-compat-test", version: "1.0.0" });
  t.after(() => client.close().catch(() => {}));

  await client.connect(transport);
  const { tools } = await client.listTools();
  assert.ok(tools.length > 0, "expected Axo tools from tools/list");
  assert.ok(tools.some((tool) => tool.name === "agents_create"));
});

test("initialize falls back to 2025-11-25 for unknown versions while preserving explicit 2026-07-28", async (t) => {
  const h = await harness();
  t.after(() => h.close());
  const native = await signInNative(h, "mcp-fallback");

  const unknownResp = await fetch(new URL("mcp", h.url), {
    method: "POST",
    headers: { ...native.headers, "Content-Type": "application/json", Accept: "application/json, text/event-stream" },
    body: JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "initialize",
      params: { protocolVersion: "2099-01-01", capabilities: {}, clientInfo: { name: "future", version: "1" } },
    }),
  });
  assert.equal(unknownResp.status, 200);
  assert.equal(unknownResp.headers.get("mcp-protocol-version"), "2025-11-25");
  const unknownBody = (await unknownResp.json()) as { result?: { protocolVersion: string } };
  assert.equal(unknownBody.result?.protocolVersion, "2025-11-25");

  const explicit2026 = await fetch(new URL("mcp", h.url), {
    method: "POST",
    headers: { ...native.headers, "Content-Type": "application/json", Accept: "application/json, text/event-stream" },
    body: JSON.stringify({
      jsonrpc: "2.0",
      id: 2,
      method: "initialize",
      params: { protocolVersion: "2026-07-28", capabilities: {}, clientInfo: { name: "v2026", version: "1" } },
    }),
  });
  assert.equal(explicit2026.status, 200);
  assert.equal(explicit2026.headers.get("mcp-protocol-version"), "2026-07-28");
  const body2026 = (await explicit2026.json()) as { result?: { protocolVersion: string } };
  assert.equal(body2026.result?.protocolVersion, "2026-07-28");
});
