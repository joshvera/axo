//! Managed Antigravity sessions.
mod managed;
mod permission;
pub mod terminal;
use crate::antigravity::permission::Permission;
use axo_protocol::elicitation::ElicitationAction;
pub use managed::{Launch, Session};
#[cfg(test)]
use single_turn::TurnError;
#[cfg(test)]
mod single_turn;
#[cfg(test)]
mod tests;
mod wire;

use crate::channel::Action;
pub use crate::channel::{LinkCommands, LinkRequests, command_channel};
use crate::discovery::{self, AgentVersion, SearchPlaces};
use crate::vocabulary::{self as events, Emitted};
use crate::{AgentEvent, CommandResult, QueuedDelivery, RejectReason};
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use wire::Connection;

pub const NAME: &str = "antigravity";
#[derive(Debug)]
pub struct Installed {
    executable: PathBuf,
    #[cfg(test)]
    state_directory: Option<PathBuf>,
    pub version: AgentVersion,
}

pub async fn discover(home: &Path) -> io::Result<Installed> {
    find(&SearchPlaces::from_environment(crate::AgentKind::Agy, home)).await
}

async fn find(places: &SearchPlaces) -> io::Result<Installed> {
    let discovery::InstalledAgent {
        executable,
        version,
        ..
    } = discovery::discover(crate::AgentKind::Agy, places, discovery::VERSION_TIMEOUT).await?;
    Ok(Installed {
        executable,
        #[cfg(test)]
        state_directory: None,
        version,
    })
}

impl Installed {
    /// Redirect Gemini state, logs and temporary files into a fresh directory.
    /// Retains HOME and native account access. This does not isolate credentials
    /// or confine tools to the workspace. The caller owns directory cleanup.
    #[cfg(test)]
    fn with_fresh_state(mut self, directory: &Path) -> io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(directory)?;
        self.state_directory = Some(directory.canonicalize()?);
        Ok(self)
    }

    pub fn executable(&self) -> &Path {
        &self.executable
    }

    /// Initialize only. No session, authentication request or generation.
    pub async fn probe(&self) -> io::Result<Value> {
        let mut connection = Connection::spawn(self, &std::env::current_dir()?)?;
        let result = connection.initialize(self.version).await;
        connection.close().await?;
        result
    }

    #[cfg(test)]
    async fn run(
        &self,
        cwd: &Path,
        requests: LinkRequests,
        mut report: impl FnMut(AgentEvent) -> bool + Send,
    ) {
        if let Err(error) = self
            .follow(cwd, requests, &mut report, &mut || Ok(()))
            .await
        {
            report(AgentEvent::LinkFailed {
                reason: error.to_string(),
            });
        }
    }

    #[cfg(test)]
    async fn follow(
        &self,
        cwd: &Path,
        requests: LinkRequests,
        report: &mut (impl FnMut(AgentEvent) -> bool + Send),
        before_dispatch: &mut (impl FnMut() -> io::Result<()> + Send),
    ) -> io::Result<()> {
        let cwd = cwd.canonicalize()?;
        let mut connection = Connection::spawn(self, &cwd)?;
        let outcome = async {
            let caps = connection.initialize(self.version).await?;
            let session = connection.open(&cwd, None, &caps, None).await?;
            connection
                .follow(
                    &session,
                    caps["sessionCapabilities"]["close"].is_object(),
                    requests,
                    report,
                    before_dispatch,
                    None,
                )
                .await
        }
        .await;
        let closed = connection.close().await;
        outcome.and(closed)
    }
}

