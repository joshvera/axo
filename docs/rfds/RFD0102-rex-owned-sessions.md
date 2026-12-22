# RFD0102 - Axo: Rex-owned sessions (Model 2)

- Feature Name: `rex-owned-sessions`
- Status: Draft
- Author: leostera
- Start Date: 2026-12-22
- Document Type: Proposal
- Amends: [RFD0041](RFD0041-axod-session-tasks.md), [RFD0045](RFD0045-idle-pis-sleep.md), [RFD0072](RFD0072-more-coding-agents.md), [RFD0073](RFD0073-agents-vs-the-person-on-the-local-socket.md), [RFD0097](RFD0097-terminal-first-sessions.md), [RFD0099](RFD0099-mac-menu-bar-companion.md)
- Related: [RFD0029](RFD0029-ask-the-person.md), [RFD0060](RFD0060-global-elicitation-inbox.md), [RFD0098](RFD0098-cli-resume-and-transcript-import.md), [RFD0100](RFD0100-attach-on-this-mac-without-asking.md), [RFD0101](RFD0101-managed-agents-over-mcp.md)

## Summary

Flip Unix terminal, PTY, process, and layout durability out of `axod` and into Rex using **Model 2**. Under Model 2, an Axo Session's durable identity is the harness conversation itself (Claude Code session UUID, `agy` conversation ID, Pi transcript path, Codex thread ID), while `rex_block_id` (plus its Rex session and window) is live attachment metadata owned by `axod` and reconciled against Rex. Coding harnesses (`claude-code`, `agy`, `pi`, `codex`) run natively as direct processes in Rex blocks—retiring `axo-pty`, `axo-vt`, `axo attach`, `AXO_LIFELINE_FD` kill-on-restart, client-side `RexLayoutSync`, and `TerminalFocus` `KERN_PROCARGS2` process scraping. Restarting or upgrading `axod` never kills Rex tabs or running agents; closing a Rex tab or rebooting preserves the conversation and reopening spawns a Rex block that resumes it. Web and iOS retain two-way structured chat via transcript/API tailing on the read path and state-gated `rex send` / `rex send-key` (with optional self-reconnecting native RPC where available) on the write path. Approvals and elicitations render structured Web/iOS/Mac cards wherever a harness exposes a real blocking hook (`axod hook claude` on `PermissionRequest`/`PreToolUse`, `axod mcp` `elicitation_create`, and optionally `axod hook agy`) and otherwise fall back to attention alerts that jump straight into the live Rex block.

## Motivation

RFD0097 and RFD0099 moved rendering out of `Axo.app` and into Rex, but left process and PTY ownership inverted inside `axod`:

- **Daemon restarts kill live work.** `crates/axo-server/src/session/panes.rs` and `crates/axo-server/src/session/pi.rs` spawn every agent under `axo-pty` with `AXO_LIFELINE_FD` and an exclusive `WriterLock`. Any `axod` restart, crash, or upgrade tears down every running agent and its Rex tab—forcing `RFD0058` / `RFD0081` restart-continuation machinery to patch over an avoidable disruption.
- **Double terminal multiplexing.** Rex already provides durable PTYs, sessions, windows, splits, scrollback, and remote/local UI on macOS and Linux. Running `axo attach` inside a Rex block stacks `axo-pty` + `axo-vt` underneath Rex's own PTY, adding latency, resize races, and raw-mode cleanup complexity (`crates/axo-cli/src/interactive.rs`).
- **Inverted ownership forces brittle client-side hacks.** Because `axod` does not know about Rex blocks, `apple/AxoMac/Sources/AxoMac/App/TerminalFocus.swift` scrapes `KERN_PROCARGS2` via `sysctl` across every same-user process looking for `REX_BLOCK`, `AXO_SESSION_ID`, `axo attach <id>`, and `.codex.sock`. Meanwhile `apple/AxoMac/Sources/AxoMac/App/RexLayoutSync.swift` maintains placement state in macOS `UserDefaults` and streams `rex events --json` from the menu bar app instead of the daemon.
- **Sidecar servers fight durability.** RFD0072's `codex app-server` and `opencode serve` are `axod`-owned children guarded by the lifeline, tying their survival to `axod` and multiplying per-tab process supervision.
- **Ephemeral hook listeners break on restart.** `crates/axo-agent/src/claude/hooks.rs` binds `127.0.0.1:0` with a per-launch secret baked into Claude's `--settings` flag. If a Claude process outlives `axod`, its hook URL becomes permanently dead after the first `axod` restart.

