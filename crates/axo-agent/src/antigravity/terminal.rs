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

const MODEL: &str = "gemini-helium";
const EFFORT: &str = "medium";
const CLI_MODEL: &str = "gemini-helium-medium";

/// Only explicitly opted-in daemons should offer the terminal profile.
pub fn enabled() -> bool {
    std::env::var_os("AXO_AGY_NATIVE_TERMINAL").as_deref() == Some(std::ffi::OsStr::new("1"))
}

pub(super) fn profile() -> PiModelInfo {
    PiModelInfo {
        provider: crate::antigravity::NAME.into(),
        id: MODEL.into(),
        name: "Gemini Helium".into(),
        thinking_levels: vec![ThinkingLevel::Medium],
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
        if let Some((model, effort)) = &log.selected
            && (model.as_str(), effort.as_str()) != (MODEL, EFFORT)
        {
            return Err(io::Error::other(
                "the native AGY terminal requires Helium Medium",
            ));
        }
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
            let offered = connection.offers("model", MODEL);
            if caps["sessionCapabilities"]["close"].is_object() {
                connection.close_session(&id).await?;
            }
            drop(standing);
            connection.close().await?;
            if !offered {
                return Err(io::Error::other("AGY did not offer Gemini Helium"));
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
                CLI_MODEL,
                "--effort",
                EFFORT,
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
            link: link::Link::new(self.id, self.log, self.hooks, terminal, self.ask),
        })
    }
}
