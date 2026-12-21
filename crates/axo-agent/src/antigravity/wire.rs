use crate::antigravity::{AgentVersion, Installed};
use futures_util::FutureExt;
use serde_json::{Value, json};
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::timeout;

pub const LIMIT: usize = 4 * 1024 * 1024;
const START: Duration = Duration::from_secs(20);

pub fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid agy ACP response")
}

pub fn response(mut frame: Value, id: u64) -> io::Result<Value> {
    if frame["id"] != id {
        return Err(invalid());
    }
    if let Some(error) = frame.get("error") {
        // Never forward provider diagnostics, which can contain prompt or account data.
        return Err(io::Error::other(format!(
            "agy ACP request {id} failed (code {:?})",
            error["code"].as_i64()
        )));
    }
    if !frame["result"].is_object() {
        return Err(invalid());
    }
    Ok(frame["result"].take())
}

// Never publish raw account metadata, upgrade URLs, or provider-supplied
// names. Only exact known pairs map to static labels.
#[cfg(test)]
pub struct Entitlement {
    pub tier: &'static str,
    pub eligible: bool,
    pub account_present: bool,
    pub helium_medium: bool,
}

#[cfg(test)]
impl Entitlement {
    fn from_session(result: &Value) -> Self {
        let meta = &result["_meta"]["antigravity"];
        let tier = &meta["tier"];
        let (tier, eligible) = match (tier["id"].as_str(), tier["name"].as_str()) {
            (Some("g1-ultra-tier"), Some("Google AI Ultra")) => ("g1-ultra-tier", true),
            (Some("ws-gemini-teams-premium-tier"), Some("Gemini Teams Premium")) => {
                ("ws-gemini-teams-premium-tier", false)
            }
            _ => ("unknown", false),
        };
        let account_present = [
            "account",
            "email",
            "accountId",
            "accountEmail",
            "user",
            "userEmail",
        ]
        .iter()
        .any(|key| !meta[*key].is_null() || !result[*key].is_null());
        let helium_medium = result["models"]["availableModels"]
            .as_array()
            .is_some_and(|models| {
                models
                    .iter()
                    .any(|item| item["modelId"] == "gemini-helium-medium")
            });
        Self {
            tier,
            eligible,
            account_present,
            helium_medium,
        }
    }
}

pub struct Connection {
    group: ProcessGroup,
    child: Child,
    reader: BufReader<ChildStdout>,
    partial: Vec<u8>,
    options: Value,
    #[cfg(test)]
    pub plan: Option<Entitlement>,
}

impl Connection {
    pub fn spawn(installed: &Installed, cwd: &Path) -> io::Result<Self> {
        Self::spawn_with(installed, cwd, &[])
    }

    pub fn pid(&self) -> io::Result<u32> {
        self.child.id().ok_or(io::ErrorKind::BrokenPipe.into())
    }

    pub fn spawn_with(
        installed: &Installed,
        cwd: &Path,
        environment: &[(&str, std::path::PathBuf)],
    ) -> io::Result<Self> {
        let mut command = Command::new(installed.executable());
        #[cfg(test)]
        if installed.state_directory.is_some() {
            command.env_clear();
            for key in ["HOME", "USER", "PATH", "LANG"] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
        }
        command
            .envs(environment.iter().map(|(key, value)| (key, value)))
            .env("PWD", cwd);
        command.args(["acp", "--stdio", "--sandbox", "--disable-telemetry"]);
        if environment.is_empty() {
            command.arg("--include-default-customizations=false");
        }
        #[cfg(test)]
        if let Some(directory) = &installed.state_directory {
            command
                .env("TMPDIR", directory)
                .arg("--gemini-dir")
                .arg(directory)
                .arg("--cli_log_file")
                .arg(directory.join("acp.log"));
        }
        let mut child = command
            .process_group(0)
            .current_dir(cwd)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let group = ProcessGroup(child.id().ok_or(io::ErrorKind::BrokenPipe)? as libc::pid_t);
        let reader = BufReader::new(child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?);
        Ok(Self {
            group,
            child,
            reader,
            partial: vec![],
            options: Value::Null,
            #[cfg(test)]
            plan: None,
        })
    }