Letting Rex own the terminal and process tree while `axod` owns the durable Session catalog, transcript sync, remote relay, MCP surface, and elicitation inbox eliminates all five failure modes at once.

## Goals

- **Zero-disruption `axod` restarts:** Restarting, crashing, or upgrading `axod` never terminates Rex tabs, shells, or running coding agents.
- **Native Rex execution:** Harnesses (`claude-code`, `agy`, `pi`, `codex`) run directly in Rex blocks without `axo attach`, `axo-pty`, `axo-vt`, or `AXO_LIFELINE_FD`.
- **Model 2 durability:** Closing a Rex tab or rebooting transitions a Session from `Attached` to `Detached` without losing history or identity; reopening from Quick Open, Spotlight, Web, or iOS spawns a Rex block resuming the same harness conversation.
- **Zero-friction Rex-native adoption:** Starting `claude`, `agy`, or `pi` (and `codex` via hook/wrapper) directly in any Rex tab automatically registers and attaches the Session in `axod`.
- **Two-way Web/iOS chat:** Preserved across all four harnesses via native transcript/API tailing (read) and state-gated `rex send` / `rex send-key` plus optional self-reconnecting native RPC (write).
- **Real blocking approvals, never screen-scraping:** Structured Web/iOS/Mac approval cards whenever a harness offers a genuine blocking hook (`PermissionRequest`/`PreToolUse`, `elicitation_create`); attention alerts + direct Rex block focus everywhere else.
- **Preserved security invariants:** RFD0073 caller isolation ("a Session acts only as itself") and RFD0077 human-only approval authority remain enforced without trusting environment variables.

## Non-goals

- **Windows runtime rewrite.** `crates/axo-server/src/windows.rs` already uses a stdio/app-server transport without `axo-pty` or `axo-vt`; it remains unchanged by this RFD.
- **Screen-scraping terminal output for security approvals.** Axo will not parse ANSI/TUI prompts to synthesize or click through approval dialogs.
- **Supporting non-Rex terminal multiplexers on Unix.** Rex is the single Unix terminal runtime for Axo-managed Sessions.
- **Replacing the cloud relay, ATXF mirror, or `dev.leostera.mcp/managed-agents` contract (RFD0101).** Those layers continue to operate over `axod`'s catalog and transcript store.
- **Carrying `opencode serve` into the Rex-native runtime.** OpenCode is dropped from the Unix Rex-native adapter set rather than keeping an `axod`-owned HTTP server per tab.

## Guide-level explanation

### Starting work natively in Rex

You work in Rex however you normally do. Open a new Rex tab (`⌘T`) or split, `cd ~/github/axo`, and run your agent directly:

```sh
claude      # global ~/.claude/settings.json fires `axod hook claude` on SessionStart
agy         # global ~/.gemini/config/hooks.json fires `axod hook agy` on SessionStart
pi          # pi-axo connects out to axod's socket with REX_BLOCK
codex       # ~/.codex/config.toml notify fires `axod hook codex` (or `axo codex` for t=0)
```

Because Rex sets `REX_BLOCK` in the pane's environment, `axod` immediately binds the running harness conversation to that `rex_block_id`, verifies the process ancestry against Rex, and publishes the Session to `Axo.app` (Quick Open, Spotlight), Web, and iOS. No `axo attach` wrapper sits between you and your agent.