impl Connection {
    async fn follow(
        &mut self,
        session: &str,
        close: bool,
        requests: LinkRequests,
        report: &mut (impl FnMut(AgentEvent) -> bool + Send),
        before_dispatch: &mut (impl FnMut() -> io::Result<()> + Send),
        log: Option<&mut managed::Log>,
    ) -> io::Result<()> {
        let bound = report(AgentEvent::Bound {
            agent_session_id: session.to_owned(),
        });
        let stream_id = axo_protocol::new_uuid_v4()?;
        let mut sequence = 0;
        let mut publish = |event: Emitted| {
            sequence += 1;
            report(AgentEvent::Event {
                agent_session_id: session.to_owned(),
                stream_id: stream_id.clone(),
                sequence,
                name: event.name.into(),
                data: event.data,
            })
        };
        let mut reported = bound;
        if log.is_some() {
            reported &= publish(events::emit("pi.models", json!({"models":self.models()})));
            if let Some((model, level)) = self.current() {
                reported &= publish(events::pi_state(NAME, model, level));
            }
        }
        #[cfg(test)]
        if log.is_none()
            && let Some(plan) = &self.plan
        {
            reported &= publish(events::emit(
                "antigravity.entitlement",
                json!({
                    "tier":plan.tier,"eligible":plan.eligible,"accountPresent":plan.account_present,
                    "heliumMedium":plan.helium_medium
                }),
            ));
        }
        let failure = if reported {
            drive(self, session, requests, &mut publish, before_dispatch, log).await?
        } else {
            None
        };
        if close {
            self.close_session(session).await?;
        }
        failure.map_or(Ok(()), Err)
    }
}

struct Pending {
    text: String,
    command: Option<axo_protocol::commands::CommandId>,
    // A follow-up queued behind another prompt already has its admission receipt.
    reply: Option<tokio::sync::oneshot::Sender<io::Result<CommandResult>>>,
}

struct Turn {
    id: u64,
    command: Option<axo_protocol::commands::CommandId>,
    text: String,
    cancelling: Option<tokio::time::Instant>,
}

enum Input {
    Request(Option<crate::channel::Request>),
    Frame(Value),
    Answer(ElicitationAction),
    Dispatch,
}

fn indeterminate() -> io::Error {
    io::Error::other("agy command outcome indeterminate after dispatch; do not retry")
}

