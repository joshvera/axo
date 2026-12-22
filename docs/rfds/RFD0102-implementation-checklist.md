# RFD0102 Implementation Checklist — Rex-Owned Sessions (Model 2)

Tracks the phased implementation of [RFD0102](RFD0102-rex-owned-sessions.md).

## Grounded codebase notes

- **Current Unix PTY ownership:** `crates/axo-server/src/session.rs`, `session/panes.rs`, `session/pi.rs`, `crates/axo-pty`, and `crates/axo-vt` own all Unix PTYs, `AXO_LIFELINE_FD`, and `WriterLock`s. Windows (`crates/axo-server/src/windows.rs`) is already isolated on stdio/app-server and does not depend on `axo-pty` or `axo-vt`.
- **Current Rex integration:** Lives in Swift inside `apple/AxoMac/Sources/AxoMac/App/` (`RexLayoutSync.swift`, `TerminalFocus.swift`, `TerminalLauncher.swift`), using `UserDefaults` for placement and `KERN_PROCARGS2` `sysctl` scraping for `(axoSessionID, rexBlockID)` discovery.
- **Current Claude hooks:** `crates/axo-agent/src/claude/hooks.rs` binds an ephemeral loopback port (`127.0.0.1:0`) per launch and replies `200 OK` immediately (non-blocking). Moving to `axod hook claude` over `axod`'s stable Unix socket makes hooks survive `axod` restarts and enables blocking `PermissionRequest`/`PreToolUse` decisions.
- **Current caller identity:** `crates/axo-server/src/callers.rs` walks `ppid` to `axod`-owned pane PIDs and `AgentServers`. Under Model 2, `callers.rs` walks `ppid` to live Rex block root PIDs verified via `rex block inspect`.
- **Store schema:** `crates/axo-store/src/schema.rs` is at `SCHEMA_VERSION = 11` (`agent_owners`, `submissions`, `session_metadata`, `session_idempotency`). Model 2 advances it to `SCHEMA_VERSION = 12`.

## Prerequisite PRs (on `joshvera/axo`)

- **PR 1:** Upstream sync to `55453af8`.
- **PR 2:** AGY protocol/clients/MCP routing.
- **Reusable AGY terminal modules (`backup/agy-native-terminal`, commit `ae446dc3`):** Reuse `crates/axo-agent/src/antigravity/terminal/{transcript.rs,hooks.rs,approval.rs,link.rs}` directly for the Model 2 AGY read path, hook lifecycle, and overlapping-confirmation attention state machine, swapping the `OwnedFd` PTY target for Rex-owned blocks (`axo-rex`).

## Recorded decisions

1. **Rex-native baseline:** All four Unix harnesses (`claude-code`, `agy`, `pi`, `codex`) run directly in Rex blocks with no `axo attach` wrapper and no `axod`-owned sidecar servers (`codex app-server` and `opencode serve` are retired on Unix).
2. **Self-reconnecting enhancers only:** `pi-axo` may continue connecting out to `axod`'s stable socket for steer/followUp/model-picker/in-TUI elicitations; `agy` may use `ConversationService` when available; neither owns process lifecycle.
3. **Stable command hooks:** `axod hook <claude|agy|codex>` connects to `axod`'s stable Unix socket. On `axod` restart or disconnect during a blocking approval, it exits `0` with empty stdout so the harness falls back immediately to its local TUI prompt.
4. **Kernel-enforced caller identity (RFD0073):** `REX_BLOCK` and `AXO_SESSION_ID` env vars are lookup hints only; `axod` verifies the peer's kernel `ppid` ancestry against the live Rex block root PID.
5. **Clean Unix cutover:** Retire `axo-pty`, `axo-vt`, `axo attach`, `AXO_LIFELINE_FD`, `RexLayoutSync`, and `TerminalFocus` scraping outright on Unix once all phases pass acceptance.
6. **Hook installation UX:** Install global hook entries (`~/.claude/settings.json`, `~/.gemini/config/hooks.json`, `~/.codex/config.toml`) during install/onboarding, and expose per-harness enable/disable toggles in `Axo.app` Settings.
7. **Archive closes Rex block:** Archiving an `Attached` Session closes its live Rex block (`rex block close`) in addition to unbinding and archiving the Session record.

## Target architecture