### Starting or reopening from Axo (Quick Open, Spotlight, Web, iOS)

- **Focusing a live Session:** Choosing an `Attached` Session in Quick Open (`⌥Space`) or clicking an attention notification calls `axod`, which focuses its `rex_block_id` directly in Rex (`rex focus` + `session.select`)—no `sysctl` process scanning.
- **Reopening a closed tab or post-reboot Session:** Closing a Rex tab (or rebooting the machine) does not archive the Session; it becomes `Detached`. Selecting it in Quick Open, Web, or iOS tells `axod` to spawn a new Rex window/tab in the Session's last Rex session (or fallback `Axo` session) running the harness's native resume command:
  - `claude --resume <uuid>`
  - `agy` resuming `<conversationId>`
  - `pi --session <transcript_path>`
  - `codex resume <thread_id>`
- **Creating a new Session from Axo:** `axod` creates the catalog record and spawns the native harness directly in a Rex block (`rex window new ... -- <harness> ...`), returning the new `rex_block_id`.

### Restarting or upgrading `axod`

When `axod` restarts for an upgrade or crash recovery:

1. Every Rex tab and every running `claude`, `agy`, `pi`, and `codex` process keeps running uninterrupted.
2. On startup, `axod` queries Rex (`rex session ls --json`, `rex block inspect`) and subscribes to `rex events --json`.
3. Open Sessions whose `rex_block_id` still exists stay `Attached`; Sessions whose block is gone transition to `Detached`.
4. Running `claude` and `agy` processes continue firing `axod hook <harness>` against `axod`'s stable Unix socket; `pi-axo` reconnects automatically.

### Web and iOS chat, approvals, and attention

