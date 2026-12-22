//! Translate native AGY events into Axo's normal command and transcript contracts.
//! Status is readiness only. A paste is never an acknowledgement, and idle is never a reply.
use crate::antigravity::terminal::{
    Selection,
    approval::{Approvals, Decision},
    hooks::{self, Hooks},
    transcript,
};
use crate::antigravity::{NAME, Pending, indeterminate, managed::Log};
use crate::channel::{Action, LinkRequests, Request};
use crate::vocabulary::{self as events, Emitted};
use crate::{
    AgentEvent,
    CommandResult::{Accepted, Rejected},
    QueuedDelivery, RejectReason,
};
use axo_protocol::commands::CommandId;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

struct Cancellation {
    reply: tokio::sync::oneshot::Sender<io::Result<crate::CommandResult>>,
    deadline: Instant,
}

struct Active {
    inputs: Vec<String>,
    command: Option<CommandId>,
    cancelling: Option<Cancellation>,
}

impl Active {
    fn last_input(&self) -> Option<&str> {
        self.inputs.last().map(String::as_str)
    }
}

// Leave time for the daemon to receive the result before its five second command timeout.
const RECEIPT_LIMIT: Duration = Duration::from_secs(4);
const IDLE_GRACE: Duration = Duration::from_secs(2);
// A restored CLI can advertise its default for several seconds before
// applying the saved selection. Never paste while that state is provisional.
const INITIAL_MODEL_GRACE: Duration = Duration::from_secs(15);

pub struct Link {
    pub id: String,
    selection: Selection,
    log: Log,
    hooks: Hooks,
    terminal: Arc<OwnedFd>,
    ready: bool,
    bound: bool,
    queue: VecDeque<Pending>,
    sent: Option<(Pending, Instant)>,
    active: Option<Active>,
    reconcile_by: Option<Instant>,
    after_stop: Option<Instant>,
    brief: Option<String>,
    approvals: Approvals,
    terminal_prompt: bool,
}

impl Link {
    pub(super) fn new(
        id: String,
        selection: Selection,
        log: Log,
        hooks: Hooks,
        terminal: OwnedFd,
        ask: crate::antigravity::permission::Ask,
    ) -> Self {
        Self {
            id,
            selection,
            log,
            hooks,
            terminal: Arc::new(terminal),
            ready: false,
            bound: false,
            queue: VecDeque::new(),
            sent: None,
            active: None,
            reconcile_by: None,
            after_stop: None,
            brief: None,
            approvals: Approvals::new(ask),
            terminal_prompt: false,
        }
    }

    pub async fn run(
        mut self,
        mut requests: LinkRequests,
        mut report: impl FnMut(AgentEvent) -> bool + Send,
    ) -> io::Result<()> {
        // A workspace trust prompt may precede the first status. Never wait
        // forever for an absent CLI or an unrecognized status line.
        let bind_by = Instant::now() + Duration::from_secs(60);
        let stream_id = axo_protocol::new_uuid_v4()?;
        let mut sequence = 0;
        let id = self.id.clone();
        let mut publish = |event: Option<Emitted>| {
            let message = match event {
                None => AgentEvent::Bound {
                    agent_session_id: id.clone(),
                },
                Some(event) => {
                    sequence += 1;
                    AgentEvent::Event {
                        agent_session_id: id.clone(),
                        stream_id: stream_id.clone(),
                        sequence,
                        name: event.name.into(),
                        data: event.data,
                    }
                }
            };
            if report(message) {
                Ok(())
            } else {
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            }
        };
        loop {
            let cancelling = self.active.as_ref().and_then(|a| a.cancelling.as_ref());
            let deadline = [
                (!self.bound).then_some(bind_by),
                self.sent.as_ref().map(|(_, at)| *at),
                cancelling.map(|c| c.deadline),
                self.reconcile_by,
                self.after_stop.filter(|_| !self.queue.is_empty()),
            ]
            .into_iter()
            .flatten()
            .min();
            tokio::select! {
                biased;
                _ = async { if let Some(at) = deadline { tokio::time::sleep_until(at).await } },
                    if deadline.is_some() => {
                        if !self.bound {
                            return Err(io::Error::new(io::ErrorKind::TimedOut,
                                "AGY did not confirm the selected conversation, model and effort"));
                        }
                        return Err(indeterminate());
                    }
                socket = self.hooks.accept() => {
                    let mut socket = socket?;
                    let frame = hooks::read(&mut socket).await?;
                    if frame["hookEventName"]=="PreToolUse" {
                        let input = self.active.as_ref()
                            .filter(|turn| turn.cancelling.is_none())
                            .and_then(Active::last_input);
                        self.approvals.request(socket, &frame, &self.id, &self.selection.cli_id, input).await?;
                        // A valid pending question is positive evidence of work.
                        // The human response has its own deadline.
                        if self.approvals.pending() {
                            self.ready = false;
                            self.reconcile_by = None;
                        }
                        continue;
                    }
                    let output = self.event(&frame, &mut publish).await;
                    match output {
                        Ok(value) => hooks::respond(socket, value).await?,
                        Err(error) => {
                            if frame["hookEventName"] == "PreInvocation" {
                                let _ = hooks::respond(socket, blocked()).await;
                            }
                            return Err(error);
                        }
                    }
                }
                request = requests.0.recv() => {
                    let Some(request) = request else { return Ok(()) };
                    if self.request(request).await? { return Ok(()) }
                }
                decision = self.approvals.wait() => self.approvals.resolve(decision).await,
            }
            if self.ready
                && self.active.is_none()
                && self.sent.is_none()
                && let Some(pending) = self.queue.pop_front()
            {
                if pending
                    .reply
                    .as_ref()
                    .is_some_and(|reply| reply.is_closed())
                {
                    continue;
                }
                self.ready = false;
                let mut bytes = crate::claude::paste(&pending.text);
                bytes.push(b'\r');
                self.sent = Some((pending, Instant::now() + RECEIPT_LIMIT));
                self.write(bytes).await.map_err(|_| indeterminate())?;
            }
        }
    }