```text
crates/axo-store                         Schema v12: rex_block_id, rex_session_id,
                                         rex_session_label, rex_window_id; unique indexes
crates/axo-protocol                      AgentKind::Agy; AttachmentState; axo.session.open/focus,
                                         axo.hook.event, axo.session.adopt RPCs
crates/axo-rex (or server/src/rex/)      Rex CLI client: events --json stream, block inspect,
                                         window new, focus, rename, send, send-key, reconcile
crates/axo-agent                         Harness adapters without PTY/lifeline: command builders,
                                         transcript/API tailers, state machines, hook parsers
crates/axo-server                        Model 2 Session task (Attached/Detached), Rex-PID
                                         callers.rs, blocking hook -> elicitation bridge
crates/axod                              `axod hook <claude|agy|codex>` fast-path subcommand
crates/axo-cli                           Thin launcher/focus/adopt CLI (retires `axo attach`)
apple/AxoMac                             Thin menu bar companion (retires RexLayoutSync +
                                         TerminalFocus KERN_PROCARGS2 scraping)
```

## Invariants preserved in every phase

- Restarting, crashing, or upgrading `axod` never kills any Rex tab or running harness process.
- At most one open Session is bound to any live `rex_block_id`, and concurrent hooks never create duplicate Sessions for the same `(agent, agent_conversation)`.
- `axod` never sends `rex send` input to a busy, detached, or untrusted-folder block.
- Only `Principal::Person` (RFD0077) can answer blocking approval elicitations; `axod` disconnect/restart fails safe to the harness's local TUI prompt, never auto-approves.
- A local process cannot impersonate a Session via forged `AXO_SESSION_ID` / `REX_BLOCK` env vars (RFD0073 preserved via Rex block root PID ancestry).
- Closing a Rex tab or rebooting transitions `Attached` → `Detached` without losing history; reopening resumes the same `agent_conversation`.

---

## Phase 0: Prerequisite verification & formal model

- [x] Verify `rex block inspect --json` / `rex block call process` output for live block root PID (`child.pid`, `child.name`, `child.cwd`, `foreground.pid`, `last_exit`).
- [x] Verify `agy` CLI resume invocation (`--resume <conversationId>`) and `hooks.json` payload shape (`SessionStart`, `PreInvocation`, `PreToolUse`, `PostToolUse`, `Stop`) against installed `agy`.
- [x] Verify installed `codex` CLI `notify` / hook payload (`thread-id`, `cwd`) and `codex resume <thread_id>` behavior.
- [x] Write Spock model `specs/sessions/rex-owned-sessions.spock` covering `Attached` ↔ `Detached` ↔ `Archived`, `axod` restart reconciliation, concurrent hook auto-adoption idempotency, state-gated `rex send`, and blocking-hook disconnect fail-safe (7/7 expectations matched: 1 safe model + 6 negative controls).

## Phase 1: Schema v12, protocol types, and `axod` Rex client

- [x] `crates/axo-store`: Add schema v12 migration (`rex_block_id`, `rex_session_id`, `rex_session_label`, `rex_window_id` on `sessions`, partial unique index on `rex_block_id`, unique index on open `(agent, agent_conversation)`).
- [x] `crates/axo-protocol`: Add `AgentKind::Agy`, `AttachmentState` (`Attached | Detached`), and RPC definitions for `axo.session.open`, `axo.session.adopt`, and `axo.hook.event`.
- [x] Implement `axod`'s Rex client (`crates/axo-rex` + `crates/axo-server/src/rex.rs`):
  - Supervised `rex events --json` stream with reconnect backoff and full reconciliation.
  - `session_ls`, `block_ls`, `block_inspect`, `block_process` (root PID), `window_new`, `session_new`, `focus_block`, `rename_window`, `send_text` (bracketed paste), `send_key`, `close_block`.
  - Bidirectional Rex window label ↔ Axo `displayName` sync with ping-pong suppression (ported from `RexLayoutSync.swift`).
- [x] Unit tests with a fake `rex` binary covering inspect, process PID, spawn, send, close, rename filtering, and event streaming (`crates/axo-rex`).

## Phase 2: Caller identity (RFD0073) & `axod hook`

