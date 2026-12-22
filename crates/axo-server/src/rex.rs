//! Rex runtime owner inside `axod` (RFD0102, Model 2):
//! - Reconciles open Sessions against live Rex blocks on startup without killing any process.
//! - Streams `rex events --json` to detach closed blocks and sync window/Session names.
//! - Spawns/focuses/closes Rex blocks natively for `claude-code`, `agy`, `pi`, and `codex`.
//! - Authenticates auto-adopted blocks via kernel `ppid` ancestry against `rex block call process`.
//! - Bridges `axod hook <claude|agy|codex>` events, including blocking `PermissionRequest`
//!   approvals routed through RFD0029/RFD0060 elicitations.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axo_agent::agy::{AgyApprovalState, AgyPreToolAction};
use axo_agent::discovery::{self, SearchPlaces};
use axo_agent::process::ProcessIdentity;
use axo_ipc::peer::Peer;
use axo_protocol::agent::AgentKind;
use axo_protocol::elicitation::{Asker, ElicitationAction};
use axo_protocol::rpc::{
    self, AdoptSession, AdoptSessionResult, HookEvent, HookEventResult, OpenSessionResult,
    error_code,
};
use axo_protocol::{AttachmentState, SessionId, SessionStatus};
use axo_rex::{
    RexBlockLocation, RexClient, RexServerEvent, RexSessionPreference, valid_user_tab_label,
};
use axo_store::{AdoptedSession, RexAttachment};
use jsonrpc_core::{Error as RpcError, ErrorCode};
use serde_json::{Value, json};

use crate::callers::{caller_process, descends_from, is_the_person, not_that_session};
use crate::core::Core;

/// How long a blocking Claude `PermissionRequest` hook waits for a person's answer before
/// failing safe to Claude's local TUI prompt.
const APPROVAL_HOOK_TIMEOUT: Duration = Duration::from_secs(280);
/// Delay between bracketed paste and Enter when delivering a prompt via `rex send`.
const PASTE_SETTLE: Duration = Duration::from_millis(80);
/// Maximum queued `followUp` / `steer` prompts held per Model 2 Rex Session while busy.
const MAX_FOLLOW_UP_QUEUE: usize = 16;

/// Shared Rex runtime state owned by [`Core`].
#[derive(Default)]
pub(crate) struct RexRuntime {
    client: Mutex<Option<RexClient>>,
    /// Known Rex session labels (`rex_session_id -> label`).
    session_labels: Mutex<HashMap<String, String>>,
    /// Reverse index (`rex_window_id -> SessionId`) for bidirectional rename sync.
    window_to_session: Mutex<HashMap<String, SessionId>>,
    /// Last name pushed in either direction (`SessionId -> name`) to prevent rename ping-pong.
    last_synced_name: Mutex<HashMap<SessionId, String>>,
    /// Active blocking approval hook elicitation per Session (for dismissal on local TUI resolve).
    pending_hook_approvals: Mutex<HashMap<SessionId, String>>,
    /// Per-Session `agy` approval & overlapping-confirmation attention state (from `backup/agy-native-terminal`).
    agy_approvals: Mutex<HashMap<SessionId, AgyApprovalState>>,
    /// Queued `followUp`/`steer` prompts (including OTP supervision wakeups) waiting for `Ready`.
    follow_up_queues: Mutex<HashMap<SessionId, VecDeque<String>>>,
}

impl RexRuntime {
    pub(crate) fn client(&self) -> io::Result<RexClient> {
        let mut guard = self
            .client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(client) = guard.as_ref() {
            return Ok(client.clone());
        }
        let discovered = RexClient::discover()?;
        *guard = Some(discovered.clone());
        Ok(discovered)
    }

    /// Sets an explicit `RexClient` (used by tests with a fake `rex` binary).
    #[cfg(test)]
    pub(crate) fn set_client_for_test(&self, client: RexClient) {
        *self
            .client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(client);
    }

    pub(crate) fn remember_window(&self, window_id: &str, session_id: SessionId) {
        self.window_to_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(window_id.to_owned(), session_id);
    }

    pub(crate) fn forget_session(&self, session_id: SessionId) {
        self.window_to_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, sid| *sid != session_id);
        self.last_synced_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&session_id);
        self.follow_up_queues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&session_id);
    }

    pub(crate) fn enqueue_follow_up(&self, session_id: SessionId, text: String) -> bool {
        let mut queues = self
            .follow_up_queues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let queue = queues.entry(session_id).or_default();
        if queue.len() >= MAX_FOLLOW_UP_QUEUE {
            return false;
        }
        queue.push_back(text);
        true
    }

    pub(crate) fn pop_follow_up(&self, session_id: SessionId) -> Option<String> {
        let mut queues = self
            .follow_up_queues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = queues.get_mut(&session_id).and_then(VecDeque::pop_front);
        if queues.get(&session_id).is_some_and(VecDeque::is_empty) {
            queues.remove(&session_id);
        }
        next
    }

    fn session_label(&self, rex_session_id: &str) -> Option<String> {
        self.session_labels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(rex_session_id)
            .cloned()
    }
}

/// Starts the background `rex events --json` supervisor and startup reconciliation loop.
pub(crate) fn start_event_loop(core: Arc<Core>) {
    tokio::spawn(async move {
        let mut backoff_secs = 1_u64;
        loop {
            if core.stopping.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            let Ok(client) = core.rex.client() else {
                tokio::time::sleep(Duration::from_secs(10)).await;
                continue;
            };
            if let Err(error) = reconcile(&core, &client).await {
                log::debug!("event=rex.reconcile_skipped reason={error}");
            }
            match client.spawn_event_stream() {
                Ok((mut rx, _guard)) => {
                    let mut received_any = false;
                    let mut periodic = tokio::time::interval(Duration::from_secs(10));
                    periodic.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    // Skip the immediate first tick since we just reconciled above.
                    periodic.tick().await;
                    loop {
                        tokio::select! {
                            maybe_event = rx.recv() => {
                                let Some(event) = maybe_event else { break };
                                if core.stopping.load(std::sync::atomic::Ordering::Acquire) {
                                    return;
                                }
                                received_any = true;
                                apply_rex_event(&core, event).await;
                            }
                            _ = periodic.tick() => {
                                if core.stopping.load(std::sync::atomic::Ordering::Acquire) {
                                    return;
                                }
                                let _ = reconcile(&core, &client).await;
                            }
                        }
                    }
                    if received_any {
                        backoff_secs = 1;
                    }
                }
                Err(error) => {
                    log::debug!("event=rex.events_unavailable reason={error}");
                }
            }
            tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
            backoff_secs = (backoff_secs * 2).min(15);
        }
    });
}

