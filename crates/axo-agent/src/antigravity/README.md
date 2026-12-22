# Managed Antigravity sessions

## Native terminal experiment

On Unix, ACP remains the default. To adopt a single AGY session, explicitly
configure its model and effort in Axo, wait until idle, then place an empty
regular file named for the local session UUID under `agy-terminal/` in the
daemon's private server directory. The choice applies at the next launch.
Keep the directory private and outside the project. A malformed marker
blocks launch. To return to ACP, retire the idle terminal, remove its marker
and verify the resumed model and effort before sending work.

Use `AXO_AGY_NATIVE_TERMINAL=1` only on a **disposable axod**. It selects the
terminal for every AGY session and advertises Helium Medium for creation.
An existing conversation needs a persisted selection. Its exact variant
must appear once in `agy models`. Use the same OS user and signed-in AGY
profile as the intended client with a matching, enabled HTTP `axo` entry in
`agy mcp list`. The owner handles workspace trust in the terminal.

A new session uses ACP to allocate the conversation. Axo closes the
connection, binds the ID in the store, then starts one `agy --no-server`
process on the ordinary Axo PTY with explicit model and effort. On restart
the process resumes that ID. The pane holds the transcript writer lock.
Use `axo attach <session-id>` from a terminal on the same daemon to see
the actual AGY interface. Direct keyboard input and managed text prompts
share the conversation. No shared AGY server or separate ACP writer runs
alongside the pane.