- [x] Update `crates/axo-server/src/callers.rs` to track live `(rex_block_root_pid, started_at) -> SessionId` from Rex and resolve `session_of(core, peer)` via kernel `ppid` ancestry; verified with negative tests proving forged `REX_BLOCK` / `AXO_SESSION_ID` env vars from sibling blocks and PID reuse are rejected.
- [x] Implement `axod hook <claude|agy|codex>` subcommand (`crates/axod/src/hook.rs`):
  - Fast Unix socket client reading stdin JSON + `REX_BLOCK` hint.
  - Non-blocking path (fail-open when `axod` is down).
  - Blocking path for `PermissionRequest` / `PreToolUse` bridged to RFD0029/RFD0060 elicitations; exits `0` with empty stdout on disconnect/timeout/dismissal.
  - Automatic elicitation dismissal if the user resolves or interrupts in the local Rex TUI.
- [x] Add idempotent hook installer helpers (`crates/axo-agent/src/hooks_install.rs` + `apple/AxoMac/Sources/AxoMac/Settings/HarnessHooksSettingsSection.swift`) for `~/.claude/settings.json`, `~/.gemini/config/hooks.json`, and `~/.codex/config.toml`, with `supportsHookSubcommand` + `XCTest` guards and per-harness enable/disable toggles in `Axo.app` Settings.

## Phase 3: Model 2 Session lifecycle & harness adapters

- [x] Wire Model 2 (`Attached` / `Detached`, `rex_block_id` attachment metadata, no OS PTY or lifeline) into `crates/axo-server/src/{rex.rs,sessions.rs,ops.rs,handlers.rs,core.rs,catalog.rs}`:
  - Startup reconciliation against live Rex blocks (zero process kills).
  - Auto-adoption upsert on `SessionStart` / first hook.
  - `axo.session.open`: focus live `rex_block_id` if `Attached`, or spawn resuming Rex block in remembered `rex_session_id` if `Detached`.
  - Prompting a `Detached` Session wakes it by spawning a resuming Rex block before delivering the prompt.
  - Archiving an `Attached` Session closes its live Rex block (`rex block close`).
- [x] Ported `crates/axo-agent/src/agy/{transcript.rs,mod.rs}` from `backup/agy-native-terminal` (`ae446dc3`) (symlink-safe `openat`/`O_NOFOLLOW` `transcript_full.jsonl` reader + `AgyApprovalState` one-shot deduplication and overlapping-confirmation attention state machine) and wired into `crates/axo-server/src/rex.rs`.

## Phase 4: Thin `AxoMac`, `axo` CLI, and Web/iOS updates

- [x] **`apple/AxoMac`:**
  - Deleted `RexLayoutSync.swift`, `RexLayoutSyncTests.swift`, `TerminalFocus.swift`, and `TerminalFocusTests.swift` (`KERN_PROCARGS2` scraping removed).
  - Routed `SessionsModel.openInTerminal` through `axod` (`axo.session.open`) + `Rex.app` activation.
  - Added per-harness `HarnessHooksSettingsSection` in Settings and updated `QuickOpen.swift` (`Detached` badge, `axo open`).
- [x] **`crates/axo-cli`:**
  - Removed `axo-pty`, `axo-ipc`, `rusqlite`, `picker.rs`, and raw-mode PTY attach proxy; added `axo open`, `axo adopt`, and Rex-native `axo`/`axo attach`/`axo resume`/`axo session import`.
- [x] **Web (`packages/axo-api`, `packages/axo-web-app`) & iOS (`apple/AxoProtocol`):**
  - Added `agy` and `attachment: "attached" | "detached"` to schemas, `RemoteModels.swift`, `CodingAgent.swift`, and `workbench.ts`/`brand-icon.tsx`.

## Phase 5: Live E2E verification & final legacy cleanup

- [x] Live E2E integration test (`crates/axod/tests/rex_model2_e2e.rs`) driving the real `axod` binary + `axod hook claude` subprocess:
  - `SIGKILL` + restart of `axod` mid-turn leaves the running agent alive and reconnects hooks automatically.
  - `SIGKILL` of `axod` during a pending blocking `PermissionRequest` makes `axod hook claude` exit `0` with empty stdout (fail-safe to local TUI prompt, zero hang).
  - Forged `REX_BLOCK` from a sibling process is rejected with `-32099` (`NOT_THAT_SESSION`).
  - Archiving an `Attached` Session closes its live Rex block (`rex block close`) and removes it from open Sessions.
- [ ] Final workspace deletion of legacy `crates/axo-pty` and `crates/axo-vt` crates and legacy `axo-server` scenario tests (coordinate after PR 1 upstream sync to `55453af8` and PR 2 AGY protocol/clients/MCP routing land on `joshvera/axo`).