/// Reconciles every open Session in SQLite against currently live Rex blocks without killing any
/// process. Live blocks stay `Attached` and register their root PID in `core.rex_blocks`; missing
/// blocks transition to `Detached`.
pub(crate) async fn reconcile(core: &Arc<Core>, client: &RexClient) -> io::Result<()> {
    let rex_sessions = client.list_sessions().await?;
    let mut live_blocks: HashMap<String, (String, Option<String>, Option<String>)> = HashMap::new();
    {
        let mut labels = core
            .rex
            .session_labels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        labels.clear();
        for s in &rex_sessions {
            if let Some(label) = &s.label {
                labels.insert(s.session_id.clone(), label.clone());
            }
        }
    }
    for s in &rex_sessions {
        if let Ok(blocks) = client.list_blocks(&s.session_id).await {
            for b in blocks {
                live_blocks.insert(
                    b.block_id,
                    (s.session_id.clone(), s.label.clone(), b.window_id),
                );
            }
        }
    }

    let open = core.store.call(|db| axo_store::read_open_sessions(db)).await?;
    let mut bound_blocks: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut unbound_sessions: Vec<(SessionId, AgentKind, PathBuf)> = Vec::new();
    for stored in open {
        let Ok(row) = core
            .store
            .call(move |db| axo_store::open_session_row(db, stored.id))
            .await
        else {
            continue;
        };
        let Some(block_id) = row.rex_block_id.clone() else {
            unbound_sessions.push((stored.id, row.agent, row.folder));
            continue;
        };
        if let Some((rex_session_id, rex_session_label, window_id)) = live_blocks.get(&block_id) {
            bound_blocks.insert(block_id.clone());
            if let Some(wid) = window_id {
                core.rex.remember_window(wid, stored.id);
            }
            if let Ok(proc_info) = client.block_process(&block_id).await {
                if let Some(pid) = proc_info.child_pid
                    && let Some(identity) = ProcessIdentity::of(pid)
                {
                    core.rex_blocks.register(identity, block_id.clone(), stored.id);
                }
                if proc_info.exited && proc_info.exit_code.is_some_and(|code| code != 0) {
                    core.publish_rex_status(stored.id, SessionStatus::Unavailable);
                }
            }
            let attachment = RexAttachment {
                block_id: Some(block_id),
                session_id: Some(rex_session_id.clone()),
                session_label: rex_session_label.clone(),
                window_id: window_id.clone(),
            };
            let _ = core
                .store
                .call(move |db| axo_store::set_session_rex_attachment(db, stored.id, &attachment))
                .await;
            ensure_session_transcript_file(core, stored.id).await;
            mirror_session_transcript_async(Arc::clone(core), stored.id, row.agent, None);
        } else {
            core.rex_blocks.unregister_block(&block_id);
            let _ = crate::sessions::close(core, stored.id).await;
            log::info!(
                "event=rex.missing_block_archived session_id={} block_id={block_id}",
                stored.id
            );
        }
    }

    // Discover already-running coding agents in live Rex blocks that are not yet bound to any
    // Axo Session (for example, tabs opened before hooks were installed or outside Axo).
    for (block_id, (rex_session_id, rex_session_label, window_id)) in live_blocks {
        if bound_blocks.contains(&block_id) {
            continue;
        }
        let Ok(proc_info) = client.block_process(&block_id).await else {
            continue;
        };
        if proc_info.exited {
            continue;
        }
        let Some(agent) = detect_agent_from_process(&proc_info) else {
            continue;
        };
        let cwd = proc_info
            .foreground_cwd
            .clone()
            .or_else(|| proc_info.child_cwd.clone())
            .unwrap_or_else(|| core.home.clone());
        let canon_cwd = std::fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());

        // Prefer matching an existing unbound open Session with the same (agent, folder).
        let matched_idx = unbound_sessions.iter().position(|(_, a, f)| {
            *a == agent && std::fs::canonicalize(f).unwrap_or_else(|_| f.clone()) == canon_cwd
        });
        let attachment = RexAttachment {
            block_id: Some(block_id.clone()),
            session_id: Some(rex_session_id.clone()),
            session_label: rex_session_label.clone(),
            window_id: window_id.clone(),
        };
        let session_id = if let Some(idx) = matched_idx {
            let (sid, _, _) = unbound_sessions.remove(idx);
            let att = attachment.clone();
            if core
                .store
                .call(move |db| axo_store::set_session_rex_attachment(db, sid, &att))
                .await
                .is_err()
            {
                continue;
            }
            sid
        } else {
            let conv = format!("rex:{block_id}");
            let default_name = axo_protocol::folder_name(&cwd).unwrap_or_else(|| "Session".into());
            let cwd_owned = cwd.clone();
            let att = attachment.clone();
            let Ok((sid, _)) = core
                .store
                .call(move |db| {
                    axo_store::upsert_adopted_session(
                        db,
                        &AdoptedSession {
                            agent,
                            conversation: &conv,
                            folder: &cwd_owned,
                            name: &default_name,
                            manual_name: None,
                            transcript: None,
                            attachment: &att,
                        },
                    )
                })
                .await
            else {
                continue;
            };
            sid
        };

        if let Some(pid) = proc_info.child_pid
            && let Some(identity) = ProcessIdentity::of(pid)
        {
            core.rex_blocks
                .register(identity, block_id.clone(), session_id);
        }
        if let Some(wid) = &window_id {
            core.rex.remember_window(wid, session_id);
        }
        ensure_session_transcript_file(core, session_id).await;
        core.publish_adopted_session(session_id).await;
        mirror_session_transcript_async(Arc::clone(core), session_id, agent, None);
        log::info!(
            "event=rex.block_discovered session_id={session_id} block_id={block_id} agent={agent}"
        );
    }

    // Any remaining unbound Session has no live Rex block: archive it so open Sessions stay
    // 1:1 with live Rex tabs (its conversation history remains preserved on disk & cloud).
    for (sid, _, _) in unbound_sessions {
        let _ = crate::sessions::close(core, sid).await;
        log::info!("event=rex.unbound_session_archived session_id={sid}");
    }
    Ok(())
}

/// Identifies a known coding agent harness from a live Rex block's foreground or child process.
fn detect_agent_from_process(proc_info: &axo_rex::RexBlockProcess) -> Option<AgentKind> {
    for candidate in [
        proc_info.foreground_name.as_deref(),
        proc_info.child_name.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let lower = candidate.to_ascii_lowercase();
        if lower == "claude" || lower.starts_with("claude-") {
            return Some(AgentKind::ClaudeCode);
        }
        if lower == "codex" || lower.starts_with("codex-") {
            return Some(AgentKind::Codex);
        }
        if lower == "agy" || lower.starts_with("agy-") {
            return Some(AgentKind::Agy);
        }
        if lower == "pi" {
            return Some(AgentKind::Pi);
        }
    }
    None
}