// A failure returned inside Ok still permits orderly session/close after drain.
async fn drive(
    connection: &mut Connection,
    session: &str,
    mut requests: LinkRequests,
    publish: &mut impl FnMut(Emitted) -> bool,
    before_dispatch: &mut (impl FnMut() -> io::Result<()> + Send),
    mut log: Option<&mut managed::Log>,
) -> io::Result<Option<io::Error>> {
    use CommandResult::{Accepted, Rejected};
    use RejectReason::{Busy, Idle, Invalid};
    let mut active: Option<Turn> = None;
    let mut permission: Option<Permission> = None;
    let mut dispatched = log
        .as_mut()
        .map(|log| std::mem::take(&mut log.seen))
        .unwrap_or_default();
    let mut queue = std::collections::VecDeque::<Pending>::new();
    let mut failure = None;
    let mut id = 2;
    loop {
        let deadline = active.as_ref().and_then(|t| t.cancelling);
        let expiry = permission.as_ref().map(|p| p.deadline);
        let input = if active.is_none() && !queue.is_empty() {
            Input::Dispatch
        } else {
            tokio::select! {
                // Process cancellation and buffered turn completion before a ready approval.
                biased;
                _ = async {
                    if let Some(at) = deadline {
                        tokio::time::sleep_until(at).await;
                    }
                }, if deadline.is_some() => {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "agy did not finish cancellation"));
                }
                _ = async {
                    if let Some(at) = expiry {
                        tokio::time::sleep_until(at).await;
                    }
                }, if expiry.is_some() => Input::Answer(ElicitationAction::Cancel),
                request = requests.0.recv() => Input::Request(request),
                frame = connection.read() => Input::Frame(frame?),
                action = async {
                    match permission.as_mut() {
                        Some(pending) => pending.answer.as_mut().await,
                        None => std::future::pending().await,
                    }
                } => Input::Answer(action),
            }
        };
        match input {
            Input::Dispatch => {
                let Some(Pending {
                    text,
                    command,
                    reply,
                }) = queue.pop_front()
                else {
                    continue;
                };
                connection.before_prompt(session).await?;
                if reply.as_ref().is_some_and(|sender| sender.is_closed()) {
                    continue;
                }
                let prompt = match log.as_mut() {
                    Some(log) => log.begin(command.as_ref(), &text)?,
                    None => text.clone(),
                };
                before_dispatch()?;
                id += 1;
                connection
                    .prompt(id, session, &prompt)
                    .await
                    .map_err(|_| indeterminate())?;
                active = Some(Turn {
                    id,
                    command,
                    text: String::new(),
                    cancelling: None,
                });
                if reply.is_some_and(|sender| sender.send(Ok(Accepted)).is_err()) {
                    failure = Some(indeterminate());
                    break;
                }
                if !publish(events::emit("agent.start", json!({})))
                    || !events::whole_message(events::user_message(&text))
                        .into_iter()
                        .all(&mut *publish)
                {
                    break;
                }
            }
            Input::Request(None) => break,
            Input::Request(Some(mut request)) => {
                if request.reply.is_closed() {
                    continue;
                }
                let result = match request.action {
                    Action::Shutdown => {
                        let _ = request.reply.send(Ok(Accepted));
                        break;
                    }
                    Action::Send {
                        text,
                        delivery,
                        attachments,
                        command_id,
                    } => {
                        if text.trim().is_empty()
                            || !attachments.is_empty()
                            || !matches!(
                                delivery,
                                None | Some(QueuedDelivery::Turn | QueuedDelivery::FollowUp)
                            )
                        {
                            Rejected(Invalid)
                        } else if command_id
                            .as_ref()
                            .is_some_and(|key| dispatched.contains(key))
                        {
                            Rejected(RejectReason::Stale)
                        } else if active.is_some() && delivery != Some(QueuedDelivery::FollowUp)
                            || queue.len() >= 32
                        {
                            Rejected(Busy)
                        } else {
                            let reply = if active.is_some() {
                                if request.reply.send(Ok(Accepted)).is_err() {
                                    continue;
                                }
                                None
                            } else {
                                Some(request.reply)
                            };
                            dispatched.extend(command_id.iter().cloned());
                            queue.push_back(Pending {
                                text,
                                command: command_id,
                                reply,
                            });
                            continue;
                        }
                    }
                    Action::Stop(ref target)
                        if queue.iter().any(|pending| {
                            pending
                                .command
                                .as_ref()
                                .is_some_and(|id| target.command_ids().contains(id))
                        }) =>
                    {
                        queue.retain(|pending| {
                            !pending
                                .command
                                .as_ref()
                                .is_some_and(|id| target.command_ids().contains(id))
                        });
                        Accepted
                    }
                    Action::Stop(ref target)
                        if !active
                            .as_ref()
                            .and_then(|turn| turn.command.as_ref())
                            .is_some_and(|command| target.command_ids().contains(command)) =>
                    {
                        Rejected(if active.is_some() {
                            RejectReason::Stale
                        } else {
                            Idle
                        })
                    }
                    Action::Cancel | Action::Stop(_) => {
                        if let Some(turn) = active.as_mut() {
                            if turn.cancelling.is_none() {
                                if let Some(pending) = permission.take() {
                                    connection
                                        .send(pending.response(ElicitationAction::Cancel))
                                        .await?;
                                }
                                connection.cancel(session).await?;
                                turn.cancelling =
                                    Some(tokio::time::Instant::now() + Duration::from_secs(10));
                            }
                            Accepted
                        } else {
                            Rejected(Idle)
                        }
                    }
                    Action::SetModel { .. } if active.is_some() => Rejected(Busy),
                    Action::SetModel {
                        model,
                        thinking_level,
                    } if model.is_some() || thinking_level.is_some() => {
                        let current = connection.current();
                        let requested = match model {
                            Some((provider, id))
                                if provider == NAME && connection.offers("model", &id) =>
                            {
                                Some(id)
                            }
                            None => current.map(|(id, _)| id.to_owned()),
                            _ => None,
                        };
                        let Some(model) = requested else {
                            let _ = request.reply.send(Ok(Rejected(Invalid)));
                            continue;
                        };
                        // Changing model can reset the effort and its allowed values.
                        // A partial or unconfirmed switch must end this link before another turn.
                        tokio::select! {
                            biased;
                            _ = request.reply.closed()=>return Err(indeterminate()),
                            result=connection.configure(&mut id,session,&model,thinking_level.as_deref())=>result?,
                        }
                        let (_, effort) = connection.current().ok_or_else(wire::invalid)?;
                        if let Some(log) = log.as_mut() {
                            log.selected(&model, effort)?;
                        }
                        if log.is_some()
                            && !publish(events::emit(
                                "pi.models",
                                json!({"models":connection.models()}),
                            ))
                        {
                            break;
                        }
                        if !publish(events::pi_state(NAME, &model, effort)) {
                            break;
                        }
                        Accepted
                    }
                    Action::SetModel { .. } | Action::ResumeTurn => Rejected(Invalid),
                };
                if request.reply.send(Ok(result)).is_err() && result == Accepted {
                    failure = Some(indeterminate());
                    break;
                }
            }
            Input::Answer(action) => {
                let pending = permission.take().ok_or_else(wire::invalid)?;
                connection.send(pending.response(action)).await?;
            }
            Input::Frame(frame) => {
                if frame["method"] == "session/request_permission"
                    && active.as_ref().is_some_and(|t| t.cancelling.is_none())
                    && let Some(ask) = &connection.ask
                {
                    if permission.as_ref().is_some_and(|p| p.id == frame["id"]) {
                        return Err(wire::invalid());
                    }
                    if permission.is_none()
                        && let Some(request) = Permission::request(&frame, session, ask)
                    {
                        permission = Some(request);
                        continue;
                    }
                }
                if frame.get("method").is_none()
                    && let Some(pending) = permission.take()
                {
                    connection
                        .send(pending.response(ElicitationAction::Cancel))
                        .await?;
                }
                if connection.refuse(&frame).await? {
                    continue;
                }
                if let Err(error) = connection.reconcile(session, &frame) {
                    failure = Some(error);
                    break;
                }
                if !receive(frame, session, &mut active, publish, log.as_deref_mut())? {
                    break;
                }
            }
        }
    }

    requests.0.close();
    if let Some(pending) = permission.take() {
        connection
            .send(pending.response(ElicitationAction::Cancel))
            .await?;
    }
    // No further commands can be admitted. Never overlap close with a prompt RPC.
    if let Some(turn) = active {
        let limit = tokio::time::Instant::now() + Duration::from_secs(2);
        let deadline = turn.cancelling.map_or(limit, |pending| pending.min(limit));
        tokio::time::timeout_at(deadline, async {
            if turn.cancelling.is_none() {
                connection.cancel(session).await?;
            }
            connection.finish_prompt(turn.id).await
        })
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "agy prompt cancellation was not confirmed",
            )
        })??;
    }
    Ok(failure)
}