    pub async fn close(mut self) -> io::Result<()> {
        drop(self.child.stdin.take());
        // Keep the leader unreaped until the group is signalled, so its ID
        // cannot be reused between observing a normal exit and cleanup.
        let exit = timeout(Duration::from_secs(2), self.group.wait_for_exit()).await;
        self.group
            .terminate(exit.as_ref().is_ok_and(Result::is_ok))?;
        let status = timeout(Duration::from_secs(2), self.child.wait()).await??;
        exit.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "agy did not exit on EOF"))??;
        if !status.success() {
            return Err(io::Error::other("agy exited unsuccessfully"));
        }
        Ok(())
    }

    /// A command can win select! while the reader already has a configuration
    /// change. Drain ready frames only when idle, without starving active stop
    /// requests. An incomplete frame or sustained backlog is unsafe to skip.
    pub async fn before_prompt(&mut self, session: &str) -> io::Result<()> {
        for _ in 0..64 {
            let Some(frame) = self.read().now_or_never() else {
                if self.partial.is_empty() && self.reader.buffer().is_empty() {
                    return Ok(());
                }
                return Err(io::Error::other("incomplete ACP frame before prompt"));
            };
            let frame = frame?;
            if !self.refuse(&frame).await? {
                if frame.get("method").is_none() {
                    return Err(invalid());
                }
                self.reconcile(session, &frame)?;
            }
        }
        Err(io::Error::other("ACP input backlog before prompt"))
    }

    pub async fn prompt(&mut self, id: u64, session: &str, text: &str) -> io::Result<()> {
        self.send(json!({
            "jsonrpc":"2.0", "id":id, "method":"session/prompt",
            "params":{"sessionId":session,"prompt":[{"type":"text","text":text}]}
        }))
        .await
    }

    pub async fn cancel(&mut self, session: &str) -> io::Result<()> {
        self.send(json!({
            "jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}
        }))
        .await
    }

    async fn send(&mut self, frame: Value) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(&frame)?;
        if bytes.len() >= LIMIT {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        bytes.push(b'\n');
        let input = self.child.stdin.as_mut().ok_or(io::ErrorKind::BrokenPipe)?;
        timeout(Duration::from_secs(5), input.write_all(&bytes)).await?
    }

    // read_until preserves partial bytes when a command wins select!.
    pub async fn read(&mut self) -> io::Result<Value> {
        let left = LIMIT - self.partial.len();
        let count = (&mut self.reader)
            .take(left as u64)
            .read_until(b'\n', &mut self.partial)
            .await?;
        if count == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if self.partial.last() != Some(&b'\n') {
            return Err(invalid());
        }
        let frame: Value = serde_json::from_slice(&self.partial).map_err(|_| invalid())?;
        self.partial.clear();
        if frame["jsonrpc"] != "2.0" {
            return Err(invalid());
        }
        Ok(frame)
    }

    pub async fn refuse(&mut self, frame: &Value) -> io::Result<bool> {
        let (Some(method), Some(id)) = (frame.get("method"), frame.get("id")) else {
            return Ok(false);
        };
        let reply = if method == "session/request_permission" {
            json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}})
        } else {
            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}})
        };
        self.send(reply).await?;
        Ok(true)
    }

    pub fn reconcile(&mut self, session: &str, frame: &Value) -> io::Result<()> {
        if let Some(options) = configuration(frame, session) {
            let changed = selection(options)? != selection(&self.options)?;
            self.options = options.clone();
            if changed {
                return Err(io::Error::other(
                    "agy model or effort changed outside selection",
                ));
            }
        }
        Ok(())
    }

    async fn read_response(&mut self, id: u64, configuring: Option<&str>) -> io::Result<Value> {
        let mut notified = None;
        loop {
            let frame = self.read().await?;
            if self.refuse(&frame).await? {
                continue;
            }
            if let Some(options) = configuring.and_then(|session| configuration(&frame, session)) {
                let (model, effort) = selection(options)?;
                // agy can echo the preceding RPC's snapshot during this RPC.
                // Once a new selection has arrived, a reversal is a conflict.
                if notified.is_none() && selection(&self.options)? == (model, effort) {
                    continue;
                }
                if notified
                    .as_ref()
                    .is_some_and(|(m, e): &(String, String)| m != model || e != effort)
                {
                    return Err(io::Error::other(
                        "conflicting agy configuration notifications",
                    ));
                }
                notified = Some((model.to_owned(), effort.to_owned()));
            }
            if frame.get("method").is_none() {
                let result = response(frame, id)?;
                if let Some((model, effort)) = notified
                    && selection(&result["configOptions"])? != (model.as_str(), effort.as_str())
                {
                    return Err(io::Error::other(
                        "conflicting agy configuration notification",
                    ));
                }
                return Ok(result);
            }
        }
    }

    pub async fn finish_prompt(&mut self, id: u64) -> io::Result<()> {
        let result = self.read_response(id, None).await?;
        if !result["stopReason"].is_string() {
            return Err(invalid());
        }
        Ok(())
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> io::Result<Value> {
        timeout(START, async {
            self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
                .await?;
            let configuring = if method == "session/set_config_option" {
                params["sessionId"].as_str()
            } else {
                None
            };
            self.read_response(id, configuring).await
        })
        .await?
    }

    pub async fn initialize(&mut self, version: AgentVersion) -> io::Result<Value> {
        let mut result = self
            .request(
                1,
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{}}),
            )
            .await?;
        if result["protocolVersion"] != 1
            || result["agentInfo"]["name"] != "Antigravity ACP Server"
            || result["agentInfo"]["version"] != version.to_string()
            || !result["agentCapabilities"].is_object()
        {
            return Err(invalid());
        }
        Ok(result["agentCapabilities"].take())
    }

    pub async fn open(
        &mut self,
        cwd: &Path,
        previous: Option<&str>,
        caps: &Value,
        url: Option<&str>,
    ) -> io::Result<String> {
        let mut servers = vec![];
        if let Some(url) = url {
            if caps["mcpCapabilities"]["http"] != true {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "managed agy requires HTTP MCP",
                ));
            }
            servers.push(json!({"type":"http","name":"axo","url":url,"headers":[]}));
        }
        let mut params =
            json!({"cwd":cwd.to_str().ok_or(io::ErrorKind::InvalidInput)?,"mcpServers":servers});
        let method = if let Some(session) = previous {
            if caps["loadSession"] != true {
                return Err(io::ErrorKind::Unsupported.into());
            }
            params["sessionId"] = json!(session);
            "session/load"
        } else {
            "session/new"
        };
        let result = self.request(2, method, params).await?;
        self.options = result["configOptions"].clone();
        let session = previous
            .or_else(|| result["sessionId"].as_str())
            .filter(|s| !s.trim().is_empty() && s.len() <= 512 && !s.chars().any(char::is_control))
            .ok_or_else(invalid)?;
        if result.get("sessionId").is_some_and(|id| id != session) {
            return Err(invalid());
        }
        #[cfg(test)]
        {
            self.plan = Some(Entitlement::from_session(&result));
        }
        Ok(session.to_owned())
    }

    pub fn current(&self) -> Option<(&str, &str)> {
        selection(&self.options).ok()
    }

    pub fn models(&self) -> Vec<axo_protocol::PiModelInfo> {
        let Some(entries) = self.option("model").and_then(|v| v["options"].as_array()) else {
            return vec![];
        };
        entries
            .iter()
            .filter_map(|v| {
                let id = v["value"].as_str()?;
                let levels = if self.option("model")?["currentValue"] == id {
                    self.option("thought_level")
                        .and_then(|v| v["options"].as_array())
                        .into_iter()
                        .flatten()
                        .filter_map(|v| serde_json::from_value(v["value"].clone()).ok())
                        .collect()
                } else {
                    vec![]
                };
                crate::catalog::model(
                    crate::antigravity::NAME,
                    id,
                    v["name"].as_str().unwrap_or(id),
                    levels,
                )
            })
            .take(300)
            .collect()
    }

    fn option(&self, key: &str) -> Option<&Value> {
        self.options
            .as_array()?
            .iter()
            .find(|entry| entry["id"] == key)
    }

    pub fn offers(&self, key: &str, value: &str) -> bool {
        self.option(key)
            .and_then(|entry| entry["options"].as_array())
            .is_some_and(|choices| choices.iter().any(|choice| choice["value"] == value))
    }

    pub async fn configure(
        &mut self,
        id: &mut u64,
        session: &str,
        model: &str,
        effort: Option<&str>,
    ) -> io::Result<()> {
        for (key, value) in
            std::iter::once(("model", model)).chain(effort.map(|level| ("thought_level", level)))
        {
            if !self.offers(key, value) {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "agy does not offer the requested setting",
                ));
            }
            *id += 1;
            let result = self
                .request(
                    *id,
                    "session/set_config_option",
                    json!({
                        "sessionId":session,"configId":key,"value":value
                    }),
                )
                .await?;
            self.options = result["configOptions"].clone();
            selection(&self.options)?;
            if self
                .option(key)
                .is_none_or(|entry| entry["currentValue"] != value)
                || self
                    .option("model")
                    .is_none_or(|entry| entry["currentValue"] != model)
            {
                return Err(io::Error::other(
                    "agy did not confirm the requested model and effort",
                ));
            }
        }
        Ok(())
    }

    pub async fn close_session(&mut self, session: &str) -> io::Result<()> {
        self.request(0, "session/close", json!({"sessionId":session}))
            .await?;
        Ok(())
    }
}