async fn apply_rex_event(core: &Arc<Core>, event: RexServerEvent) {
    match event {
        RexServerEvent::SessionCreated { session_id, label }
        | RexServerEvent::SessionLabelChanged { session_id, label } => {
            {
                let mut labels = core
                    .rex
                    .session_labels
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(l) = &label {
                    labels.insert(session_id.clone(), l.clone());
                } else {
                    labels.remove(&session_id);
                }
            }
            let sid = session_id.clone();
            let lbl = label.clone();
            let _ = core
                .store
                .call(move |db| axo_store::update_rex_session_label(db, &sid, lbl.as_deref()))
                .await;
        }
        RexServerEvent::SessionDestroyed { session_id } => {
            core.rex
                .session_labels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&session_id);
        }
        RexServerEvent::BlockClosed { block_id, .. } => {
            core.rex_blocks.unregister_block(&block_id);
            let bid = block_id.clone();
            if let Ok(Some(session_id)) = core
                .store
                .call(move |db| axo_store::find_open_session_by_rex_block(db, &bid))
                .await
            {
                let _ = crate::sessions::close(core, session_id).await;
                log::info!(
                    "event=rex.block_closed_archived session_id={session_id} block_id={block_id}"
                );
            }
        }
        RexServerEvent::WindowLabelChanged {
            window_id, label, ..
        } => {
            let Some(clean) = valid_user_tab_label(&label) else {
                return;
            };
            let session_id = core
                .rex
                .window_to_session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&window_id)
                .copied();
            let Some(session_id) = session_id else {
                return;
            };
            {
                let mut synced = core
                    .rex
                    .last_synced_name
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if synced.get(&session_id).map(String::as_str) == Some(clean) {
                    return;
                }
                synced.insert(session_id, clean.to_owned());
            }
            if let Ok(name) = rpc::SessionName::parse(clean.to_owned()) {
                let _ = crate::ops::rename(core, session_id, name.as_str().to_owned()).await;
            }
        }
        RexServerEvent::BlockCreated { .. } => {
            let core_probe = Arc::clone(core);
            tokio::spawn(async move {
                for delay_ms in [600_u64, 2_500_u64] {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    if core_probe.stopping.load(std::sync::atomic::Ordering::Acquire) {
                        return;
                    }
                    if let Ok(client) = core_probe.rex.client() {
                        let _ = reconcile(&core_probe, &client).await;
                    }
                }
            });
        }
        RexServerEvent::WindowCreated { .. } | RexServerEvent::WindowClosed { .. } => {}
    }
}

/// Pushes an Axo Session rename to its live Rex window (guarded against ping-pong).
pub(crate) async fn sync_session_rename_to_rex(core: &Arc<Core>, session_id: SessionId, name: &str) {
    {
        let mut synced = core
            .rex
            .last_synced_name
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if synced.get(&session_id).map(String::as_str) == Some(name) {
            return;
        }
        synced.insert(session_id, name.to_owned());
    }
    let Ok(row) = core
        .store
        .call(move |db| axo_store::open_session_row(db, session_id))
        .await
    else {
        return;
    };
    let (Some(rex_session_id), Some(window_id)) = (row.rex_session_id, row.rex_window_id) else {
        return;
    };
    if let Ok(client) = core.rex.client() {
        let _ = client.rename_window(&rex_session_id, &window_id, name).await;
    }
}

/// Closes a Session's live Rex block when archiving (best-effort; never fails archive if Rex is
/// down or the block is already gone).
pub(crate) async fn close_session_rex_block(core: &Core, session_id: SessionId) {
    core.rex_blocks.unregister_session(session_id);
    core.rex.forget_session(session_id);
    let Ok(row) = core
        .store
        .call(move |db| axo_store::open_session_row(db, session_id))
        .await
    else {
        return;
    };
    let (Some(block_id), Some(rex_session_id)) = (row.rex_block_id, row.rex_session_id) else {
        return;
    };
    if let Ok(client) = core.rex.client() {
        if let Err(error) = client.close_block(&rex_session_id, &block_id).await {
            log::debug!(
                "event=rex.archive_close_skipped session_id={session_id} block_id={block_id} reason={error}"
            );
        }
    }
}

/// Builds the native CLI argv to launch or resume `agent` directly inside a Rex block.
pub(crate) fn harness_rex_command(
    core: &Core,
    agent: AgentKind,
    conversation_id: Option<&str>,
    pi_session_file: Option<&Path>,
) -> io::Result<Vec<String>> {
    let places = SearchPlaces::from_environment(agent, &core.home);
    let executable = discovery::find(agent, &places)
        .map_err(|e| io::Error::new(io::ErrorKind::NotFound, e.to_string()))?;
    let exe = executable.to_string_lossy().into_owned();
    let mut cmd = vec![exe];
    match agent {
        AgentKind::ClaudeCode => {
            if let Some(conv) = conversation_id {
                let config_dir = axo_agent::claude::config_directory(&core.home);
                let flag = if axo_agent::claude::transcript_exists(&config_dir, conv) {
                    "--resume"
                } else {
                    "--session-id"
                };
                cmd.push(flag.into());
                cmd.push(conv.to_owned());
            }
        }
        AgentKind::Agy => {
            if let Some(conv) = conversation_id {
                cmd.push("--resume".into());
                cmd.push(conv.to_owned());
            }
        }
        AgentKind::Codex => {
            if let Some(conv) = conversation_id {
                cmd.push("resume".into());
                cmd.push(conv.to_owned());
            }
        }
        AgentKind::Pi => {
            if let Some(file) = pi_session_file {
                cmd.push("--session".into());
                cmd.push(file.to_string_lossy().into_owned());
            }
        }
        AgentKind::OpenCode => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "OpenCode is not supported in Rex-native Model 2 sessions",
            ));
        }
    }
    Ok(cmd)
}