fn receive(
    frame: Value,
    session: &str,
    active: &mut Option<Turn>,
    publish: &mut impl FnMut(Emitted) -> bool,
    log: Option<&mut managed::Log>,
) -> io::Result<bool> {
    if let Some(method) = frame.get("method") {
        if method != "session/update" || frame["params"]["sessionId"] != session {
            return Ok(true);
        }
        let update = &frame["params"]["update"];
        if update["sessionUpdate"] != "agent_message_chunk" {
            return Ok(true);
        }
        let Some(turn) = active.as_mut() else {
            return Ok(true);
        };
        let content = &update["content"];
        if content["type"] != "text" {
            return Ok(true);
        }
        let chunk = content["text"].as_str().ok_or_else(wire::invalid)?;
        if chunk.is_empty() {
            return Ok(true);
        }
        if turn.text.len() + chunk.len() > wire::LIMIT {
            return Err(wire::invalid());
        }
        if turn.text.is_empty()
            && !publish(events::emit(
                "message.start",
                json!({"type":"message_start","message":events::assistant_message("")}),
            ))
        {
            return Ok(false);
        }
        turn.text.push_str(chunk);
        if !publish(events::message_update(&turn.text)) {
            return Ok(false);
        }
    } else {
        let turn = active.take().ok_or_else(wire::invalid)?;
        let result = wire::response(frame, turn.id)?;
        let reason = result["stopReason"].as_str().ok_or_else(wire::invalid)?;
        if let Some(log) = log {
            log.finish(turn.command.as_ref(), &turn.text, reason)?;
        }
        if !turn.text.is_empty() && !publish(events::message_end(&turn.text)) {
            return Ok(false);
        }
        if !publish(events::emit("agent.settled", json!({"stopReason":reason}))) {
            return Ok(false);
        }
    }

    Ok(true)
}
