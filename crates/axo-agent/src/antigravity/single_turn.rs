//! One scoped link. No caller-supplied directory, command channel or retry policy.
use crate::antigravity::{Installed, LinkCommands, NAME, command_channel};
use crate::{AgentEvent, CommandResult};
use serde_json::{Value, json};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};
use tokio::sync::mpsc;
use tokio::time::timeout;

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

const MODEL: &str = "gemini-helium";
const EFFORT: &str = "medium";

fn deny_profile() -> Value {
    json!({"permissions":{"deny":[
        "read_file(*)","write_file(*)","command(*)","unsandboxed(*)",
        "read_url(*)","execute_url(*)","mcp(*)"
    ]}})
}

struct Scratch {
    path: PathBuf,
    removed: bool,
}
impl Scratch {
    fn verify(&self) -> io::Result<()> {
        let work = self.path.join("work");
        let settings = self.path.join("state/antigravity-cli/settings.json");
        if !work.symlink_metadata()?.is_dir() || fs::read_dir(work)?.next().is_some() {
            return Err(io::Error::other("Helium workspace is not empty"));
        }
        let metadata = settings.symlink_metadata()?;
        if !metadata.is_file()
            || metadata.len() > 65536
            || serde_json::from_slice::<Value>(&fs::read(settings)?)? != deny_profile()
        {
            return Err(io::Error::other("Helium permission profile changed"));
        }
        Ok(())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Cancellation or setup error. Normal completion checks removal below.
        if !self.removed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

impl Installed {
    /// Run one text turn on Google AI Ultra with Helium Medium. A dropped
    /// future has an unknown outcome. Never automatically replay it.
    pub(super) async fn helium_medium(self, prompt: &str) -> Result<String, TurnError> {
        self.isolated_turn(Some(prompt)).await
    }

    pub(super) async fn isolated_turn(self, prompt: Option<&str>) -> Result<String, TurnError> {
        let mut attempted = false;
        let result = self.run_isolated(prompt, &mut attempted).await;
        result.map_err(|error| {
            if attempted {
                TurnError::Indeterminate(error)
            } else {
                TurnError::NotSent(error)
            }
        })
    }

    async fn run_isolated(self, prompt: Option<&str>, attempted: &mut bool) -> io::Result<String> {
        if self.version.to_string() != "1.6.1" {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "isolated Helium requires agy 1.6.1",
            ));
        }
        if prompt.is_some_and(|s| s.trim().is_empty()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let path = Path::new("/tmp").join(format!("axo-helium-{}", axo_protocol::new_uuid_v4()?));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let mut root = Scratch {
            path,
            removed: false,
        };
        let work = root.path.join("work");
        fs::create_dir(&work)?;
        let state = root.path.join("state");
        let installed = self.with_fresh_state(&state)?;
        let profile = state.join("antigravity-cli");
        fs::create_dir(&profile)?;
        fs::write(
            profile.join("settings.json"),
            serde_json::to_vec(&deny_profile())?,
        )?;

        let (commands, requests) = command_channel();
        let (tx, rx) = mpsc::channel(4);
        // Run both halves inline. Dropping this future drops the process guard
        // before Scratch, with no detached task that could submit later.
        let link = async {
            let mut report = move |event| {
                if let AgentEvent::Event { name, data, .. } = event
                    && (matches!(
                        name.as_str(),
                        "antigravity.entitlement" | "pi.state" | "agent.settled"
                    ) || (name == "message.end" && data["message"]["role"] == "assistant"))
                {
                    return tx.try_send((name, data)).is_ok();
                }
                true
            };
            installed
                .follow(&work, requests, &mut report, &mut || {
                    root.verify()?;
                    *attempted = true;
                    Ok(())
                })
                .await
        };
        let operation = async {
            let (closed, reply) = tokio::join!(link, exchange(commands, rx, prompt));
            closed?;
            reply
        };
        let result = timeout(Duration::from_secs(210), operation).await;
        let verified = root.verify();
        fs::remove_dir_all(&root.path)?;
        root.removed = true;
        verified?;
        result?
    }
}

type Events = mpsc::Receiver<(String, Value)>;

async fn next_event(rx: &mut Events, expected: &str) -> io::Result<Value> {
    match rx.recv().await {
        Some((name, data)) if name == expected => Ok(data),
        Some(_) => Err(io::Error::other(format!(
            "expected Helium event {expected}"
        ))),
        None => Err(io::ErrorKind::UnexpectedEof.into()),
    }
}

async fn exchange(
    commands: LinkCommands,
    mut rx: Events,
    prompt: Option<&str>,
) -> io::Result<String> {
    let plan = next_event(&mut rx, "antigravity.entitlement").await?;
    if plan["eligible"] != true || plan["tier"] != "g1-ultra-tier" || plan["heliumMedium"] != true {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Ultra with Helium Medium is required",
        ));
    }
    let selection = commands
        .set_model(Some((NAME, MODEL)), Some(EFFORT), Duration::from_secs(50))
        .await?;
    if selection != CommandResult::Accepted {
        return Err(io::Error::other("Helium selection rejected"));
    }
    let state = next_event(&mut rx, "pi.state").await?;
    if state["model"]["provider"] != NAME
        || state["model"]["id"] != MODEL
        || state["thinkingLevel"] != EFFORT
    {
        return Err(io::Error::other("unconfirmed Helium Medium selection"));
    }
    let Some(prompt) = prompt else {
        return Ok(String::new());
    };
    let id = axo_protocol::commands::CommandId::try_from(axo_protocol::new_uuid_v4()?)
        .map_err(io::Error::other)?;
    if commands
        .send_message(prompt, None, Some(&id), &[], Duration::from_secs(5))
        .await?
        != CommandResult::Accepted
    {
        return Err(io::Error::other("Helium prompt rejected"));
    }
    timeout(Duration::from_secs(90), async {
        let message = next_event(&mut rx, "message.end").await?;
        let reason = next_event(&mut rx, "agent.settled").await?;
        if reason["stopReason"] != "end_turn" {
            return Err(io::Error::other("incomplete Helium turn"));
        }
        message["message"]["content"][0]["text"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("missing Helium text"))
    })
    .await?
}