/// Focuses the live Rex block for `session_id`, or spawns a new Rex block resuming its harness
/// conversation if the Session is currently `Detached`.
pub(crate) async fn open_session_in_rex(
    core: &Core,
    session_id: SessionId,
) -> io::Result<OpenSessionResult> {
    let client = core.rex.client()?;
    let row = core
        .store
        .call(move |db| axo_store::open_session_row(db, session_id))
        .await?;

    if let Some(existing_block) = row.rex_block_id.as_deref()
        && let Ok(loc) = client.focus_block(existing_block).await
    {
        register_block_pid(core, &client, &loc.block_id, session_id).await;
        if let Some(wid) = &loc.window_id {
            core.rex.remember_window(wid, session_id);
        }
        let session = core
            .catalog
            .record(session_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "session not in catalog"))?;
        return Ok(OpenSessionResult {
            session,
            rex_block_id: loc.block_id,
            spawned: false,
        });
    }

    // Detached (or stale block): spawn a new Rex block resuming the conversation.
    let conv_id = row
        .agent_conversation
        .clone()
        .or_else(|| (row.agent == AgentKind::ClaudeCode).then(|| session_id.to_string()));
    let command = harness_rex_command(
        core,
        row.agent,
        conv_id.as_deref(),
        row.pi_session_file.as_deref(),
    )?;
    let preferred = row.rex_session_id.as_ref().map(|sid| RexSessionPreference {
        session_id: sid.clone(),
        label: row.rex_session_label.clone(),
    });
    let label = row.manual_name.as_deref().unwrap_or(&row.name);
    let mut env = BTreeMap::new();
    env.insert("AXO_SESSION_ID".into(), session_id.to_string());
    env.insert(
        "AXO_SOCKET".into(),
        core.agent_socket.to_string_lossy().into_owned(),
    );
    let outcome = client
        .spawn_in_session(preferred.as_ref(), &row.folder, Some(label), &env, &command)
        .await?;

    let attachment = RexAttachment {
        block_id: Some(outcome.block_id.clone()),
        session_id: Some(outcome.session_id.clone()),
        session_label: outcome.session_label.clone(),
        window_id: outcome.window_id.clone(),
    };
    let att_store = attachment.clone();
    core.store
        .call(move |db| axo_store::set_session_rex_attachment(db, session_id, &att_store))
        .await?;
    if let Some(wid) = &outcome.window_id {
        core.rex.remember_window(wid, session_id);
    }
    register_block_pid(core, &client, &outcome.block_id, session_id).await;
    let _ = client.focus_block(&outcome.block_id).await;
    core.publish_rex_attachment_change(
        session_id,
        AttachmentState::Attached,
        Some(outcome.block_id.clone()),
        outcome.window_id.clone(),
    );

    let session = core
        .catalog
        .record(session_id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "session not in catalog"))?;
    Ok(OpenSessionResult {
        session,
        rex_block_id: outcome.block_id,
        spawned: true,
    })
}

/// Sends a prompt to a live Rex block via bracketed paste + Enter (state-gated write path).
pub(crate) async fn send_prompt_to_rex_block(
    core: &Core,
    session_id: SessionId,
    text: &str,
) -> io::Result<()> {
    let row = core
        .store
        .call(move |db| axo_store::open_session_row(db, session_id))
        .await?;
    let (block_id, rex_session_id) = match (row.rex_block_id, row.rex_session_id) {
        (Some(b), Some(s)) => (b, s),
        _ => {
            // Wake detached Session by spawning a resuming Rex block first.
            let opened = open_session_in_rex(core, session_id).await?;
            let refreshed = core
                .store
                .call(move |db| axo_store::open_session_row(db, session_id))
                .await?;
            let sid = refreshed
                .rex_session_id
                .ok_or_else(|| io::Error::other("reopened session has no rex_session_id"))?;
            (opened.rex_block_id, sid)
        }
    };
    let client = core.rex.client()?;
    client
        .send_bracketed_paste(&rex_session_id, &block_id, text)
        .await?;
    tokio::time::sleep(PASTE_SETTLE).await;
    client.send_key(&rex_session_id, &block_id, "enter").await
}

/// Stops an active turn in a Rex block by sending Escape.
pub(crate) async fn stop_rex_block_turn(core: &Core, session_id: SessionId) -> io::Result<()> {
    let row = core
        .store
        .call(move |db| axo_store::open_session_row(db, session_id))
        .await?;
    let (Some(block_id), Some(rex_session_id)) = (row.rex_block_id, row.rex_session_id) else {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "session is detached",
        ));
    };
    let client = core.rex.client()?;
    client.send_key(&rex_session_id, &block_id, "escape").await
}

async fn register_block_pid(
    core: &Core,
    client: &RexClient,
    block_id: &str,
    session_id: SessionId,
) -> Option<ProcessIdentity> {
    let proc_info = client.block_process(block_id).await.ok()?;
    let pid = proc_info.child_pid?;
    let identity = ProcessIdentity::of(pid)?;
    core.rex_blocks
        .register(identity, block_id.to_owned(), session_id);
    Some(identity)
}

/// Verifies that a local non-Person `peer` descends from `block_id`'s live root process in Rex
/// (RFD0073). Returns the inspected [`RexBlockLocation`] and root [`ProcessIdentity`].
async fn verify_peer_in_rex_block(
    core: &Arc<Core>,
    peer: &Peer,
    block_id: &str,
) -> Result<(RexBlockLocation, Option<ProcessIdentity>), RpcError> {
    let client = core.rex.client().map_err(|e| RpcError {
        code: ErrorCode::ServerError(error_code::NOT_FOUND),
        message: e.to_string(),
        data: None,
    })?;
    let location = client.inspect_block(block_id).await.map_err(|e| RpcError {
        code: ErrorCode::ServerError(error_code::NOT_FOUND),
        message: format!("Rex block {block_id:?} not found: {e}"),
        data: None,
    })?;
    let root_identity = client
        .block_process(block_id)
        .await
        .ok()
        .and_then(|p| p.child_pid)
        .and_then(ProcessIdentity::of);

    if !is_the_person(peer) {
        let Some(caller) = caller_process(peer) else {
            return Err(not_that_session());
        };
        let Some(root) = root_identity else {
            return Err(not_that_session());
        };
        if !descends_from(caller, root) {
            log::warn!(
                "event=rex.caller_rejected block_id={block_id} caller_pid={} block_root_pid={}",
                caller.pid,
                root.pid
            );
            return Err(not_that_session());
        }
    }
    Ok((location, root_identity))
}

/// Handles `axo.session.adopt` (RFD0102): idempotently registers or rebinds a harness
/// conversation running inside a live Rex block after verifying caller ancestry.
pub(crate) async fn adopt_rex_block(
    core: &Arc<Core>,
    peer: &Peer,
    req: AdoptSession,
) -> Result<AdoptSessionResult, RpcError> {
    if req.conversation_id.trim().is_empty() || req.rex_block_id.trim().is_empty() {
        return Err(RpcError::invalid_params(
            "conversationId and rexBlockId must not be empty",
        ));
    }
    let (location, root_identity) =
        verify_peer_in_rex_block(core, peer, &req.rex_block_id).await?;
    let session_label = core.rex.session_label(&location.session_id);
    let attachment = RexAttachment {
        block_id: Some(location.block_id.clone()),
        session_id: Some(location.session_id.clone()),
        session_label,
        window_id: location.window_id.clone(),
    };
    let default_name = axo_protocol::folder_name(&req.folder).unwrap_or_else(|| "Session".into());
    let agent = req.agent;
    let conv = req.conversation_id.clone();
    let folder = req.folder.clone();
    let manual = req.name.as_ref().map(|n| n.as_str().to_owned());
    let att = attachment.clone();
    let (session_id, created) = core
        .store
        .call(move |db| {
            axo_store::upsert_adopted_session(
                db,
                &AdoptedSession {
                    agent,
                    conversation: &conv,
                    folder: &folder,
                    name: &default_name,
                    manual_name: manual.as_deref(),
                    transcript: None,
                    attachment: &att,
                },
            )
        })
        .await
        .map_err(|e| RpcError {
            code: ErrorCode::InternalError,
            message: e.to_string(),
            data: None,
        })?;

    if let Some(root) = root_identity {
        core.rex_blocks
            .register(root, location.block_id.clone(), session_id);
    }
    if let Some(wid) = &location.window_id {
        core.rex.remember_window(wid, session_id);
    }
    ensure_session_transcript_file(core, session_id).await;
    core.publish_adopted_session(session_id).await;
    mirror_session_transcript_async(Arc::clone(core), session_id, agent, None);
    let session = core
        .catalog
        .record(session_id)
        .ok_or_else(|| RpcError {
            code: ErrorCode::InternalError,
            message: "adopted session missing from catalog".into(),
            data: None,
        })?;
    Ok(AdoptSessionResult { session, created })
}