- The [status line](https://antigravity.google/docs/cli/statusline/) must
  identify the idle conversation, model and effort before the first managed
  paste. Startup has a one-minute limit and an idle mismatch has 15 seconds
  to settle. A matching `PreInvocation` writes the durable command and user
  message before dispatch acknowledgement. Queued follow-ups wait for idle.
  The current Axo role is injected when the brief changes.
- A fully idle `Stop` and matching provider transcript establish a final text
  reply. On cancellation Axo waits for the provider outcome. Missing or
  ambiguous evidence never triggers automatic replay. The reader accepts
  a conservative subset of provider records. A batch can contain both
  native tools and Axo MCP calls. Each call requires a completed `GENERIC`
  record followed by a final planner answer after the entire batch.
  Tool output alone never provides that answer. Unknown steps can leave
  the result indeterminate.
- A private `--add-dir` supplies [hooks](https://antigravity.google/docs/hooks/?tab=cli).
  The `axod agy-hook` subprocess forwards one bounded event to the owning pane.
  An eligible `call_mcp_tool` for Axo can open one ordinary Axo confirmation.
  Only a current, explicit acceptance answers that request with
  `auto_approve`. Other servers use AGY's policy. AGY can ignore missing
  or broken hooks, so this bridge cannot enforce a universal approval policy.
- Steering typed directly in the terminal may add inputs to the active turn.
  Independent side questions stay local. The managed API continues to
  advertise the existing delivery modes. Remote steering, branches, image
  input and live phone delivery have no new guarantees here.

The scripted tests use a real PTY and isolated storage. The RPC tests
exercise the actual helper binary with a private socket. Neither calls a
model. Build the local fixture binaries before running the tests.

```sh
cargo build -p axo-agent -p axod --bins
cargo test -p axo-server --lib -- agents::agy::terminal::
cargo test -p axo-agent --lib -- antigravity::terminal::
cargo test -p axod --test rpc -- agy_hook
```

A local rehearsal with a scripted provider exercised the worktree's
`axo attach`, daemon and hook helper together. Both a graceful restart and
abrupt daemon loss during a prompt preserved the conversation. The next
prompt ran once without replaying the interrupted input. A pending question
survived repeated idle reports and was withdrawn when its helper exited.

Rex attaches to the existing pane. The viewer exits when that process
ends. After a restart, reconnect with `axo attach <session-id>` and check
the existing conversation before sending work. Phone and web clients send prompts
through `axo.remote.session.prompt` and read Axo history. Changing clients
leaves the same AGY process in charge. A scripted test enters text through
the attachment, sends the remote request while still attached, detaches
and checks both exchanges in order. It exercises the clients' fallback
from a refused interrupt to a follow-up using the same command ID.

### Local validation with AGY CLI 1.6.1

The first live turns exposed two differences from the fixtures. The
`Stop` hook supplied `transcript_full.jsonl`, and the CLI appended
metadata after the user request. The reader now checks the exact request
before accepting those suffixes and prefers the full log on resume.
Neither missed receipt triggered an automatic resend.

After those fixes, a managed Helium Medium prompt after daemon restart
and a keyboard prompt through `axo attach` each produced one matching
reply in Axo and AGY. Separate disposable builds also verified a text
turn each on Helium Low and Neon High. Scripted tests now restore all three
profiles in one build. The intermediate MCP record sequence comes from a
successful `projects_get` trace. Test the complete live terminal path
before relying on a restored coordinator.

A concurrent ACP observer missed terminal turns. A fresh `session/load`
recovered saved history, but the reported selection could differ from
the model recorded for the turn. Keep ACP out of live terminal delivery.

Live steering, cancellation and phone approval or refusal are separate
checks. The local relay test covers the host API only.

## ACP adapter

Unix-only prototype in `axo_agent::antigravity`. Call `discover(home)` (absolute
`AXO_AGY_EXECUTABLE`, PATH, installer and system paths), then `Installed::probe`
for initialize-only capabilities. The provisional version gate accepts 1.x
from 1.6.1 with matching ACP identity and protocol v1. Only 1.6.1 was probed.

### Managed Axo MCP

Managed launches and reloads consult `agy mcp list` (tested with CLI 1.6.1).
A disabled or conflicting `axo` entry stops launch. Both `session/new` and
`session/load` explicitly supply the configured HTTP endpoint named `axo`
with empty headers, even with a matching saved entry. AGY handles OAuth.
Catalog probes and isolated turns cannot establish managed MCP readiness.

During a managed prompt, an Axo MCP request with distinct `allow_once` and
`reject_once` choices opens an Axo confirmation showing the tool and arguments.
Accept and Decline select the respective opaque option IDs. Unsupported requests,
withdrawal, expiry, cancellation and turn completion grant nothing. Only one
request can wait at a time. The adapter never selects a persistent grant.

For a separately authorized live check, use the same OS user and AGY profile
as the managed app. In interactive AGY, check `/mcp` for `axo` and the
intended endpoint. If missing, the owner can register it with
`agy mcp add --type http axo https://axo.joshvera.dev/mcp` for production
only. Never overwrite an existing entry. The owner completes Authenticate
in [AGY's native UI](https://antigravity.google/docs/mcp/) and checks for
`projects_get`. Keep authorization codes and tokens out of Axo.

### Isolated managed verification

The server test runs the managed launch, prompt and Axo question service in
a private temporary fixture with an empty workspace. The terminal presents
the pending Axo question and resolves its actual ID through the normal
confirmation path. It does not connect to the installed daemon or deliver
a push notification. The live check uses the existing native AGY profile.
Only proceed if the intended profile requires confirmation for every tool.
An existing provider-side grant can bypass ACP and cannot be audited here.

Rehearse with a scripted peer and a synthetic project in a terminal.
Press Return to decline. Without the rehearsal variable this test only
declines.

```sh
AXO_AGY_REHEARSE=interactive cargo test --offline -p axo-server --lib -- \
  --exact agents::agy::verify::offline --nocapture
```

Only after explicit authorization for one real generation, run from an
Axo member or coordinator session with its current `AXO_SESSION_CONTEXT` and the assigned
Axo project UUID. Substitute the UUID below. Cargo's offline flag applies
to dependency resolution. The native AGY process makes live requests.

```sh
AXO_AGY_VERIFY_PROJECT='<assigned UUID>' cargo test --offline -p axo-server --lib -- \
  --ignored --exact agents::agy::verify::live_projects_get --nocapture
```

The owner types the displayed `run_once <project UUID>` within 90 seconds
to authorize a single Helium Medium prompt. When the question appears,
verify the session, `axo/projects_get` and sole `projectId` argument.
Only the owner should type `allow_once <question UUID>`. Any other line
declines. A second question, mismatch, missing confirmation, or 240-second
run timeout fails the check. Never retry an uncertain turn automatically.

Success requires a human confirmation and a matching model-reported project
ID, name and numeric revision. This checks the managed permission round trip.
It cannot independently count remote calls or attest the MCP response.

## Opt-in single turn

Use `antigravity::discover(home).await?.helium_medium(prompt).await` for one
isolated text request. This consumes the installation handle and returns
`Result<String, TurnError>`. Only agy 1.6.1 is enabled on this path. The caller
supplies no workspace, commands, settings, model or account. The ignored smoke
test calls this same API. The ignored preflight stops before sending text.

- Each call creates a private temporary root with a separate empty workspace
  and fresh CLI state. The profile denies file reads and writes, commands,
  unsandboxed execution, URL reads and execution, and MCP. The harness checks
  the directory and profile before dispatch and after shutdown, removes the
  root on return and attempts removal on cancellation. HOME and native Google
  sign-in remain available. These rules depend on the CLI for enforcement.
- The harness requires the exact `g1-ultra-tier` and `Google AI Ultra` pair
  from `session/new`, positive eligibility and an offer of
  `gemini-helium-medium`. It sets `model=gemini-helium` and then
  `thought_level=medium`. It requires accepted selection and matching
  `pi.state` for provider `antigravity` before submitting text.
- Success requires assistant text, `end_turn` and clean shutdown and cleanup.
  `TurnError::NotSent` means dispatch never started. Treat
  `TurnError::Indeterminate`, caller cancellation and process loss as possible
  execution, including when cleanup failed. Never automatically resubmit.
  Each invocation opens one link. There is no durable receipt across calls.

The adapter drains immediately readable ACP frames before sending, refusing
partial frames and excessive backlog. A change can still arrive between the
last read and the write, or remain invisible until the runtime reports input
ready. Profile and workspace checks also cannot prevent concurrent writes.
ACP does not atomically bind model, effort or billing to the prompt. Observed
drift invalidates the link, but cancellation cannot undo usage.

## Offline evidence for independent review

At 1db5cb7b the buffered-drift regression went from a dispatched prompt to
zero sends, including a partial frame. Before 936b7bb7 the low-level fixture
sent text with neither the deny profile nor model selection, even when the
combined model was unavailable. The single-turn fixture now verifies the
profile and order of operations, zero sends on failed prerequisites, cleanup
on cancellation and one dispatch on reply loss or empty completion.
The focused offline suite passed 27 tests with three native tests ignored.
The current entry point has not been exercised with live generation.

## Lower-level harness

`Installed::run` with `command_channel()` remains a general link for adapter
work. `with_fresh_state` redirects storage and restricts inherited environment
variables. Neither alone enforces the full single-turn policy. Acceptance of
a send only confirms writing to stdin. One prompt can run at a time. Frames
and accumulated assistant text are bounded at 4 MiB. Public registration,
UI, supervision, durable transcript storage and recovery remain out of scope.

## Earlier harness review against 1a9f5ea7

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
  quota semantics separately.
  No ACP client tools, grants or MCP servers were supplied. No independent
  audit of provider-internal operations was performed.
- Keep UI/catalog registration gated pending compatibility checks for older
  clients, other CLI versions and Windows.

References: [Google ACP](https://antigravity.google/docs/cli/acp/),
[CLI permissions](https://antigravity.google/docs/permissions/?tab=cli),
[ACP configuration](https://agentclientprotocol.com/protocol/session-config-options)
and [T3 provider setup](https://t3.codes/docs/providers-antigravity).
