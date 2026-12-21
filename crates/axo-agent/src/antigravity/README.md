# Antigravity ACP checkpoint

Unix-only prototype in `axo_agent::antigravity`. Call `discover(home)` (absolute
`AXO_AGY_EXECUTABLE`, PATH, installer and system paths), then `Installed::probe`
for initialize-only capabilities. The provisional version gate accepts 1.x
from 1.6.1 with matching ACP identity and protocol v1. Only 1.6.1 was probed.

For a new session, pass the receiver from `command_channel()` to
`Installed::run(cwd, requests, report)`. Wait for `AgentEvent::Bound` and the following
`antigravity.entitlement` event before issuing commands. Only the exact
`g1-ultra-tier` and `Google AI Ultra` pair admits prompts. Missing, managed
or contradictory metadata closes the session. The event carries a static
tier label, eligibility, account evidence presence and Helium Medium availability.
No account identifier or provider-supplied display text is forwarded. Acceptance means written to stdin. One prompt can run at a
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
and logs plus TMPDIR. It retains HOME and native Google sign-in. It neither
changes accounts nor confines filesystem access. Clean up the directory
after the link exits.

After confirming eligibility, use `set_model(Some(("antigravity", "gemini-helium")), Some("medium"), timeout)`.
The combined CLI model ID is `gemini-helium-medium`. ACP selection uses two
`session/set_config_option` calls, first `model`, then `thought_level`.
Selecting only the model left effort at high in a real session. Wait for
acceptance and `pi.state` before prompting. A partial switch fails the link.
General catalog/UI capabilities stay off. The ignored `installed_helium_selection`
test uses a fresh workspace and state and never prompts.

## Re-review evidence against 1a9f5ea7

All six issues had failing offline assertions before their respective fixes.
The offline Python 3 peer runs over actual child stdio.

| Commit | Prior failure | Current boundary |
| --- | --- | --- |
| de37e131 | Close raced the pending prompt response | Shutdown, closed sender or failed report cancels once and drains the matching ID before close. A missing or wrong reply fails the link. |
| bcc75f51 | Forked child retained a lock after exit | A private process group is terminated before reaping and on task abort. A process that leaves the group needs OS containment. |
| 94c7185b | Unmapped stops returned idle during a turn | Only current command IDs match. Stale targets are rejected and general stop stays unadvertised until transcript IDs exist. |
| 9a3f3833 | A lost receipt left a usable link and a settled ID could be resent | A lost dispatch receipt retires the link. Duplicate IDs are refused within the link. Treat caller timeouts as indeterminate. Never replay automatically across links. |
| 9f04defb, 787fd45a | Text streamed after effort drift, then a delayed snapshot broke real selection | Compare full model and effort during selection. Permit an initial echo of the previous selection. Invalidate the link on conflict or subsequent drift. |
| 051a5762 | A missing tier permitted a prompt | Check the same session's ACP tier before reading commands. Only recognized labels and presence flags leave the adapter. |

At 787fd45a on wintermute, 22 focused offline tests passed with
`cargo test --offline -p axo-agent --lib -- antigravity discovery`.
The CUA checkout was absent. Verification used a temporary Cargo workspace
linking axo-agent, axo-protocol, axo-pty, axo-vt and schemas with the root
dependency definitions and copied lockfile. Clippy reported unrelated warnings.

The native selection preflight and one separately authorized turn passed
using agy 1.6.1. ACP reported Ultra and offered gemini-helium-medium. It
provided neither an account identifier nor evidence of the 20× multiplier
or billing source. Both runs used fresh state, an empty workspace and
temporary deny rules for file, command, URL, unsandboxed and MCP actions.
The one prompt requested only AXO_OK. The harness streamed AXO_OK, received
end_turn and completed shutdown. The workspace stayed empty, temporary
state was removed and no matching test ACP process remained. No retries.
Do not repeat the ignored generation test without new authorization.

## Before integration

- Obtain independent re-review. This is the Unix harness only. The shared
  command channel still reports generic timeouts. Durable receipt reconciliation,
  cross-link deduplication, transcript-backed stop targets, restart, resume,
  followUp and supervision require broader work.
- Review tool and profile isolation, descendant escape, provider logs and
  quota semantics separately. The smoke's temporary deny rules are test-specific.
  No ACP client tools, grants or MCP servers were supplied. No independent
  audit of provider-internal operations was performed.
- Keep UI/catalog registration gated pending compatibility checks for older
  clients, other CLI versions and Windows.

References: [Google ACP](https://antigravity.google/docs/cli/acp/),
[CLI permissions](https://antigravity.google/docs/permissions/?tab=cli),
[ACP configuration](https://agentclientprotocol.com/protocol/session-config-options)
and [T3 provider setup](https://t3.codes/docs/providers-antigravity).