/// Handles `axo.hook.event` from `axod hook <claude|agy|codex>` (RFD0102).
pub(crate) async fn handle_hook_event(
    core: &Arc<Core>,
    peer: &Peer,
    req: HookEvent,
) -> Result<HookEventResult, RpcError> {
    let agent = match req.harness.as_str() {
        "claude" | "claude-code" => AgentKind::ClaudeCode,
        "agy" => AgentKind::Agy,
        "codex" => AgentKind::Codex,
        other => {
            return Err(RpcError::invalid_params(format!(
                "unsupported hook harness {other:?}"
            )));
        }
    };

    let conv_id = extract_conversation_id(agent, &req.payload);
    let cwd = extract_cwd(&req.payload).unwrap_or_else(|| core.home.clone());
    let event_name = extract_event_name(agent, &req.payload);

    // Resolve or auto-adopt the Session if running inside a Rex block.
    let session_id = if let Some(block_id) = req.rex_block_id.as_deref().filter(|b| !b.is_empty()) {
        let (location, root_identity) = verify_peer_in_rex_block(core, peer, block_id).await?;
        let bid = location.block_id.clone();
        let existing_by_block = core
            .store
            .call(move |db| axo_store::find_open_session_by_rex_block(db, &bid))
            .await
            .ok()
            .flatten();

        let sid = if let Some(conv) = conv_id.as_deref() {
            let session_label = core.rex.session_label(&location.session_id);
            let attachment = RexAttachment {
                block_id: Some(location.block_id.clone()),
                session_id: Some(location.session_id.clone()),
                session_label,
                window_id: location.window_id.clone(),
            };
            let default_name = axo_protocol::folder_name(&cwd).unwrap_or_else(|| "Session".into());
            let conv_owned = conv.to_owned();
            let cwd_owned = cwd.clone();
            let (id, _created) = core
                .store
                .call(move |db| {
                    axo_store::upsert_adopted_session(
                        db,
                        &AdoptedSession {
                            agent,
                            conversation: &conv_owned,
                            folder: &cwd_owned,
                            name: &default_name,
                            manual_name: None,
                            transcript: None,
                            attachment: &attachment,
                        },
                    )
                })
                .await
                .map_err(|e| RpcError {
                    code: ErrorCode::InternalError,
                    message: e.to_string(),
                    data: None,
                })?;
            if let Some(root) = root_identity {
                core.rex_blocks
                    .register(root, location.block_id.clone(), id);
            }
            if let Some(wid) = &location.window_id {
                core.rex.remember_window(wid, id);
            }
            ensure_session_transcript_file(core, id).await;
            core.publish_adopted_session(id).await;
            Some(id)
        } else {
            existing_by_block.or(req.session_id)
        };
        sid
    } else {
        // Outside Rex: only act on an already-known Session if the caller belongs to it.
        crate::callers::session_of(core, peer).or(req.session_id)
    };

    let Some(session_id) = session_id else {
        return Ok(HookEventResult {
            session_id: None,
            response: None,
        });
    };

    // Update live status and dismiss any stale blocking approval when tool/turn progresses.
    match event_name.as_deref() {
        Some("UserPromptSubmit" | "PreInvocation") => {
            core.publish_rex_status(session_id, SessionStatus::Working);
        }
        Some("PostToolUse" | "PostToolUseFailure" | "PostInvocation") => {
            dismiss_pending_hook_approval(core, session_id);
            let native_hint = req
                .payload
                .get("transcript_path")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            mirror_session_transcript_async(Arc::clone(core), session_id, agent, native_hint);
            if agent == AgentKind::Agy {
                if let Some(state) = core
                    .rex
                    .agy_approvals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_mut(&session_id)
                {
                    state.clear_pending();
                }
            }
            core.publish_rex_status(session_id, SessionStatus::Working);
        }
        Some("PreToolUse") if agent == AgentKind::Agy => {
            let action = {
                let mut map = core
                    .rex
                    .agy_approvals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                map.entry(session_id)
                    .or_default()
                    .evaluate_pre_tool_use(&req.payload)
            };
            match action {
                AgyPreToolAction::AskPerson { message, .. } => {
                    core.publish_rex_status(session_id, SessionStatus::NeedsAttention);
                    let outcome = core
                        .questions
                        .ask(
                            core.as_ref(),
                            session_id,
                            &message,
                            Asker::Agent,
                            APPROVAL_HOOK_TIMEOUT,
                        )
                        .await;
                    if let Some(state) = core
                        .rex
                        .agy_approvals
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get_mut(&session_id)
                    {
                        state.clear_pending();
                    }
                    core.publish_rex_status(session_id, SessionStatus::Working);
                    let response = match outcome.map(|o| o.action) {
                        Ok(ElicitationAction::Accept) => Some(json!({ "decision": "auto_approve" })),
                        Ok(ElicitationAction::Decline) => Some(json!({
                            "decision": "deny",
                            "reason": "Axo confirmation was declined."
                        })),
                        Ok(ElicitationAction::Cancel) | Err(_) => None,
                    };
                    return Ok(HookEventResult {
                        session_id: Some(session_id),
                        response,
                    });
                }
                AgyPreToolAction::DeferToAgy => {
                    core.publish_rex_status(session_id, SessionStatus::NeedsAttention);
                    return Ok(HookEventResult {
                        session_id: Some(session_id),
                        response: Some(json!({})),
                    });
                }
                AgyPreToolAction::Deny(body) => {
                    return Ok(HookEventResult {
                        session_id: Some(session_id),
                        response: Some(body),
                    });
                }
            }
        }
        Some("Stop" | "StopFailure" | "agent-turn-complete") => {
            dismiss_pending_hook_approval(core, session_id);
            let native_hint = req
                .payload
                .get("transcript_path")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            mirror_session_transcript_async(Arc::clone(core), session_id, agent, native_hint);
            core.publish_rex_status(session_id, SessionStatus::Ready);
            flush_next_follow_up(Arc::clone(core), session_id);
        }
        Some("Notification") => {
            core.publish_rex_status(session_id, SessionStatus::NeedsAttention);
        }
        Some("PermissionRequest") if agent == AgentKind::ClaudeCode => {
            core.publish_rex_status(session_id, SessionStatus::NeedsAttention);
            let tool = req
                .payload
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let summary = summarize_tool_input(tool, req.payload.get("tool_input"));
            let outcome = core
                .questions
                .ask(
                    core.as_ref(),
                    session_id,
                    &summary,
                    Asker::Agent,
                    APPROVAL_HOOK_TIMEOUT,
                )
                .await;
            core.publish_rex_status(session_id, SessionStatus::Working);
            let response = match outcome.map(|o| o.action) {
                Ok(ElicitationAction::Accept) => Some(json!({
                    "hookSpecificOutput": {
                        "hookEventName": "PermissionRequest",
                        "decision": { "behavior": "allow" }
                    }
                })),
                Ok(ElicitationAction::Decline) => Some(json!({
                    "hookSpecificOutput": {
                        "hookEventName": "PermissionRequest",
                        "decision": {
                            "behavior": "deny",
                            "message": "Denied by the person in Axo."
                        }
                    }
                })),
                // Cancel, timeout, or error → fail safe to Claude's local Rex TUI prompt.
                Ok(ElicitationAction::Cancel) | Err(_) => None,
            };
            return Ok(HookEventResult {
                session_id: Some(session_id),
                response,
            });
        }
        _ => {}
    }

    Ok(HookEventResult {
        session_id: Some(session_id),
        response: None,
    })
}

