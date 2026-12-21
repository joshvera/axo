//! A single writer for a managed ACP conversation. Never reconstruct prompts from the log.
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
    pub instructions: Box<dyn Fn() -> String + Send + Sync>,
}

pub struct Session {
    standing: WhileRunning,
    connection: Connection,
    pub id: String,
    close: bool,
    log: Log,
}

impl Installed {
    pub async fn launch(
        &self,
        launch: Launch,
        register: impl FnOnce(u32) -> WhileRunning,
    ) -> io::Result<Session> {
        let cwd = launch.folder.canonicalize()?;
        let log = Log::open(
            &launch.transcript,
            &launch.header,
            launch.conversation.is_some(),
            launch.instructions,
        )?;
        let mut connection = Connection::spawn_with(self, &cwd, &launch.environment)?;
        let standing = register(connection.pid()?);
        let caps = connection.initialize(self.version).await?;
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
        let models = connection.models();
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
    _lock: WriterLock,
    file: File,
    parent: Option<String>,
    pub seen: HashSet<CommandId>,
    instructions: Box<dyn Fn() -> String + Send + Sync>,
    selected: Option<(String, String)>,
}

impl Log {
    fn open(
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
            _lock: lock,
            file,
            parent,
            seen,
            selected,
            instructions,
        })
    }

    fn append(&mut self, mut entry: Value) -> io::Result<()> {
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
        let id = match command {
            Some(id) => id.as_str().to_owned(),
            None => axo_protocol::new_uuid_v4()?,
        };
        self.append(json!({"type":"custom","customType":"axo.command","data":{"commandId":id}}))?;
        self.append(json!({"type":"message","message":crate::vocabulary::user_message(text)}))?;
        self.file.sync_data()?;
        let brief = (self.instructions)();
        Ok(format!("{brief}\n\nUser message:\n{text}"))
    }

    pub fn finish(&mut self, turn: &super::Turn, reason: &str) -> io::Result<()> {
        if reason == "end_turn" && !turn.text.trim().is_empty() {
            self.append(json!({"type":"message","message":crate::vocabulary::assistant_message(&turn.text)}))?;
        } else if let Some(command) = &turn.command {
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