    async fn write(&mut self, bytes: Vec<u8>) -> io::Result<()> {
        let fd = Arc::clone(&self.terminal);
        tokio::task::spawn_blocking(move || {
            axo_pty::process::write_all(fd.as_raw_fd(), &bytes, Duration::from_secs(2))
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn request(&mut self, request: Request) -> io::Result<bool> {
        use RejectReason::{Busy, Idle, Invalid, Stale, Unavailable};
        if request.reply.is_closed() {
            return Ok(false);
        }
        let result = match request.action {
            Action::Shutdown => {
                self.approvals.resolve(Decision::Cancelled).await;
                let _ = request.reply.send(Ok(Accepted));
                return Ok(true);
            }
            Action::SetModel {
                model,
                thinking_level,
            } => {
                if !self.ready || self.active.is_some() || self.sent.is_some() {
                    Rejected(Busy)
                } else if (model.is_some() || thinking_level.is_some())
                    && model
                        .is_none_or(|(provider, id)| provider == NAME && id == self.selection.model)
                    && thinking_level.is_none_or(|level| level == self.selection.effort.as_str())
                {
                    Accepted
                } else {
                    Rejected(Invalid)
                }
            }
            Action::Send {
                text,
                delivery,
                command_id,
                attachments,
            } => {
                let busy = self.active.is_some() || self.sent.is_some() || !self.queue.is_empty();
                if !self.bound {
                    Rejected(Unavailable)
                } else if !attachments.is_empty()
                    || !crate::antigravity::terminal::valid_input(&text)
                    || !matches!(
                        delivery,
                        None | Some(QueuedDelivery::Turn | QueuedDelivery::FollowUp)
                    )
                {
                    Rejected(Invalid)
                } else if command_id
                    .as_ref()
                    .is_some_and(|key| self.log.seen.contains(key))
                {
                    Rejected(Stale)
                } else if (busy && delivery != Some(QueuedDelivery::FollowUp))
                    || (!busy && !self.ready && self.after_stop.is_none())
                    || self.queue.len() >= 32
                {
                    Rejected(Busy)
                } else {
                    let reply = if busy {
                        // Accepted into the local queue. Only PreInvocation can acknowledge delivery.
                        if request.reply.send(Ok(Accepted)).is_err() {
                            return Ok(false);
                        }
                        None
                    } else {
                        Some(request.reply)
                    };
                    self.log.seen.extend(command_id.iter().cloned());
                    self.queue.push_back(Pending {
                        text,
                        command: command_id,
                        reply,
                    });
                    return Ok(false);
                }
            }
            Action::Stop(ref target)
                if self.queue.iter().any(|p| {
                    p.command
                        .as_ref()
                        .is_some_and(|id| target.command_ids().contains(id))
                }) =>
            {
                self.queue.retain(|p| {
                    !p.command
                        .as_ref()
                        .is_some_and(|id| target.command_ids().contains(id))
                });
                Accepted
            }
            Action::Stop(target)
                if self.active.as_ref().is_none_or(|a| {
                    a.command
                        .as_ref()
                        .is_none_or(|id| !target.command_ids().contains(id))
                }) =>
            {
                Rejected(if self.active.is_some() { Stale } else { Idle })
            }
            Action::Cancel | Action::Stop(_) if self.active.is_some() => {
                let active = self.active.as_mut().ok_or_else(indeterminate)?;
                if active.cancelling.is_some() {
                    Rejected(Busy)
                } else {
                    active.cancelling = Some(Cancellation {
                        reply: request.reply,
                        deadline: Instant::now() + RECEIPT_LIMIT,
                    });
                    self.approvals.resolve(Decision::Cancelled).await;
                    self.write(vec![3]).await?;
                    return Ok(false);
                }
            }
            Action::Cancel | Action::Stop(_) => Rejected(Idle),
            Action::ResumeTurn => Rejected(Unavailable),
        };
        let _ = request.reply.send(Ok(result));
        Ok(false)
    }

    async fn event(
        &mut self,
        frame: &Value,
        publish: &mut impl FnMut(Option<Emitted>) -> io::Result<()>,
    ) -> io::Result<Value> {
        let Some(kind) = frame.get("hookEventName") else {
            let selected = frame["conversation_id"] == self.id
                && frame["model"]["id"] == self.selection.label
                && frame["model"]["effort"] == self.selection.effort.as_str();
            let confirmation_pending =
                selected && !self.approvals.pending() && frame["tool_confirmation_pending"] == true;
            if confirmation_pending && !self.terminal_prompt {
                self.terminal_prompt = true;
                self.reconcile_by = None;
                publish(Some(events::prompt_start("approval")))?;
            } else if !confirmation_pending && self.terminal_prompt {
                self.terminal_prompt = false;
                publish(Some(events::prompt_end("approval")))?;
            }
            self.ready = selected
                && !self.approvals.pending()
                && frame["agent_state"] == "idle"
                && frame
                    .get("tool_confirmation_pending")
                    .is_none_or(|p| p == false)
                && frame.get("pending_input_count").is_none_or(|p| p == 0);
            if !self.bound {
                // The first sampled idle status can show a transient default.
                // Repeated mismatches must not keep queued work alive forever.
                if selected {
                    self.reconcile_by = None;
                } else if frame["agent_state"] == "idle" {
                    self.reconcile_by
                        .get_or_insert(Instant::now() + INITIAL_MODEL_GRACE);
                }
            }
            if self.ready {
                self.after_stop = None;
                // A missing Stop cannot be synthesized from sampled idle status.
                if self.active.is_some() {
                    self.reconcile_by.get_or_insert(Instant::now() + IDLE_GRACE);
                }
            } else if confirmation_pending {
                // A live terminal prompt (e.g. run_command) is positive evidence
                // that AGY is blocked waiting for human input in the terminal.
                self.reconcile_by = None;
            } else if selected && frame["agent_state"] == "working" && self.active.is_some() {
                // A sampled idle state or incomplete Stop can precede further
                // work. Continuing activity cannot extend a cancellation.
                self.reconcile_by = None;
            } else if self.bound && !selected {
                self.after_stop = None;
                self.approvals.resolve(Decision::Cancelled).await;
                if self.active.is_some() || self.sent.is_some() || !self.queue.is_empty() {
                    self.reconcile_by.get_or_insert(Instant::now() + IDLE_GRACE);
                }
            }
            if !self.bound && self.ready {
                if self.log.selected.is_none() {
                    self.log
                        .selected(&self.selection.model, self.selection.effort.as_str())?;
                }
                self.bound = true;
                publish(None)?;
                let model = self.selection.profile();
                publish(Some(events::emit("pi.models", json!({"models":[model]}))))?;
                publish(Some(events::pi_state(
                    NAME,
                    &self.selection.model,
                    self.selection.effort.as_str(),
                )))?;
            }
            return Ok(Value::Null);
        };
        if frame["conversationId"] != self.id {
            // A side conversation must never consume managed input. Independent
            // side questions without a pending paste stay local to the terminal.
            if kind == "PreInvocation" && self.sent.is_some() {
                self.ready = false;
                return Err(indeterminate());
            }
            return Ok(json!({}));
        }
        match kind.as_str() {
            Some("PreInvocation") => {
                if frame["modelName"] != self.selection.cli_id || !self.bound {
                    return Ok(blocked());
                }
                let text = input(frame)?;
                self.ready = false;
                self.after_stop = None;
                if let Some(active) = &mut self.active {
                    if active.cancelling.is_some() {
                        return Ok(blocked());
                    }
                    self.reconcile_by = None;
                    if active.last_input() != Some(text) {
                        if !frame["invocationNum"].as_u64().is_some_and(|n| n > 0) {
                            return Err(indeterminate());
                        }
                        self.approvals.resolve(Decision::Cancelled).await;
                        active.inputs.push(text.to_owned());
                        self.log.steer(text)?;
                        for event in events::whole_message(events::user_message(text)) {
                            publish(Some(event))?;
                        }
                    }
                    return Ok(json!({}));
                }
                let (command, reply) = if let Some((pending, _)) = self.sent.take() {
                    if text != pending.text {
                        return Err(indeterminate());
                    }
                    (pending.command, pending.reply)
                } else {
                    (None, None)
                };
                self.log.record_input(command.as_ref(), text)?;
                self.active = Some(Active {
                    inputs: vec![text.to_owned()],
                    command,
                    cancelling: None,
                });
                publish(Some(events::emit("agent.start", json!({}))))?;
                for event in events::whole_message(events::user_message(text)) {
                    publish(Some(event))?;
                }
                if reply.is_some_and(|r| r.send(Ok(Accepted)).is_err()) {
                    return Err(indeterminate());
                }
                let brief = (self.log.instructions)();
                if self.brief.as_ref() != Some(&brief) {
                    self.brief = Some(brief.clone());
                    return Ok(json!({"injectSteps":[{"systemMessage":{"systemMessage":brief}}]}));
                }
            }
            Some("Stop") if self.active.is_some() => {
                if self.terminal_prompt {
                    self.terminal_prompt = false;
                    publish(Some(events::prompt_end("approval")))?;
                }
                if frame["fullyIdle"] != true {
                    self.approvals.resolve(Decision::Cancelled).await;
                    self.reconcile_by.get_or_insert(Instant::now() + IDLE_GRACE);
                    return Ok(json!({}));
                }
                self.approvals.resolve(Decision::Cancelled).await;
                let active = self.active.take().ok_or_else(indeterminate)?;
                if active.last_input() != Some(input(frame)?)
                    || frame["modelName"] != self.selection.cli_id
                {
                    return Err(indeterminate());
                }
                let reason = match frame["terminationReason"].as_str() {
                    Some("NO_TOOL_CALL") => "end_turn",
                    Some("USER_CANCELED") => "cancelled",
                    Some(
                        "ERROR"
                        | "MAX_INVOCATIONS"
                        | "MAX_FORCED_INVOCATIONS"
                        | "MAX_TOKEN_BUDGET_EXCEEDED"
                        | "TERMINAL_STEP_TYPE"
                        | "TERMINAL_CUSTOM_HOOK"
                        | "INJECTED_RESPONSE",
                    ) => "error",
                    _ => return Err(indeterminate()),
                };
                let path =
                    PathBuf::from(frame["transcriptPath"].as_str().ok_or_else(indeterminate)?);
                let id = self.id.clone();
                let after = self.log.last_step;
                let cli_id = self.selection.cli_id.clone();
                let (step, text) = tokio::task::spawn_blocking(move || {
                    transcript::settle(
                        &path,
                        &id,
                        &cli_id,
                        &active.inputs,
                        after,
                        reason == "end_turn",
                    )
                })
                .await
                .map_err(io::Error::other)??;
                self.log.append(
                    json!({"type":"custom","customType":"axo.agy.nativeStep","data":step}),
                )?;
                self.log.last_step = Some(step);
                let text = text.unwrap_or_default();
                self.log.finish(active.command.as_ref(), &text, reason)?;
                self.reconcile_by = None;
                self.after_stop = (!self.ready).then(|| Instant::now() + IDLE_GRACE);
                if let Some(cancel) = active.cancelling {
                    let _ = cancel.reply.send(Ok(if reason == "cancelled" {
                        Accepted
                    } else {
                        Rejected(RejectReason::Idle)
                    }));
                }
                if !text.is_empty() {
                    for event in events::whole_message(events::assistant_message(&text)) {
                        publish(Some(event))?;
                    }
                }
                publish(Some(events::emit(
                    "agent.settled",
                    json!({"stopReason":reason}),
                )))?;
            }
            _ => {}
        }
        Ok(json!({}))
    }
}

fn input(frame: &Value) -> io::Result<&str> {
    frame["lastUserInput"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(indeterminate)
}

fn blocked() -> Value {
    json!({"terminationBehavior":"terminate","injectSteps":[{"errorMessage":{
        "userMessage":"Axo could not verify this AGY turn. Check the conversation, model and input."
    }}]})
}
