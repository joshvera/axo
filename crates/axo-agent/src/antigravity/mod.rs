//! Opt-in Unix harness. Keep out of AgentKind::ALL until axod can own headless sessions.
mod single_turn;
#[cfg(test)]
mod tests;
mod wire;

use crate::channel::Action;
pub use crate::channel::{LinkCommands, LinkRequests, command_channel};
use crate::discovery::{self, AgentVersion, SearchPlaces};
use crate::vocabulary::{self as events, Emitted};
use crate::{AgentEvent, Capabilities, CommandResult, Deliveries, QueuedDelivery, RejectReason};
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use wire::Connection;

pub const NAME: &str = "antigravity";
pub const CAPABILITIES: Capabilities = Capabilities {
    deliveries: Deliveries {
        steer: false,
        follow_up: false,
        interrupt: false,
    },
    // Only command IDs can be correlated until transcript entry IDs are available.
    stop: false,
    resume_turn: false,
    models: false,
    thinking_levels: false,
    images: false,
    slash_commands: false,
    streaming: true,
};

#[derive(Debug)]
pub enum TurnError {
    /// No attempt to write session/prompt.
    NotSent(io::Error),
    /// Dispatch started. The provider may have completed or charged for the turn.
    Indeterminate(io::Error),
}

impl std::fmt::Display for TurnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSent(e) => write!(f, "Helium prompt not sent ({e})"),
            Self::Indeterminate(e) => write!(f, "Helium outcome indeterminate, do not retry ({e})"),
        }
    }
}
impl std::error::Error for TurnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotSent(error) | Self::Indeterminate(error) => Some(error),
        }
    }
}

#[derive(Debug)]
pub struct Installed {
    executable: PathBuf,
    state_directory: Option<PathBuf>,
    pub version: AgentVersion,
}

pub async fn discover(home: &Path) -> io::Result<Installed> {
    let places = SearchPlaces {
        home: home.into(),
        path: std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default(),
        explicit: std::env::var_os("AXO_AGY_EXECUTABLE").map(PathBuf::from),
    };
    find(&places).await
}

async fn find(places: &SearchPlaces) -> io::Result<Installed> {
    let executable = discovery::search_paths("agy", &[".local/bin"], places)
        .into_iter()
        .find(|p| p.is_absolute() && discovery::is_executable_file(p))
        .ok_or(io::Error::new(io::ErrorKind::NotFound, "agy not found"))?;
    let output = discovery::version_output(&executable, discovery::VERSION_TIMEOUT).await?;
    let version = AgentVersion::parse(&output)
        .filter(|v| v.major == 1 && (v.minor, v.patch) >= (6, 1))
        .ok_or(io::Error::new(
            io::ErrorKind::Unsupported,
            "expected agy 1.x >= 1.6.1",
        ))?;
    Ok(Installed {
        executable,
        state_directory: None,
        version,
    })
}

impl Installed {
    /// Redirect Gemini state, logs and temporary files into a fresh directory.
    /// Retains HOME and native account access. This does not isolate credentials
    /// or confine tools to the workspace. The caller owns directory cleanup.
    pub fn with_fresh_state(mut self, directory: &Path) -> io::Result<Self> {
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

    pub async fn run(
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
            let capabilities = connection.initialize(self.version).await?;
            let (session, plan) = connection.new_session(&cwd).await?;
            let bound = report(AgentEvent::Bound {
                agent_session_id: session.clone(),
            });
            let stream_id = axo_protocol::new_uuid_v4()?;
            let mut sequence = 0;
            let mut publish = |event: Emitted| {
                sequence += 1;
                report(AgentEvent::Event {
                    agent_session_id: session.clone(),
                    stream_id: stream_id.clone(),
                    sequence,
                    name: event.name.into(),
                    data: event.data,
                })
            };
            let reported = bound
                && publish(events::emit(
                    "antigravity.entitlement",
                    json!({
                        "tier": plan.tier,
                        "eligible": plan.eligible,
                        "accountPresent": plan.account_present,
                        "heliumMedium": plan.helium_medium
                    }),
                ));
            let failure = if !plan.eligible {
                Some(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "agy session does not confirm Google AI Ultra",
                ))
            } else if reported {
                drive(
                    &mut connection,
                    &session,
                    requests,
                    &mut publish,
                    before_dispatch,
                )
                .await?
            } else {
                None
            };
            if capabilities["sessionCapabilities"]["close"].is_object() {
                connection.close_session(&session).await?;
            }
            failure.map_or(Ok(()), Err)
        }
        .await;
        let closed = connection.close().await;
        outcome.and(closed)
    }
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
) -> io::Result<Option<io::Error>> {
    use CommandResult::{Accepted, Rejected};
    use RejectReason::{Busy, Idle, Invalid};
    let mut active: Option<Turn> = None;
    let mut dispatched = std::collections::HashSet::new();
    let mut failure = None;
    let mut id = 2;
    loop {
        let deadline = active.as_ref().and_then(|t| t.cancelling);
        let input = tokio::select! {
            _ = async {
                if let Some(at) = deadline {
                    tokio::time::sleep_until(at).await;
                }
            }, if deadline.is_some() => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "agy did not finish cancellation"));
            }
            request = requests.0.recv() => Input::Request(request),
            frame = connection.read() => Input::Frame(frame?),
        };
        match input {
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
                            || !matches!(delivery, None | Some(QueuedDelivery::Turn))
                        {
                            Rejected(Invalid)
                        } else if command_id
                            .as_ref()
                            .is_some_and(|key| dispatched.contains(key))
                        {
                            Rejected(RejectReason::Stale)
                        } else if active.is_some() {
                            Rejected(Busy)
                        } else {
                            connection.before_prompt(session).await?;
                            if request.reply.is_closed() {
                                continue;
                            }
                            before_dispatch()?;
                            id += 1;
                            connection
                                .prompt(id, session, &text)
                                .await
                                .map_err(|_| indeterminate())?;
                            dispatched.extend(command_id.iter().cloned());
                            active = Some(Turn {
                                id,
                                command: command_id,
                                text: String::new(),
                                cancelling: None,
                            });
                            if request.reply.is_closed() {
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
                            Accepted
                        }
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
                        model: Some((provider, model)),
                        thinking_level: Some(effort),
                    } if provider == NAME && connection.offers("model", &model) => {
                        // Changing model can reset the effort and its allowed values.
                        // A partial or unconfirmed switch must end this link before another turn.
                        tokio::select! {
                            biased;
                            _ = request.reply.closed()=>return Err(indeterminate()),
                            result=connection.configure(&mut id,session,&model,&effort)=>result?,
                        }
                        if !publish(events::pi_state(NAME, &model, &effort)) {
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
            Input::Frame(frame) => {
                if connection.refuse(&frame).await? {
                    continue;
                }
                if let Err(error) = connection.reconcile(session, &frame) {
                    failure = Some(error);
                    break;
                }
                if !receive(frame, session, &mut active, publish)? {
                    break;
                }
            }
        }
    }

    requests.0.close();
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
        if !turn.text.is_empty() && !publish(events::message_end(&turn.text)) {
            return Ok(false);
        }
        if !publish(events::emit("agent.settled", json!({"stopReason":reason}))) {
            return Ok(false);
        }
    }

    Ok(true)
}