fn dismiss_pending_hook_approval(core: &Arc<Core>, session_id: SessionId) {
    if let Some(id) = core
        .rex
        .pending_hook_approvals
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&session_id)
    {
        core.questions.cancel(core.as_ref(), &id);
    }
}

/// Ensures a Model 2 Rex Session has a Pi3 mirror transcript path recorded in SQLite and on
/// disk so `relay_host.rs` advertises `has_agent: true` and uploads transcripts for Web/iOS
/// chat and OTP supervision `completed` signals.
async fn ensure_session_transcript_file(core: &Arc<Core>, session_id: SessionId) {
    let Ok(row) = core
        .store
        .call(move |db| axo_store::open_session_row(db, session_id))
        .await
    else {
        return;
    };
    let mirror_path = row
        .pi_session_file
        .clone()
        .unwrap_or_else(|| core.pi_directories.transcripts.join(format!("{session_id}.jsonl")));
    if !mirror_path.exists() {
        let header = axo_agent::transcript::PiHeader {
            session_id: session_id.to_string(),
            timestamp: axo_agent::transcript::rfc3339_utc(row.created_at),
            cwd: row.folder.to_string_lossy().into_owned(),
        };
        let target = mirror_path.clone();
        let _ = tokio::task::spawn_blocking(move || -> io::Result<()> {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if !target.exists() {
                let mut content = header.line();
                content.push('\n');
                std::fs::write(&target, content)?;
            }
            Ok(())
        })
        .await;
    }
    if row.pi_session_file.is_none() {
        let path_for_db = mirror_path.clone();
        if let Ok(true) = core
            .store
            .call(move |db| axo_store::set_session_pi_file(db, session_id, &path_for_db))
            .await
        {
            core.publish_adopted_session(session_id).await;
        }
    }
}

/// Delivers the next queued `followUp` / `steer` prompt (such as an OTP supervision wakeup)
/// once a Model 2 Rex Session transitions to `Ready`.
fn flush_next_follow_up(core: Arc<Core>, session_id: SessionId) {
    let Some(next) = core.rex.pop_follow_up(session_id) else {
        return;
    };
    tokio::spawn(async move {
        match send_prompt_to_rex_block(&core, session_id, &next).await {
            Ok(()) => {
                core.publish_rex_status(session_id, SessionStatus::Working);
                log::info!("event=rex.follow_up_flushed session_id={session_id}");
            }
            Err(error) => {
                log::warn!(
                    "event=rex.follow_up_flush_failed session_id={session_id} reason={error}"
                );
            }
        }
    });
}

/// Converts a Rex-hosted harness's native transcript (Claude Code JSONL, Codex rollout, or
/// `agy` transcript) into the Session's Pi3 mirror file so the cloud relay uploads it to
/// Web/iOS and OTP supervision detects `completed` turns.
fn mirror_session_transcript_async(
    core: Arc<Core>,
    session_id: SessionId,
    agent: AgentKind,
    native_path_hint: Option<PathBuf>,
) {
    if !matches!(
        agent,
        AgentKind::ClaudeCode | AgentKind::Codex | AgentKind::Agy
    ) {
        return;
    }
    tokio::spawn(async move {
        let Ok(row) = core
            .store
            .call(move |db| axo_store::open_session_row(db, session_id))
            .await
        else {
            return;
        };
        let mirror_path = row
            .pi_session_file
            .clone()
            .unwrap_or_else(|| core.pi_directories.transcripts.join(format!("{session_id}.jsonl")));
        let header = axo_agent::transcript::PiHeader {
            session_id: session_id.to_string(),
            timestamp: axo_agent::transcript::rfc3339_utc(row.created_at),
            cwd: row.folder.to_string_lossy().into_owned(),
        };
        let home = core.home.clone();
        let conv = row.agent_conversation.clone();
        let folder = row.folder.clone();
        let created_at = row.created_at;
        let target = mirror_path.clone();
        let converted = tokio::task::spawn_blocking(move || -> io::Result<bool> {
            let lines = match agent {
                AgentKind::Agy => {
                    let Some(conv_id) = conv.as_deref() else {
                        return Ok(false);
                    };
                    match axo_agent::agy::transcript::pi_lines_for_conversation(
                        &home, conv_id, &header, created_at,
                    )? {
                        Some(lines) => lines,
                        None => return Ok(false),
                    }
                }
                AgentKind::ClaudeCode => {
                    let path = native_path_hint.or_else(|| {
                        conv.as_deref()
                            .and_then(|c| discover_claude_transcript(&home, c))
                    });
                    let Some(native_path) = path else {
                        return Ok(false);
                    };
                    let native = std::fs::read_to_string(&native_path)?;
                    axo_agent::transcript::pi_lines(AgentKind::ClaudeCode, &native, &header)?
                }
                AgentKind::Codex => {
                    let path = native_path_hint.or_else(|| {
                        discover_codex_rollout(&home, conv.as_deref(), &folder)
                    });
                    let Some(native_path) = path else {
                        return Ok(false);
                    };
                    let native = std::fs::read_to_string(&native_path)?;
                    axo_agent::transcript::pi_lines(AgentKind::Codex, &native, &header)?
                }
                AgentKind::Pi | AgentKind::OpenCode => return Ok(false),
            };
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            axo_agent::transcript::write_if_changed(&target, &lines)
        })
        .await;
        if let Ok(Ok(true)) = converted {
            let now = axo_store::unix_timestamp();
            let _ = core
                .store
                .call(move |db| axo_store::record_session_message(db, session_id, now))
                .await;
            core.publish_adopted_session(session_id).await;
        }
    });
}