fn configuration<'a>(frame: &'a Value, session: &str) -> Option<&'a Value> {
    let params = &frame["params"];
    let update = &params["update"];
    (frame["method"] == "session/update"
        && params["sessionId"] == session
        && update["sessionUpdate"] == "config_option_update")
        .then_some(&update["configOptions"])
}

fn selection(options: &Value) -> io::Result<(&str, &str)> {
    let current = |key: &str| {
        let mut matches = options
            .as_array()
            .ok_or_else(invalid)?
            .iter()
            .filter(|entry| entry["id"] == key);
        let value = matches
            .next()
            .and_then(|entry| entry["currentValue"].as_str())
            .ok_or_else(invalid)?;
        if matches.next().is_some() || value.is_empty() {
            return Err(invalid());
        }
        Ok(value)
    };
    Ok((current("model")?, current("thought_level")?))
}

// Own only the private group created by process_group(0). Descendants that
// create a separate session require an OS containment boundary.
struct ProcessGroup(libc::pid_t);

impl ProcessGroup {
    async fn wait_for_exit(&self) -> io::Result<()> {
        loop {
            {
                // SAFETY: zeroed output storage, our unreaped child, non-reaping wait.
                let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
                let rc = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        self.0 as libc::id_t,
                        &mut info,
                        libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                    )
                };
                if rc < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                } else if info.si_signo == libc::SIGCHLD {
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn terminate(&mut self, _exited: bool) -> io::Result<()> {
        if self.0 <= 1 {
            return Ok(());
        }
        // SAFETY: the group leader has not been reaped, and is our own child.
        if unsafe { libc::kill(-self.0, libc::SIGKILL) } != 0 {
            let error = io::Error::last_os_error();
            // Darwin reports EPERM for a group containing only a zombie.
            // Verify membership before treating this as an empty group.
            #[cfg(target_os = "macos")]
            if _exited && error.raw_os_error() == Some(libc::EPERM) {
                let mut members = [0 as libc::pid_t; 2];
                // SAFETY: pass a writable two-pid array and its byte size.
                let count = unsafe {
                    libc::proc_listpgrppids(
                        self.0,
                        members.as_mut_ptr().cast(),
                        std::mem::size_of_val(&members) as i32,
                    )
                };
                if count == 0 || (count == 1 && members[0] == self.0) {
                    self.0 = 0;
                    return Ok(());
                }
            }
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
        self.0 = 0;
        Ok(())
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        let _ = self.terminate(false);
    }
}