- **Reading:** `axod` tails each harness's native transcript or local API, mirrors updates to ATXF/Pi format, and syncs them to the cloud relay so Web and iOS stay live.
- **Writing:** Sending a message from Web, iOS, or MCP routes through `axod`:
  - If the Session is `Detached`, `axod` spawns a Rex block resuming the conversation first.
  - When the harness is idle (or supports native RPC like `pi-axo` or `agy`'s `ConversationService`), `axod` delivers the prompt—using native RPC when available, otherwise state-gated `rex send` (bracketed paste) + `rex send-key Return`.
  - Stopping a turn uses native cancel RPC where available, otherwise `rex send-key Escape` (or Ctrl-C per harness).
- **Approvals:**
  - When Claude Code hits `PermissionRequest` or `PreToolUse`, `axod hook claude` blocks on `axod`, which creates a standard RFD0029/RFD0060 elicitation card on Web, iOS, and Mac. Answering it returns the structured allow/deny JSON to Claude. If `axod` is unavailable or restarts mid-approval, the hook exits cleanly with empty stdout so Claude immediately shows its normal interactive prompt in Rex.
  - Any agent calling `axod mcp` `elicitation_create` gets the same structured card across all devices.
  - When a harness has no blocking approval hook (e.g., Codex interactive approval or an untrusted-folder prompt), `axod` emits a `NeedsAttention` notification that jumps straight into the live `rex_block_id`.

## Reference-level explanation

### 1. Model 2 Session identity, states, and storage (schema v12)

A Session's durable identity is decoupled from any OS process or terminal block:

```text
Session (durable, in SQLite + cloud)
  ├── id: SessionId (UUID)
  ├── agent: AgentKind (`pi` | `claude-code` | `codex` | `agy`)
  ├── agent_conversation: String (harness-native conversation ID / transcript path)
  ├── initial_pwd: PathBuf
  ├── state: SessionState (`open` | `archived`)
  └── attachment (ephemeral runtime metadata, persisted for restart reconciliation):
        ├── attachment_state: `attached` | `detached`
        ├── rex_block_id: Option<String>
        ├── rex_session_id: Option<String>
        ├── rex_session_label: Option<String>
        └── rex_window_id: Option<String>
```

**Schema migration (v11 → v12)** in `crates/axo-store/src/schema.rs`:

- Add nullable columns to `sessions`:
  - `rex_block_id TEXT`
  - `rex_session_id TEXT`
  - `rex_session_label TEXT`
  - `rex_window_id TEXT`
- Add a partial unique index `sessions_by_rex_block ON sessions(rex_block_id) WHERE rex_block_id IS NOT NULL AND state = 'open'` so at most one open Session is bound to any live Rex block.
- Add `'agy'` to the accepted `AgentKind` values in `crates/axo-protocol/src/agent.rs`.
- `rex_session_id` and `rex_session_label` are retained across `Detached` transitions so reopening a closed tab returns it to the Rex session the user last moved it to—replacing `RexPlacementStore` in `UserDefaults`.
- Existing `shells` rows remain readable for migration/archive compatibility, but new Unix Sessions no longer allocate `axo-pty` `ShellRecord` entries.

**State transitions:**

| Event | `SessionState` | `AttachmentState` | `rex_block_id` |
|---|---|---|---|
| Created via Axo (spawns Rex block) | `open` | `attached` | `<new block>` |
| Auto-adopted via hook/extension in Rex | `open` | `attached` | `$REX_BLOCK` |
| Rex `block_closed` / harness exits | `archived` | `detached` | `NULL` (history preserved on disk & cloud; open Sessions stay 1:1 with live Rex tabs) |
| `axod` restarts; block still live in Rex | `open` | `attached` | unchanged |
| `axod` restarts; block missing in Rex | `archived` | `detached` | `NULL` (auto-archived when Rex is reachable; history preserved) |
| Reopened from Quick Open / Web / iOS | `open` | `attached` | `<new block>` |
| User or MCP archives Session | `archived` | `detached` | `NULL` (closes the live Rex block via `rex block close` if still attached) |

### 2. Rex runtime boundary in `axod`

All Rex communication moves out of `apple/AxoMac` into a dedicated `crates/axo-rex` (or `crates/axo-server/src/rex/`) client owned by `axod`:

- **Event stream:** `axod` runs a single supervised `rex events --json` child process with exponential backoff and full-snapshot reconciliation on every reconnect.
- **Tracked events:**
  - `session_created`, `session_destroyed`, `session_label_changed` → keep `rex_session_label` current.
  - `window_created`, `window_closed`, `window_label_changed` → bidirectional rename sync between Axo `displayName` and Rex window label (using the existing `validUserTabLabel` / ping-pong guard logic moved from `RexLayoutSync.swift`).
  - `block_created`, `block_closed` → transition bound Sessions to `Detached` on `block_closed`; invalidate cached block PIDs.
- **Block operations:**
  - Spawn: `rex window new -s <rex_session_id> -c <cwd> --shell=none --env AXO_SESSION_ID=<id> --json [label] -- <harness> <args...>` (or `rex new Axo ...` if no target Rex session exists).
  - Inspect: `rex block inspect -s <block_id> <block_id> --json` → returns `(session_id, window_id, block_id, root_pid)`.
  - Focus: `rex focus -s <rex_session_id> <block_id>` + `session.select` on the connected Rex GUI client.
  - Input: `rex send -s <rex_session_id> <block_id> ...` (bracketed paste for prompts) and `rex send-key -s <rex_session_id> <block_id> <key>` (`Return`, `Escape`, `C-c`).
- **Retired components:**
  - `crates/axo-pty` and `crates/axo-vt` removed from Unix `axo-server`, `axo-agent`, and `axo-cli` (and deleted from the workspace once Linux desktop cutover completes).
  - `AXO_LIFELINE_FD` and `WriterLock` kill-at-boot retired for Unix Sessions.
  - `axo attach` raw PTY proxy loop (`crates/axo-cli/src/interactive.rs`, `transport.rs`), `axo.terminal.authorize`, `axo.terminal.clients`, and `axo.terminal.follow` retired; `axo` CLI becomes a thin control/launch/adopt client.
  - `apple/AxoMac/Sources/AxoMac/App/RexLayoutSync.swift` and `TerminalFocus.swift` `KERN_PROCARGS2` scraping deleted; `AxoMac` delegates open/focus/create to `axod`.

### 3. Harness adapter matrix

Every harness runs as a plain native CLI inside a Rex block. No harness requires an `axod`-owned sidecar server or PTY wrapper.

| Harness | Spawn / Resume in Rex | Auto-registration signal | Read path (→ ATXF mirror) | Write path (Web/iOS/MCP) | Activity & State |
|---|---|---|---|---|---|
| **`claude-code`** | `claude --session-id <uuid>` / `claude --resume <uuid>` | Global `~/.claude/settings.json` → `axod hook claude` (`SessionStart`) | Tail `transcript_path` JSONL (`~/.claude/projects/*/<uuid>.jsonl`) | State-gated `rex send` (bracketed paste) + `rex send-key Return`; stop = `Escape` | `axod hook claude` (`UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `PermissionRequest`, `Stop`, `StopFailure`, `Notification`) |
| **`agy`** | `agy --resume <conversationId>` (or fresh `agy`) | Global `~/.gemini/config/hooks.json` → `axod hook agy` (`SessionStart`, `PreInvocation`, `PreToolUse`, `PostToolUse`, `Stop`) | Reuse `antigravity/terminal/transcript.rs` (`openat`/`O_NOFOLLOW` reader for `~/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/transcript_full.jsonl` + `transcript.jsonl`) → ATXF mirror | State-gated `rex send` + `rex send-key Return` (with optional `ConversationService` API) | Reuse `antigravity/terminal/{hooks.rs,approval.rs,link.rs}` state machine (hook lifecycle + overlapping-confirmation attention state) targeted at Rex blocks instead of `axod` PTYs |
| **`pi`** | `pi --session <file> --extension pi-axo` | `pi-axo` connects out to `axod` socket with `REX_BLOCK` | Pi JSONL transcript file | Optional self-reconnecting `pi-axo` bridge (`steer`/`followUp`/`interrupt`/model switch); falls back to state-gated `rex send` if bridge absent | `pi-axo` events (or transcript watcher fallback) |
| **`codex`** | `codex` / `codex resume <thread_id>` | `~/.codex/config.toml` `notify = ["axod", "hook", "codex"]` (+ optional `axo codex` `exec` wrapper for prompt-0 / `axo adopt`) | Tail `~/.codex/sessions/.../rollout-...-<thread_id>.jsonl` | State-gated `rex send` + `rex send-key Return`; stop = `Escape` / `C-c` | `axod hook codex` + rollout watcher |

**Write-path state gating invariant:** `axod` never sends `rex send` text into a block unless:
1. The Session is `Attached` and `rex block inspect` confirms the block is live;
2. The harness state machine is `Ready` (idle) — prompts arriving while `Working` are held in `axod`'s `followUp` queue (or delivered via native `steer`/`followUp` RPC for `pi-axo`) and flushed when `Stop`/`agent.settled` arrives;
3. No untrusted-folder or blocking modal prompt is known to be active (e.g., `ClaudeTrust` check before typing into a newly opened Claude folder).

### 4. Stable command hooks (`axod hook <harness>`) and approvals

To survive arbitrary `axod` restarts without breaking hooks on already-running harnesses:

- **No ephemeral loopback ports.** `crates/axo-agent/src/claude/hooks.rs`'s `HookListener::bind("127.0.0.1:0")` is replaced by a thin subcommand `axod hook <claude|agy|codex>` invoked by the harness's global hook config.
- **Transport:** `axod hook` reads the hook JSON from stdin, reads `REX_BLOCK` (and `AXO_SESSION_ID` if present) from env, connects to `axod`'s stable local Unix socket, and sends `axo.hook.event`.
- **Non-blocking events** (`SessionStart`, `UserPromptSubmit`, `PostToolUse`, `Stop`, `Notification`, etc.): `axod` updates session state / auto-adopts the block and returns immediately (target latency < 5 ms). If `axod` is not running, `axod hook` exits `0` with empty stdout in < 50 ms so the local terminal is never slowed down.
- **Blocking approval hooks** (`Claude PermissionRequest`, `PreToolUse`, and optionally `agy PreToolUse`):
  1. `axod hook` sends the tool name, arguments, and hook payload to `axod` and waits on the socket.
  2. `axod` transitions the Session to `NeedsAttention` and publishes a structured RFD0029/RFD0060 elicitation to `Axo.app`, Web, and iOS.
  3. Only the authenticated person (`Principal::Person`, RFD0077) may answer.
  4. When answered, `axod` returns the harness-formatted decision JSON (`allow` / `deny` + reason) to `axod hook`, which writes it to stdout and exits `0`.
  5. **Fail-safe on disconnect or restart:** If `axod` closes the connection (restart/crash), is unreachable, or the elicitation expires/dismisses to terminal, `axod hook` prints nothing and exits `0`. Claude Code immediately falls back to its native interactive TUI prompt in Rex—no deadlocked tab and no silent auto-approve.
  6. **Local-TUI resolution race:** If the user answers directly in Rex or interrupts the turn while a Web/iOS card is open, the subsequent `PostToolUse`/`Stop` hook (or closed hook process) automatically resolves/dismisses the pending elicitation card.
- **Fallback for non-blocking approvals:** Harnesses without a blocking approval hook (e.g., Codex TUI approvals, Claude trust-folder dialogs) never use screen-scraping. `axod` marks the Session `NeedsAttention`, sends a push/desktop notification, and tapping it focuses the live `rex_block_id`.

### 5. Caller identity and security (amending RFD0073)

With Rex owning the process tree, `axod` is no longer the parent of agent processes. `crates/axo-server/src/callers.rs` preserves RFD0073's kernel-enforced isolation without trusting environment variables:

1. Every local socket peer still yields a kernel-verified `(pid, started_at)` via `LOCAL_PEERPID` / `SO_PEERCRED` (`caller_process`).
2. `axod` maintains an in-memory map `rex_block_root_pid -> (rex_block_id, SessionId)` populated from `rex block inspect` whenever a block is spawned, adopted, or reconciled on startup, and cleared on `block_closed` (checking `ProcessIdentity` start time to prevent PID-reuse confusion).
3. `session_of(core, peer)` walks `caller`'s kernel `ppid` ancestry (up to `MAX_ANCESTRY = 64`). If an ancestor matches a live `(rex_block_root_pid, started_at)` bound to `SessionId`, the caller is `Principal::Session { session_id }`.
4. `REX_BLOCK` and `AXO_SESSION_ID` in environment variables are used strictly as **lookup hints** (e.g., telling `axod` which `rex_block_id` to inspect via `rex block inspect` during auto-adoption). Before binding or authorizing, `axod` verifies that the connecting peer's kernel `ppid` chain actually descends from that block's root PID as reported by Rex.
5. Processes outside any bound Rex block remain `Principal::LocalUser` (or `Principal::Person` for signed `Axo.app` / relay account), preserving RFD0077 and RFD0101 ownership rules unchanged.

### 6. Thin clients (`AxoMac`, `axo` CLI, Web/iOS)

- **`AxoMac` (`apple/AxoMac`):**
  - Removes `RexLayoutSync.swift`, `RexPlacementStore`, and `TerminalFocus.swift` `KERN_PROCARGS2` scraping.
  - `SessionsModel.openInTerminal(sessionID)` calls a single `axod` RPC (`axo.session.open` / `axo.session.focus`) which either focuses the live `rex_block_id` or spawns a resuming Rex block and focuses it.
  - `SessionsModel.startSession(named:agent:)` calls `axod` to create the Session and spawn its Rex block.
  - Keeps Quick Open (`⌥Space`), Spotlight, menu bar status, global elicitation panel/notifications, Settings, Remote Access, and automatic updates.
- **`axo` CLI (`crates/axo-cli`):**
  - Retires `axo attach`, raw terminal mode, and PTY byte forwarding.
  - `axo` / `axo new [--agent <kind>] [--name <name>]` creates a Session and opens/focuses its Rex block (or when already inside a Rex block, `axo <agent>` pre-registers `$REX_BLOCK` and `exec`s the harness directly).
  - `axo open <session-id>` / `axo resume` focuses the live Rex block or spawns one resuming the conversation.
  - `axo adopt` binds the current `$REX_BLOCK` to a running harness conversation in `cwd`.
  - `axod hook <claude|agy|codex>` serves as the stable command hook entrypoint.
  - Existing non-interactive RPC/JSON commands (`axo session list`, `axo agents`, etc.) remain intact.
- **Web and iOS:**
  - Display `Attached` vs `Detached` badge subtly (or transparently: a `Detached` open Session still accepts messages—sending wakes/spawns a Rex block on the host automatically).
  - Render blocking `PermissionRequest` / `PreToolUse` elicitations using the existing elicitation card pipeline, with a clear "Open in Rex" action when on Mac or attention-only fallback when non-blocking.

### 7. Failure modes, invariants, and migration

- **Rex daemon not running:** `axod` starts normally, serves read-only catalog/history/archive/remote queries, marks open Sessions `Detached`, and returns an actionable error (`Rex is not running`) on spawn/focus/write attempts. When Rex comes back, `axod`'s reconnect loop reconciles automatically.
- **`axod` restarts mid-turn:** Harnesses keep running in Rex. On boot, `axod` reconciles live blocks, restarts transcript/API tailers, settles any RFD0101 submissions that completed while `axod` was down from the transcript, and resumes streaming events.
- **Duplicate adoption guard:** Unique index on `(agent, agent_conversation)` for open Sessions and partial unique index on `rex_block_id` ensure concurrent hooks (`SessionStart` + `PreToolUse`) are idempotent upserts, never duplicate Sessions.
- **Schema v11 → v12 migration:** Existing open Sessions migrate with `rex_block_id = NULL` (`Detached`), keeping their `agent`, `agent_conversation`, and `pi_session_file`. On first open or prompt, `axod` spawns a Rex block resuming their existing conversation with zero history loss.

## Drawbacks

- **Hard Unix dependency on Rex.** `axo` on macOS and Linux requires Rex for live terminal Sessions; arbitrary third-party terminals (Ghostty, iTerm2, Terminal.app) can no longer host an `axo attach` PTY proxy.
- **Write-path precision varies by harness.** State-gated `rex send` / `rex send-key` is inherently coarser than native structured RPC (no mid-turn `steer` or model-picker for `claude-code` and `codex` without native APIs). Capabilities in `crates/axo-protocol/src/agent.rs` continue to declare this honestly.
- **Codex prompt-0 gap without wrapper.** Until Codex provides a `SessionStart` hook, manually typing `codex` in a fresh Rex tab registers on the first `notify` event unless started via `axo codex`, `axo adopt`, or Axo Quick Open.
- **Hook installation footprint.** Auto-adoption for manually started `claude`, `agy`, and `codex` sessions installs small hook entries in `~/.claude/settings.json`, `~/.gemini/config/hooks.json`, and `~/.codex/config.toml` during onboarding/install, with a per-harness Settings toggle in `Axo.app` so each harness can be enabled or disabled independently.

## Alternatives

- **Do nothing (keep `axod`-owned PTYs + `RexLayoutSync`).** Preserves `axo attach` in any terminal, but every `axod` restart keeps killing agents, `TerminalFocus` keeps scraping `KERN_PROCARGS2`, and Rex/Axo stay in a permanent split-brain over layout and durability.
- **FD-passing / graceful PTY handover across `axod` restarts.** Avoids Rex dependency, but requires a separate PTY-holder daemon (re-inventing Rex badly) and still stacks two terminal emulators when used inside Rex.
- **Keep `axod`-managed sidecar servers (`codex app-server`, `opencode serve`) alongside Rex.** Gives Codex native `steer` and model switching, at the cost of `axod` still owning agent lifecycle processes that die on restart and complicating every Session state transition. Kept out of scope unless a harness exposes a user-owned, self-reconnecting daemon.
- **Screen-scrape terminal text for approvals.** Would let Web/iOS click through Codex or arbitrary TUI prompts, but is brittle against TUI layout changes and unsafe for security boundaries (mis-parsing a prompt could approve the wrong command). Explicitly rejected.

## Prior art

- **RFD0041 & RFD0045:** Established per-Session actor tasks and dormant sleep/wake. Model 2 keeps the per-Session actor in `axod` while replacing `Dormant`/`Running` PTY states with `Detached`/`Attached` Rex block bindings.
- **RFD0072:** Established `AgentKind`, static `Capabilities`, `AgentConversation`, and ATXF transcript mirroring. Model 2 builds directly on `AgentConversation` as the primary Session identity and keeps the ATXF mirror unchanged.
- **RFD0097 & RFD0099:** Proved that removing embedded terminal rendering from `Axo.app` dramatically shrinks build/maintenance cost and improves daily UX. Model 2 completes that trajectory by removing PTY ownership from `axod` too.
- **`RexLayoutSync.swift` & `TerminalFocus.swift`:** Demonstrated that Rex's CLI (`rex events --json`, `rex window new`, `rex block inspect`, `rex focus`, `rex window rename`) already has nearly every primitive needed—just called from the wrong process (`Axo.app` instead of `axod`).
- **`backup/agy-native-terminal` (`ae446dc3`):** Built the symlink-safe AGY transcript reader (`transcript.rs`), hook framing (`hooks.rs`), one-shot approval deduplication (`approval.rs`), and overlapping-confirmation attention state machine (`link.rs`). RFD0102 reuses all four directly, re-targeting their terminal output/paste boundary from `axod`-owned PTYs to Rex blocks. This builds on two prerequisite PRs on `joshvera/axo`: **PR 1** (upstream sync to `55453af8`) and **PR 2** (AGY protocol/clients/MCP routing).

## Unresolved questions

During implementation:

- **Exact `rex block inspect` PID field:** Verify the JSON schema of `rex block inspect --json` (whether it exposes the block's shell/process `pid` directly or requires a small upstream Rex CLI addition).
- **Exact `agy` CLI resume flag:** Confirm the canonical `agy` CLI invocation to resume an existing `conversationId` in a Rex block, and how `axod` discovers `ANTIGRAVITY_LS_ADDRESS` / `ANTIGRAVITY_CSRF_TOKEN` for an adopted `agy` session across restarts.
- **Linux desktop (`linux/`) deprecation:** Confirm whether the Linux GTK/Ghostty desktop app is retired in the same release or frozen on the prior release tag before deleting `crates/axo-pty` and `crates/axo-vt`.

Out of scope:

- Remote Rex hosts (attaching a local Rex UI directly to a remote Mac/Linux Rex daemon).
- Windows ConPTY or Windows Rex integration.

## Future possibilities

- **Rex native IPC socket:** Replace shelling out to the `rex` CLI from `axod` with a direct persistent connection to Rex's local server protocol if CLI spawn latency ever shows up in profiling.
- **Codex native hooks / reconnectable RPC:** If Codex adds `SessionStart` / `PermissionRequest` hooks or a user-level persistent server, plug them into the same `axod hook codex` and optional-RPC seam with no lifecycle changes.
- **Cross-host resume:** Syncing ATXF + workspace metadata so a `Detached` Session can be continued in a Rex block on another Mac in the same account.