fn discover_claude_transcript(home: &Path, conversation: &str) -> Option<PathBuf> {
    if conversation.starts_with("rex:") || conversation.contains('/') || conversation.contains('\\') {
        return None;
    }
    let projects = axo_agent::claude::config_directory(home).join("projects");
    let filename = format!("{conversation}.jsonl");
    let entries = std::fs::read_dir(projects).ok()?;
    for entry in entries.flatten() {
        let candidate = entry.path().join(&filename);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn discover_codex_rollout(
    home: &Path,
    conversation: Option<&str>,
    folder: &Path,
) -> Option<PathBuf> {
    let sessions_dir = home.join(".codex").join("sessions");
    if !sessions_dir.is_dir() {
        return None;
    }
    let thread_id = conversation.filter(|c| !c.starts_with("rex:") && !c.is_empty());
    let canon_folder = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());

    // Collect recent rollout-*.jsonl files across ~/.codex/sessions/YYYY/MM/DD, newest mtime first.
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let years = std::fs::read_dir(&sessions_dir).ok()?;
    for year in years.flatten() {
        let Ok(months) = std::fs::read_dir(year.path()) else {
            continue;
        };
        for month in months.flatten() {
            let Ok(days) = std::fs::read_dir(month.path()) else {
                continue;
            };
            for day in days.flatten() {
                let Ok(files) = std::fs::read_dir(day.path()) else {
                    continue;
                };
                for file in files.flatten() {
                    let path = file.path();
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if !name.starts_with("rollout-") || !name.ends_with(".jsonl") {
                        continue;
                    }
                    if let Some(tid) = thread_id
                        && name.contains(tid)
                    {
                        return Some(path);
                    }
                    if let Ok(meta) = file.metadata()
                        && let Ok(mtime) = meta.modified()
                    {
                        candidates.push((mtime, path));
                    }
                }
            }
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, path) in candidates.into_iter().take(64) {
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let mut reader = io::BufReader::new(file);
        let mut first_line = String::new();
        if io::BufRead::read_line(&mut reader, &mut first_line).is_err() {
            continue;
        }
        let Ok(meta) = serde_json::from_str::<Value>(&first_line) else {
            continue;
        };
        if meta.get("type").and_then(Value::as_str) != Some("session_meta") {
            continue;
        }
        if let Some(tid) = thread_id
            && meta["payload"]["id"].as_str() == Some(tid)
        {
            return Some(path);
        }
        if thread_id.is_none()
            && let Some(cwd) = meta["payload"]["cwd"].as_str()
        {
            let rollout_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| PathBuf::from(cwd));
            if rollout_cwd == canon_folder {
                return Some(path);
            }
        }
    }
    None
}

fn extract_conversation_id(agent: AgentKind, payload: &Value) -> Option<String> {
    let keys: &[&str] = match agent {
        AgentKind::ClaudeCode => &["session_id", "sessionId"],
        AgentKind::Agy => &["conversationId", "conversation_id"],
        AgentKind::Codex => &["thread-id", "thread_id", "threadId"],
        AgentKind::Pi | AgentKind::OpenCode => &["session_id", "sessionId"],
    };
    keys.iter()
        .find_map(|k| payload.get(*k).and_then(Value::as_str))
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
}

fn extract_cwd(payload: &Value) -> Option<PathBuf> {
    ["cwd", "workspace", "workingDirectory"]
        .iter()
        .find_map(|k| payload.get(*k).and_then(Value::as_str))
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
}

fn extract_event_name(agent: AgentKind, payload: &Value) -> Option<String> {
    let keys: &[&str] = match agent {
        AgentKind::ClaudeCode => &["hook_event_name", "event"],
        AgentKind::Agy => &["hookEventName", "event", "hook_event_name"],
        AgentKind::Codex => &["type", "event", "hook_event_name"],
        AgentKind::Pi | AgentKind::OpenCode => &["event", "type"],
    };
    keys.iter()
        .find_map(|k| payload.get(*k).and_then(Value::as_str))
        .map(ToOwned::to_owned)
}

fn summarize_tool_input(tool: &str, input: Option<&Value>) -> String {
    let detail = input
        .and_then(|v| {
            v.get("command")
                .or_else(|| v.get("file_path"))
                .or_else(|| v.get("path"))
                .or_else(|| v.get("url"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .or_else(|| {
                    let s = v.to_string();
                    (s != "{}" && s != "null").then_some(s)
                })
        })
        .unwrap_or_default();
    let mut message = if detail.is_empty() {
        format!("Allow Claude Code to run {tool}?")
    } else {
        format!("Allow Claude Code to run {tool}?\n\n{detail}")
    };
    if message.len() > 400 {
        message.truncate(397);
        message.push_str("...");
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    use crate::test_support::Fixture;
    use axo_protocol::elicitation::{ElicitationAnswer, Reply};

    fn write_fake_rex(dir: &Path, log_file: &Path, child_pid: u32) -> RexClient {
        let script = dir.join("fake-rex");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
echo "$@" >> "{log}"
case "$1 $2" in
  "session ls")
    echo '{{"sessions":[{{"session_id":"session:work","label":"work"}}]}}'
    ;;
  "block ls")
    echo '{{"blocks":[{{"block_id":"block:live","window_id":"window:1","placement":"placed"}}]}}'
    ;;
  "block inspect")
    echo '{{"session_id":"session:work","block":{{"window_id":"window:1"}}}}'
    ;;
  "block call")
    echo '{{"last_exit":null,"child":{{"pid":{pid},"name":"claude","cwd":"{cwd}"}},"foreground":{{"pid":{pid}}}}}'
    ;;
  "window new")
    echo '{{"window_id":"window:reopened","block_ids":["block:reopened"]}}'
    ;;
  "client ls")
    echo '{{"clients":[]}}'
    ;;
  *)
    exit 0
    ;;
