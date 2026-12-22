//! One interactive Antigravity CLI per pane. ACP only allocates the new conversation.
//! The terminal is the sole writer thereafter, including after daemon restarts.
mod approval;
mod hooks;
mod link;
mod transcript;

use crate::antigravity::{
    Installed, Launch,
    managed::{self, Log},
    wire::Connection,
};
use crate::channel::WhileRunning;
use axo_protocol::{PiModelInfo, ThinkingLevel};
use axo_pty::process::{self, PtyProcess, WindowSize};
use std::io;
use std::os::fd::AsRawFd;
use std::process::Command;

const DEFAULT_MODEL: &str = "gemini-helium";
const DEFAULT_EFFORT: ThinkingLevel = ThinkingLevel::Medium;

/// Bind the saved ACP pair to exactly one installed CLI variant. The status line
/// reports its display label while the hooks and transcript report its CLI ID.
struct Selection {
    model: String,
    effort: ThinkingLevel,
    cli_id: String,
    label: String,
}

impl Selection {
    fn resolve(saved: Option<&(String, String)>, inventory: &str) -> io::Result<Self> {
        let invalid = || io::Error::other("AGY cannot confirm the saved model and effort");
        let (model, effort) = match saved {
            Some((model, level)) => (
                model.as_str(),
                serde_json::from_value(serde_json::Value::String(level.clone()))
                    .map_err(|_| invalid())?,
            ),
            None => (DEFAULT_MODEL, DEFAULT_EFFORT),
        };
        if model.is_empty()
            || model.len() > 128
            || !model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(invalid());
        }
        let cli_id = format!("{model}-{}", effort.as_str());
        let mut labels = inventory
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter_map(|(id, label)| (id == cli_id).then_some(label));
        let label = labels.next().ok_or_else(invalid)?;
        if labels.next().is_some()
            || label.is_empty()
            || label.len() > 256
            || label.trim() != label
            || label.chars().any(char::is_control)
        {
            return Err(invalid());
        }
        Ok(Self {
            model: model.into(),
            effort,
            cli_id,
            label: label.into(),
        })
    }

    fn profile(&self) -> PiModelInfo {
        let name = self
            .label
            .rsplit_once(" (")
            .map_or(self.label.as_str(), |(name, _)| name);
        PiModelInfo {
            provider: crate::antigravity::NAME.into(),
            id: self.model.clone(),
            name: name.into(),
            thinking_levels: vec![self.effort],
        }
    }
}

/// Only explicitly opted-in daemons should offer the terminal profile.
pub fn enabled() -> bool {
    std::env::var_os("AXO_AGY_NATIVE_TERMINAL").as_deref() == Some(std::ffi::OsStr::new("1"))
}

pub(super) fn profile() -> PiModelInfo {
    PiModelInfo {
        provider: crate::antigravity::NAME.into(),
        id: DEFAULT_MODEL.into(),
        name: "Gemini Helium".into(),
        thinking_levels: vec![DEFAULT_EFFORT],
    }
}

/// Reject terminal syntax before a managed request can enter a durable queue.
pub fn valid_input(text: &str) -> bool {
    !text.trim().is_empty()
        && !text.trim_start().starts_with(['/', '!'])
        && !text
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
}

pub struct Prepared {
    pub id: String,
    selection: Selection,
    command: Command,
    log: Log,
    hooks: hooks::Hooks,
    ask: crate::antigravity::permission::Ask,
}

pub struct Terminal {
    pub pty: PtyProcess,
    pub link: link::Link,
}

impl Installed {
    /// An unbound conversation must never accept even direct keyboard input. The
    /// caller persists id before spawning the terminal.
    pub async fn prepare_terminal(
        &self,
        launch: Launch,
        register: impl FnOnce(u32) -> WhileRunning,
    ) -> io::Result<Prepared> {
        let cwd = launch.folder.canonicalize()?;
        if !managed::native_axo(self, &cwd, &launch).await? {
            return Err(io::Error::other(
                "configure axo in agy /mcp before opening the native terminal",
            ));
        }
        let mut log = Log::open(
            &launch.transcript,
            &launch.header,
            launch.conversation.is_some(),
            launch.instructions,
        )?;
        if launch.conversation.is_some() && log.selected.is_none() {
            return Err(io::Error::other(
                "configure the AGY model and effort before adopting an existing conversation",
            ));
        }
        let inventory = managed::inventory(self, &cwd, &launch.environment, &["models"]).await?;
        let selection = Selection::resolve(log.selected.as_ref(), &inventory)?;
        let id = if let Some(id) = launch.conversation {
            let persisted = log.last_step;
            let (id, after) = tokio::task::spawn_blocking(move || {
                let cursor = transcript::resume(&id, persisted)?;
                Ok::<_, io::Error>((id, cursor))
            })
            .await
            .map_err(io::Error::other)??;
            log.last_step = after;
            id
        } else {
            let mut connection = Connection::spawn_with(self, &cwd, &launch.environment)?;
            let standing = register(connection.pid()?);
            let caps = connection.initialize(self.version).await?;
            if caps["mcpCapabilities"]["http"] != true {
                return Err(io::Error::other("managed agy requires HTTP MCP"));
            }
            let id = connection
                .open(&cwd, None, &caps, Some(&launch.mcp_url))
                .await?;
            let offered = connection.offers("model", &selection.model);
            if caps["sessionCapabilities"]["close"].is_object() {
                connection.close_session(&id).await?;
            }
            drop(standing);
            connection.close().await?;
            if !offered {
                return Err(io::Error::other("AGY did not offer the selected model"));
            }
            id
        };
        if !axo_protocol::is_uuid(&id) {
            return Err(io::Error::other("invalid native AGY conversation ID"));
        }
        let hooks = hooks::Hooks::new()?;
        let mut command = Command::new(self.executable());
        command
            .args([
                "--no-server",
                "--sandbox",
                "--model",
                &selection.cli_id,
                "--effort",
                selection.effort.as_str(),
                "-r",
                &id,
            ])
            .current_dir(&cwd)
            .envs(launch.environment)
            .env("PWD", &cwd)
            .env("TERM", "xterm-256color");
        hooks.configure(&mut command);
        Ok(Prepared {
            id,
            selection,
            command,
            log,
            hooks,
            ask: launch.ask,
        })
    }
}

impl Prepared {
    pub fn spawn(self, size: WindowSize) -> io::Result<Terminal> {
        let mut pty = process::spawn(self.command, size, &[self.log.lock.as_raw_fd()])?;
        let terminal = match pty.master.try_clone() {
            Ok(fd) => fd,
            Err(error) => {
                let _ = pty.child.kill();
                return Err(error);
            }
        };
        Ok(Terminal {
            pty,
            link: link::Link::new(
                self.id,
                self.selection,
                self.log,
                self.hooks,
                terminal,
                self.ask,
            ),
        })
    }
}
