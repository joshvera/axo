# Antigravity ACP checkpoint

Unix-only prototype in `axo_agent::antigravity`. Call `discover(home)` (absolute
`AXO_AGY_EXECUTABLE`, PATH, installer and system paths), then `Installed::probe`
for initialize-only capabilities. The provisional version gate accepts 1.x
from 1.6.1 with matching ACP identity and protocol v1. Only 1.6.1 was probed.

For a new session, pass the receiver from `command_channel()` to
`Installed::run(cwd, requests, report)`. Wait for `AgentEvent::Bound` before
sending text. Acceptance means written to stdin. One prompt can run at a
time. Cancellation waits for the prompt response before admitting more work.
A transport failure ends the link without replay. Frames and accumulated
assistant text are bounded at 4 MiB. Only assistant text streams.

Registration stops at the public module, NAME and CAPABILITIES. Adding to
AgentKind::ALL also exposes server discovery and MCP. Keep that gated until
axod owns headless launch, process trees, transcript storage and recovery.
No Pi bridge, TUI, supervision or live agent selector changes.

## Helium Medium on agy 1.6.1

For an isolated run, call `with_fresh_state` with a new directory outside the
workspace. This restricts inherited environment variables and redirects CLI state
and logs. Google still owns sign-in and the active plan. Clean up the directory
after the link exits. Check the tier returned by `session/new` under
`_meta.antigravity.tier` before assuming which quota applies.

After Bound, use `set_model(Some(("antigravity", "gemini-helium")), Some("medium"), timeout)`.
The combined CLI model ID is `gemini-helium-medium`. ACP selection uses two
`session/set_config_option` calls, first `model`, then `thought_level`.
Selecting only the model left effort at high in a real session. Wait for
acceptance and `pi.state` before prompting. A partial switch fails the link.
General catalog/UI capabilities stay off. The ignored `installed_helium_selection`
test uses a fresh workspace and state and never prompts.

## Initial checkpoint evidence

- `cargo test -p axo-agent --lib -- antigravity discovery` uses an offline
  Python 3 stdio peer. The separate manual test
  `cargo test -p axo-agent --lib installed_initialize_only -- --ignored --nocapture`
  runs the installed binary without creating a session.
- At base 5fe261bb the CUA checkout was absent. Used a temporary offline Cargo
  workspace linking axo-agent, axo-protocol, axo-pty, axo-vt and schemas, with
  root dependency definitions and a copy of Cargo.lock. Eleven focused tests
  passed, plus the manual probe. Clippy reported unrelated warnings.
- The real server advertised load, resume, fork, close, list, multimodal input
  and tier/turn usage extensions. No live session, generation or account check.
  Managed quota was previously reported. Personal Ultra remains unverified.

## Before integration

1. Independently review permission and lifecycle boundaries. No client tools,
   MCP servers or grants are supplied. Every permission request is cancelled.
   Google owns auth and tools. Sandbox flags and disabled default customizations
   do not prove isolation from inherited environment, profile policies, hooks,
   global MCP servers or descendant processes. Verify those before live use.
2. Add durable session mapping and reconcile load versus resume, replay and
   interrupted prompts. Define followUp ordering, cancellation races and
   supervision outcomes with their owners before exposing shared registration.
3. Validate models and effort against session options, plus tool events,
   approval UI, account visibility and quota semantics. Check old clients,
   other CLI versions and Windows separately.

References: [Google ACP](https://antigravity.google/docs/cli/acp/) and
[T3 provider setup](https://t3.codes/docs/providers-antigravity).