esac
"#,
                log = log_file.display(),
                pid = child_pid,
                cwd = dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        RexClient::new(script)
    }

    #[tokio::test]
    async fn model2_hook_adopt_blocking_approval_detach_reopen_and_archive_close_block() {
        let fixture = Fixture::new().await;
        let log_file = fixture.directory.join("rex-calls.log");
        let client = write_fake_rex(&fixture.directory, &log_file, std::process::id());
        fixture.core.rex.set_client_for_test(client);

        // 1. Auto-adopt via Claude SessionStart hook inside Rex block.
        let adopted = handle_hook_event(
            &fixture.core,
            &Peer::Relay,
            HookEvent {
                harness: "claude".into(),
                rex_block_id: Some("block:live".into()),
                session_id: None,
                payload: json!({
                    "hook_event_name": "SessionStart",
                    "session_id": "claude-conv-1",
                    "cwd": fixture.directory.to_string_lossy(),
                }),
            },
        )
        .await
        .unwrap();
        let sid = adopted.session_id.expect("session adopted");
        let rec = fixture.core.catalog.record(sid).expect("in catalog");
        assert_eq!(rec.agent, AgentKind::ClaudeCode);
        assert_eq!(rec.attachment, Some(AttachmentState::Attached));
        assert_eq!(rec.rex_block_id.as_deref(), Some("block:live"));

        // Concurrent/duplicate hook is idempotent.
        let adopted2 = handle_hook_event(
            &fixture.core,
            &Peer::Relay,
            HookEvent {
                harness: "claude".into(),
                rex_block_id: Some("block:live".into()),
                session_id: None,
                payload: json!({
                    "hook_event_name": "UserPromptSubmit",
                    "session_id": "claude-conv-1",
                    "cwd": fixture.directory.to_string_lossy(),
                }),
            },
        )
        .await
        .unwrap();
        assert_eq!(adopted2.session_id, Some(sid));
        assert_eq!(
            fixture.core.catalog.record(sid).unwrap().status,
            SessionStatus::Working
        );

        // 2. Blocking PermissionRequest hook -> person accepts -> allow JSON returned.
        let core_for_hook = Arc::clone(&fixture.core);
        let hook_task = tokio::spawn(async move {
            handle_hook_event(
                &core_for_hook,
                &Peer::Relay,
                HookEvent {
                    harness: "claude".into(),
                    rex_block_id: Some("block:live".into()),
                    session_id: Some(sid),
                    payload: json!({
                        "hook_event_name": "PermissionRequest",
                        "session_id": "claude-conv-1",
                        "tool_name": "Bash",
                        "tool_input": { "command": "cargo test" },
                    }),
                },
            )
            .await
            .unwrap()
        });
        let elicitation = loop {
            if let Some(q) = fixture.core.questions.pending().into_iter().next() {
                break q;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(elicitation.session_id, sid);
        fixture
            .core
            .questions
            .resolve(
                fixture.core.as_ref(),
                &elicitation.id,
                ElicitationAnswer::Accept,
                Reply::default(),
            )
            .unwrap();
        let approval_result = hook_task.await.unwrap();
        assert_eq!(
            approval_result.response.unwrap()["hookSpecificOutput"]["decision"]["behavior"],
            "allow"
        );

        // 3. BlockClosed event archives the Session (Rex is the source of truth for open tabs),
        // preserving its conversation history on disk.
        apply_rex_event(
            &fixture.core,
            RexServerEvent::BlockClosed {
                session_id: "session:work".into(),
                block_id: "block:live".into(),
            },
        )
        .await;
        assert!(!fixture.core.catalog.contains(sid));

        // 4. Re-adopting a new Rex block and archiving from Axo closes the live Rex block.
        let adopted_again = handle_hook_event(
            &fixture.core,
            &Peer::Relay,
            HookEvent {
                harness: "claude".into(),
                rex_block_id: Some("block:live".into()),
                session_id: None,
                payload: json!({
                    "hook_event_name": "SessionStart",
                    "session_id": "claude-conv-2",
                    "cwd": fixture.directory.to_string_lossy(),
                }),
            },
        )
        .await
        .unwrap();
        let sid2 = adopted_again.session_id.expect("second session adopted");
        crate::sessions::close(&fixture.core, sid2).await.unwrap();
        assert!(!fixture.core.catalog.contains(sid2));
        let calls = std::fs::read_to_string(&log_file).unwrap();
        assert!(calls.contains("block close -s session:work block:live"));
    }

    #[tokio::test]
    async fn supervision_follow_up_queues_while_working_and_flushes_on_stop_with_pi_mirror() {
        let fixture = Fixture::new().await;
        let log_file = fixture.directory.join("rex-supervision.log");
        let client = write_fake_rex(&fixture.directory, &log_file, std::process::id());
        fixture.core.rex.set_client_for_test(client);

        // Adopt a Claude session in Rex and mark it Working.
        let adopted = handle_hook_event(
            &fixture.core,
            &Peer::Relay,
            HookEvent {
                harness: "claude".into(),
                rex_block_id: Some("block:live".into()),
                session_id: None,
                payload: json!({
                    "hook_event_name": "UserPromptSubmit",
                    "session_id": "claude-sup-1",
                    "cwd": fixture.directory.to_string_lossy(),
                }),
            },
        )
        .await
        .unwrap();
        let sid = adopted.session_id.expect("session adopted");
        let rec = fixture.core.catalog.record(sid).expect("in catalog");
        // Model 2 sessions must advertise pi_session_file so relay_host sets has_agent=true.
        assert!(rec.pi_session_file.is_some());
        assert!(rec.has_agent());
        assert!(rec.pi_session_file.as_ref().unwrap().is_file());
        assert_eq!(rec.status, SessionStatus::Working);

        // Send a supervision followUp while Working -> queued, NOT pasted yet.
        let accepted = crate::sessions::prompt(
            &fixture.core,
            crate::session::prompts::Outgoing {
                session_id: sid,
                text: rpc::PromptText::parse("[Supervision: completed] worker finished".into())
                    .unwrap(),
                delivery: rpc::PromptDelivery::FollowUp,
                origin: crate::session::prompts::Origin::Person,
            },
            None,
            Vec::new(),
            Duration::ZERO,
        )
        .await
        .unwrap();
        assert!(accepted.accepted);
        assert!(accepted.queued);
        let calls_before = std::fs::read_to_string(&log_file).unwrap_or_default();
        assert!(!calls_before.contains("[Supervision: completed]"));

        // Stop hook arrives -> status transitions Ready, queued supervision wakeup flushes via rex send.
        handle_hook_event(
            &fixture.core,
            &Peer::Relay,
            HookEvent {
                harness: "claude".into(),
                rex_block_id: Some("block:live".into()),
                session_id: Some(sid),
                payload: json!({
                    "hook_event_name": "Stop",
                    "session_id": "claude-sup-1",
                    "cwd": fixture.directory.to_string_lossy(),
                }),
            },
        )
        .await
        .unwrap();

        // Wait briefly for the spawned followUp flush task to execute `rex send`.
        let mut flushed = false;
        for _ in 0..30 {
            let calls_after = std::fs::read_to_string(&log_file).unwrap_or_default();
            if calls_after.contains("[Supervision: completed] worker finished")
                && calls_after.contains("send-key")
            {
                flushed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(flushed, "queued followUp should flush to Rex block on Stop");
    }
}
