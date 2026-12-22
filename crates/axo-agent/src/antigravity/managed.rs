//! A single writer for a managed AGY conversation. Never reconstruct prompts from the log.
use crate::antigravity::{Installed, LinkRequests, wire::Connection};
use crate::channel::WhileRunning;
use crate::transcript::{PiHeader, rfc3339_utc};
use crate::{AgentEvent, WriterLock};
use axo_protocol::commands::CommandId;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Launch {
    pub folder: PathBuf,
    pub environment: Vec<(&'static str, PathBuf)>,
    pub conversation: Option<String>,
    pub transcript: PathBuf,
    pub header: PiHeader,
    pub mcp_url: String,
    pub ask: crate::antigravity::permission::Ask,
    pub instructions: Box<dyn Fn() -> String + Send + Sync>,
}

pub struct Session {
    standing: WhileRunning,
    connection: Connection,
    pub id: String,
    close: bool,
    log: Log,
}

// Ask the CLI for registration instead of parsing provider settings. It reports status
// only. Even an enabled server may still require interactive authentication.
pub(super) async fn native_axo(
    installed: &Installed,
    cwd: &std::path::Path,
    launch: &Launch,
) -> io::Result<bool> {
    let output = inventory(installed, cwd, &launch.environment, &["mcp", "list"]).await?;
    registration(&output, &launch.mcp_url)
}

pub(super) async fn inventory(
    installed: &Installed,
    cwd: &std::path::Path,
    environment: &[(&'static str, PathBuf)],
    args: &[&str],
) -> io::Result<String> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;
    let mut child = tokio::process::Command::new(installed.executable())
        .args(args)
        .current_dir(cwd)
        .envs(environment.iter().map(|(key, value)| (key, value)))
        .env("PWD", cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    tokio::time::timeout(crate::discovery::VERSION_TIMEOUT, async {
        // Never forward inventory lines, including unrelated command arguments.
        const LIMIT: u64 = 256 * 1024;
        let mut output = String::new();
        let stdout = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
        stdout.take(LIMIT).read_to_string(&mut output).await?;
        if output.len() >= LIMIT as usize || !child.wait().await?.success() {
            return Err(io::Error::other("agy CLI inventory unavailable"));
        }
        Ok(output)
    })
    .await?
}

fn registration(output: &str, endpoint: &str) -> io::Result<bool> {
    if output.trim() == "No MCP servers configured." {
        return Ok(false);
    }
    let mut lines = output.lines();
    if !lines.next().unwrap_or_default().split_whitespace().eq([
        "NAME",
        "TYPE",
        "STATUS",
        "COMMAND/URL",
    ]) {
        return Err(io::Error::other("unrecognized agy MCP inventory"));
    }
    let mut found = false;
    for line in lines {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("axo") {
            if found || !fields.eq(["http", "enabled", endpoint]) {
                return Err(io::Error::other(
                    "check disabled or conflicting axo server in agy /mcp",
                ));
            }
            found = true;
        }
    }
    Ok(found)
}

impl Installed {
    pub async fn launch(
        &self,
        launch: Launch,
        register: impl FnOnce(u32) -> WhileRunning,
    ) -> io::Result<Session> {
        let cwd = launch.folder.canonicalize()?;
        let native = native_axo(self, &cwd, &launch).await?;
        if !native {
            log::warn!(
                "No native agy axo registration. ACP supplies the endpoint only. For OAuth, configure axo and authenticate interactively in agy /mcp before reopening the session."
            );
        }
        let log = Log::open(
            &launch.transcript,
            &launch.header,
            launch.conversation.is_some(),
            launch.instructions,
        )?;
        let mut connection = Connection::spawn_with(self, &cwd, &launch.environment)?;
        let standing = register(connection.pid()?);
        let caps = connection.initialize(self.version).await?;
        if caps["mcpCapabilities"]["http"] != true {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "managed agy requires HTTP MCP",
            ));
        }
        let id = connection
            .open(
                &cwd,
                launch.conversation.as_deref(),
                &caps,
                Some(&launch.mcp_url),
            )
            .await?;
        if let Some((model, effort)) = &log.selected
            && connection.current() != Some((model.as_str(), effort.as_str()))
        {
            return Err(io::Error::other(
                "loaded agy session did not confirm the selected model and effort",
            ));
        }
        connection.ask = Some(launch.ask);
        Ok(Session {
            connection,
            id,
            close: caps["sessionCapabilities"]["close"].is_object(),
            log,
            standing,
        })
    }

    pub(crate) async fn catalog(
        &self,
        cwd: &std::path::Path,
    ) -> io::Result<Vec<axo_protocol::PiModelInfo>> {
        let cwd = cwd.canonicalize()?;
        let mut connection = Connection::spawn(self, &cwd)?;
        let caps = connection.initialize(self.version).await?;
        let session = connection.open(&cwd, None, &caps, None).await?;
        let models = if crate::antigravity::terminal::enabled() {
            let profile = crate::antigravity::terminal::profile();
            connection
                .offers("model", &profile.id)
                .then_some(profile)
                .into_iter()
                .collect()
        } else {
            connection.models()
        };
        if caps["sessionCapabilities"]["close"].is_object() {
            connection.close_session(&session).await?;
        }
        connection.close().await?;
        Ok(models)
    }
}

impl Session {
    pub async fn run(
        mut self,
        requests: LinkRequests,
        mut report: impl FnMut(AgentEvent) -> bool + Send,
    ) -> io::Result<()> {
        let result = self
            .connection
            .follow(
                &self.id,
                self.close,
                requests,
                &mut report,
                &mut || Ok(()),
                Some(&mut self.log),
            )
            .await;
        drop(self.standing);
        let closed = self.connection.close().await;
        result.and(closed)
    }
}

pub(super) struct Log {
    pub(super) lock: WriterLock,
    file: File,
    parent: Option<String>,
    pub seen: HashSet<CommandId>,
    pub(super) instructions: Box<dyn Fn() -> String + Send + Sync>,
    pub(super) selected: Option<(String, String)>,
    pub(super) last_step: Option<u64>,
}

impl Log {
    pub(super) fn open(
        transcript: &std::path::Path,
        header: &PiHeader,
        resuming: bool,
        instructions: Box<dyn Fn() -> String + Send + Sync>,
    ) -> io::Result<Self> {
        let lock = WriterLock::acquire(transcript)?;
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(!resuming)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(transcript)?;
        let mut parent = None;
        let mut selected = None;
        let mut last_step = None;
        let mut seen = HashSet::new();
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("agy requires a regular transcript file"));
        }
        if file.metadata()?.len() == 0 {
            if resuming {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "empty agy transcript",
                ));
            }
            writeln!(file, "{}", header.line())?;
            file.sync_data()?;
        } else {
            let mut reader = BufReader::new(&file);
            let mut line = String::new();
            let mut first = true;
            while reader.read_line(&mut line)? > 0 {
                if !line.ends_with('\n') {
                    return Err(io::Error::other("incomplete agy transcript record"));
                }
                let entry: Value = serde_json::from_str(&line)?;
                line.clear();
                if first
                    && resuming
                    && (entry["type"] != "session" || entry["id"] != header.session_id)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "wrong agy transcript header",
                    ));
                }
                first = false;
                if entry["customType"] == "axo.agy.selection" {
                    selected = Some(serde_json::from_value(entry["data"].clone())?);
                }
                if entry["customType"] == "axo.agy.nativeStep" {
                    last_step = Some(serde_json::from_value(entry["data"].clone())?);
                }
                if entry["customType"] == "axo.command" {
                    let id = entry["data"]["commandId"]
                        .as_str()
                        .ok_or(io::ErrorKind::InvalidData)?;
                    seen.insert(CommandId::try_from(id.to_owned()).map_err(io::Error::other)?);
                }
                if entry["type"] != "session" {
                    parent = entry["id"].as_str().map(str::to_owned);
                }
            }
        }
        Ok(Self {
            lock,
            file,
            parent,
            seen,
            selected,
            last_step,
            instructions,
        })
    }

    pub(super) fn append(&mut self, mut entry: Value) -> io::Result<()> {
        let id = axo_protocol::new_uuid_v4()?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        entry["id"] = json!(id);
        entry["parentId"] = json!(self.parent);
        entry["timestamp"] = json!(rfc3339_utc(now.as_secs() as i64));
        if entry["type"] == "message" {
            entry["message"]["timestamp"] = json!(now.as_millis());
        }
        let mut line = serde_json::to_vec(&entry)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.parent = Some(id);
        Ok(())
    }

    pub fn selected(&mut self, model: &str, effort: &str) -> io::Result<()> {
        self.append(
            json!({"type":"custom","customType":"axo.agy.selection","data":[model,effort]}),
        )?;
        self.file.sync_data()
    }

    pub fn begin(&mut self, command: Option<&CommandId>, text: &str) -> io::Result<String> {
        self.record_input(command, text)?;
        let brief = (self.instructions)();
        Ok(format!("{brief}\n\nUser message:\n{text}"))
    }

    pub(super) fn record_input(
        &mut self,
        command: Option<&CommandId>,
        text: &str,
    ) -> io::Result<()> {
        let id = match command {
            Some(id) => id.as_str().to_owned(),
            None => axo_protocol::new_uuid_v4()?,
        };
        self.append(json!({"type":"custom","customType":"axo.command","data":{"commandId":id}}))?;
        self.steer(text)
    }

    /// Additional human input within the same native turn has no new command boundary.
    pub(super) fn steer(&mut self, text: &str) -> io::Result<()> {
        self.append(json!({"type":"message","message":crate::vocabulary::user_message(text)}))?;
        self.file.sync_data()
    }

    pub(super) fn finish(
        &mut self,
        command: Option<&CommandId>,
        text: &str,
        reason: &str,
    ) -> io::Result<()> {
        if reason == "end_turn" && !text.trim().is_empty() {
            self.append(
                json!({"type":"message","message":crate::vocabulary::assistant_message(text)}),
            )?;
        } else if let Some(command) = command {
            let kind = if reason == "cancelled" {
                "axo.command.cancelled"
            } else {
                "axo.agy.failed"
            };
            self.append(
                json!({"type":"custom","customType":kind,"data":{"commandId":command.as_str()}}),
            )?;
        }
        self.file.sync_data()
    }
}
