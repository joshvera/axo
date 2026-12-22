//! Rex CLI client for `axod` (RFD0102): owns all Rex session/window/block inspection,
//! spawning, focusing, renaming, input delivery, closing, and `rex events --json` streaming.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

/// Default Rex session label when creating the fallback session for Axo-launched tabs.
pub const DEFAULT_AXO_SESSION_LABEL: &str = "Axo";

/// Default timeout for non-streaming Rex CLI commands.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

/// Remembered Rex session where an Axo Session last lived.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct RexSessionPreference {
    pub session_id: String,
    pub label: Option<String>,
}

/// A Rex session returned by `rex session ls --json`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct RexSession {
    pub session_id: String,
    #[serde(default)]
    pub label: Option<String>,
}

/// Summary of a Rex block returned by `rex block ls -s <session> --json`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct RexBlockSummary {
    pub block_id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub window_id: Option<String>,
    #[serde(default)]
    pub placement: Option<String>,
}

/// Live location of a Rex block returned by `rex block inspect`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RexBlockLocation {
    pub session_id: String,
    pub window_id: Option<String>,
    pub block_id: String,
}

/// Process details of a live Rex block returned by `rex block call process`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RexBlockProcess {
    pub child_pid: Option<u32>,
    pub child_name: Option<String>,
    pub child_cwd: Option<PathBuf>,
    pub foreground_pid: Option<u32>,
    pub foreground_name: Option<String>,
    pub foreground_cwd: Option<PathBuf>,
    pub exited: bool,
    pub exit_code: Option<i32>,
}

/// Result of launching a new Rex window/session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RexLaunchOutcome {
    pub session_id: String,
    pub session_label: Option<String>,
    pub window_id: Option<String>,
    pub block_id: String,
}

/// Events decoded from `rex events --json` (newline-delimited JSON).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RexServerEvent {
    SessionCreated {
        session_id: String,
        label: Option<String>,
    },
    SessionDestroyed {
        session_id: String,
    },
    SessionLabelChanged {
        session_id: String,
        label: Option<String>,
    },
    WindowCreated {
        session_id: String,
        window_id: String,
        label: Option<String>,
    },
    WindowClosed {
        session_id: String,
        window_id: String,
    },
    WindowLabelChanged {
        session_id: String,
        window_id: String,
        label: String,
    },
    BlockCreated {
        session_id: String,
        block_id: String,
    },
    BlockClosed {
        session_id: String,
        block_id: String,
    },
}

impl RexServerEvent {
    /// Parses one JSON line from `rex events --json`. Unknown event types return `None`.
    pub fn parse(line: &str) -> Option<Self> {
        #[derive(Deserialize)]
        struct Envelope {
            #[serde(rename = "type")]
            kind: String,
            payload: Option<Payload>,
        }
        #[derive(Deserialize)]
        struct Payload {
            session: Option<RexSession>,
            session_id: Option<String>,
            event: Option<InnerEvent>,
        }
        #[derive(Deserialize)]
        struct InnerEvent {
            #[serde(rename = "type")]
            kind: String,
            payload: Option<InnerPayload>,
        }
        #[derive(Deserialize)]
        struct InnerPayload {
            window_id: Option<String>,
            block_id: Option<String>,
            label: Option<String>,
        }

        let env: Envelope = serde_json::from_str(line).ok()?;
        let payload = env.payload?;
        match env.kind.as_str() {
            "session_created" => {
                let session = payload.session?;
                Some(Self::SessionCreated {
                    session_id: session.session_id,
                    label: session.label,
                })
            }
            "session_destroyed" => Some(Self::SessionDestroyed {
                session_id: payload.session_id?,
            }),
            "session_event" => {
                let session_id = payload.session_id?;
                let inner = payload.event?;
                let inner_payload = inner.payload;
                match inner.kind.as_str() {
                    "session_label_changed" => Some(Self::SessionLabelChanged {
                        session_id,
                        label: inner_payload.and_then(|p| p.label),
                    }),
                    "window_created" => {
                        let p = inner_payload?;
                        Some(Self::WindowCreated {
                            session_id,
                            window_id: p.window_id?,
                            label: p.label,
                        })
                    }
                    "window_closed" => Some(Self::WindowClosed {
                        session_id,
                        window_id: inner_payload?.window_id?,
                    }),
                    "window_label_changed" => {
                        let p = inner_payload?;
                        Some(Self::WindowLabelChanged {
                            session_id,
                            window_id: p.window_id?,
                            label: p.label?,
                        })
                    }
                    "block_created" => Some(Self::BlockCreated {
                        session_id,
                        block_id: inner_payload?.block_id?,
                    }),
                    "block_closed" => Some(Self::BlockClosed {
                        session_id,
                        block_id: inner_payload?.block_id?,
                    }),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

/// Filters out empty labels and Rex's auto-generated default window titles (`Window 89abcdef`).
pub fn valid_user_tab_label(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    if let Some(suffix) = trimmed.strip_prefix("Window ")
        && suffix.len() >= 6
        && suffix.chars().all(|c| c.is_ascii_hexdigit())
    {
        return None;
    }
    Some(trimmed)
}

/// Sanitizes a window label for passing to `rex window new` / `rex window rename`.
pub fn sanitize_label(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Discovers the installed `rex` executable on macOS/Linux.
pub fn discover_rex_cli() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("AXO_REX_EXECUTABLE") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join("rex");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let mut candidates = vec![
        PathBuf::from("/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex"),
        PathBuf::from("/opt/homebrew/bin/rex"),
        PathBuf::from("/usr/local/bin/rex"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        candidates.push(home.join(".local/bin/rex"));
        candidates.push(
            home.join("Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex"),
        );
    }
    candidates.into_iter().find(|path| path.is_file())
}

/// Resolves which Rex session a newly launched Axo tab should open in:
/// 1. Exact match on `preferred.session_id`,
/// 2. Label match on `preferred.label`,
/// 3. Fallback to the default `"Axo"` session.
pub fn resolve_target_session<'a>(
    sessions: &'a [RexSession],
    preferred: Option<&RexSessionPreference>,
) -> Option<&'a RexSession> {
    if let Some(pref) = preferred {
        if let Some(exact) = sessions.iter().find(|s| s.session_id == pref.session_id) {
            return Some(exact);
        }
        if let Some(label) = pref.label.as_deref().filter(|l| !l.is_empty())
            && let Some(by_label) = sessions.iter().find(|s| s.label.as_deref() == Some(label))
        {
            return Some(by_label);
        }
    }
    sessions
        .iter()
        .find(|s| s.label.as_deref() == Some(DEFAULT_AXO_SESSION_LABEL))
}

/// Thin async client wrapping the `rex` CLI.
#[derive(Clone, Debug)]
pub struct RexClient {
    executable: PathBuf,
}

impl RexClient {
    pub fn new(executable: PathBuf) -> Self {
        Self { executable }
    }

    pub fn discover() -> io::Result<Self> {
        discover_rex_cli().map(Self::new).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "Rex CLI not found; install Rex or set AXO_REX_EXECUTABLE",
            )
        })
    }

    pub fn executable(&self) -> &Path {
        &self.executable
    }

    async fn run(&self, args: &[String]) -> io::Result<Vec<u8>> {
        let mut command = Command::new(&self.executable);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let output = tokio::time::timeout(COMMAND_TIMEOUT, command.output())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "rex command timed out"))??;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let message = if stderr.is_empty() {
                format!("rex {:?} failed with {}", args.first(), output.status)
            } else {
                stderr
            };
            return Err(io::Error::other(message));
        }
        Ok(output.stdout)
    }

    pub async fn list_sessions(&self) -> io::Result<Vec<RexSession>> {
        #[derive(Deserialize)]
        struct Response {
            #[serde(default)]
            sessions: Vec<RexSession>,
        }
        let stdout = self
            .run(&["session".into(), "ls".into(), "--json".into()])
            .await?;
        let parsed: Response = serde_json::from_slice(&stdout).map_err(io::Error::other)?;
        Ok(parsed.sessions)
    }

    pub async fn list_blocks(&self, session_id: &str) -> io::Result<Vec<RexBlockSummary>> {
        #[derive(Deserialize)]
        struct Response {
            #[serde(default)]
            blocks: Vec<RexBlockSummary>,
        }
        let stdout = self
            .run(&[
                "block".into(),
                "ls".into(),
                "-s".into(),
                session_id.into(),
                "--json".into(),
            ])
            .await?;
        let parsed: Response = serde_json::from_slice(&stdout).map_err(io::Error::other)?;
        Ok(parsed.blocks)
    }

    pub async fn inspect_block(&self, block_id: &str) -> io::Result<RexBlockLocation> {
        #[derive(Deserialize)]
        struct Response {
            session_id: String,
            block: BlockInfo,
        }
        #[derive(Deserialize)]
        struct BlockInfo {
            window_id: Option<String>,
        }
        let stdout = self
            .run(&[
                "block".into(),
                "inspect".into(),
                "-s".into(),
                block_id.into(),
                block_id.into(),
                "--json".into(),
            ])
            .await?;
        let parsed: Response = serde_json::from_slice(&stdout).map_err(io::Error::other)?;
        Ok(RexBlockLocation {
            session_id: parsed.session_id,
            window_id: parsed.block.window_id,
            block_id: block_id.to_owned(),
        })
    }

    /// Queries the live root child process of `block_id` via `rex block call process`.
    pub async fn block_process(&self, block_id: &str) -> io::Result<RexBlockProcess> {
        #[derive(Deserialize)]
        struct ProcInfo {
            pid: Option<u32>,
            name: Option<String>,
            cwd: Option<PathBuf>,
        }
        #[derive(Deserialize)]
        struct Response {
            last_exit: Option<serde_json::Value>,
            child: Option<ProcInfo>,
            foreground: Option<ProcInfo>,
        }
        let stdout = self
            .run(&[
                "block".into(),
                "call".into(),
                "process".into(),
                "-s".into(),
                block_id.into(),
                "-b".into(),
                block_id.into(),
            ])
            .await?;
        let parsed: Response = serde_json::from_slice(&stdout).map_err(io::Error::other)?;
        let child = parsed.child;
        let fg = parsed.foreground;
        let exit_code = parsed.last_exit.as_ref().and_then(|v| {
            v.as_i64()
                .or_else(|| v.get("code").and_then(serde_json::Value::as_i64))
                .or_else(|| v.get("exit_code").and_then(serde_json::Value::as_i64))
                .or_else(|| v.get("status").and_then(serde_json::Value::as_i64))
                .and_then(|n| i32::try_from(n).ok())
        });
        Ok(RexBlockProcess {
            child_pid: child.as_ref().and_then(|c| c.pid),
            child_name: child.as_ref().and_then(|c| c.name.clone()),
            child_cwd: child.and_then(|c| c.cwd),
            foreground_pid: fg.as_ref().and_then(|f| f.pid),
            foreground_name: fg.as_ref().and_then(|f| f.name.clone()),
            foreground_cwd: fg.and_then(|f| f.cwd),
            exited: parsed.last_exit.is_some(),
            exit_code,
        })
    }

    /// Spawns `command` directly inside a new Rex window/tab in the preferred (or fallback `Axo`)
    /// Rex session.
    pub async fn spawn_in_session(
        &self,
        preferred: Option<&RexSessionPreference>,
        folder: &Path,
        window_label: Option<&str>,
        env: &BTreeMap<String, String>,
        command: &[String],
    ) -> io::Result<RexLaunchOutcome> {
        if command.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "command must not be empty",
            ));
        }
        let sessions = self.list_sessions().await.unwrap_or_default();
        let clean_label = sanitize_label(window_label);
        if let Some(target) = resolve_target_session(&sessions, preferred) {
            #[derive(Deserialize)]
            struct WindowNewResponse {
                window_id: Option<String>,
                block_ids: Option<Vec<String>>,
            }
            let mut args = vec![
                "window".into(),
                "new".into(),
                "-s".into(),
                target.session_id.clone(),
                "-c".into(),
                folder.to_string_lossy().into_owned(),
                "--shell=none".into(),
                "--json".into(),
            ];
            for (k, v) in env {
                args.push("--env".into());
                args.push(format!("{k}={v}"));
            }
            if let Some(label) = clean_label {
                args.push(label);
            }
            args.push("--".into());
            args.extend(command.iter().cloned());
            let stdout = self.run(&args).await?;
            let parsed: WindowNewResponse =
                serde_json::from_slice(&stdout).map_err(io::Error::other)?;
            let block_id = parsed
                .block_ids
                .and_then(|mut ids| ids.drain(..).next())
                .ok_or_else(|| io::Error::other("rex window new returned no block_id"))?;
            Ok(RexLaunchOutcome {
                session_id: target.session_id.clone(),
                session_label: target.label.clone(),
                window_id: parsed.window_id,
                block_id,
            })
        } else {
            #[derive(Deserialize)]
            struct InitialWindow {
                window_id: Option<String>,
                block_ids: Option<Vec<String>>,
            }
            #[derive(Deserialize)]
            struct SessionNewResponse {
                session_id: String,
                initial_windows: Option<Vec<InitialWindow>>,
            }
            let mut args = vec![
                "new".into(),
                DEFAULT_AXO_SESSION_LABEL.into(),
                "-c".into(),
                folder.to_string_lossy().into_owned(),
                "--shell=none".into(),
                "--json".into(),
            ];
            for (k, v) in env {
                args.push("--env".into());
                args.push(format!("{k}={v}"));
            }
            if let Some(label) = clean_label {
                args.push("--window".into());
                args.push(label);
            }
            args.push("--".into());
            args.extend(command.iter().cloned());
            let stdout = self.run(&args).await?;
            let parsed: SessionNewResponse =
                serde_json::from_slice(&stdout).map_err(io::Error::other)?;
            let initial = parsed.initial_windows.and_then(|mut w| w.drain(..).next());
            let window_id = initial.as_ref().and_then(|w| w.window_id.clone());
            let block_id = initial
                .and_then(|w| w.block_ids)
                .and_then(|mut ids| ids.drain(..).next())
                .ok_or_else(|| io::Error::other("rex new returned no block_id"))?;
            Ok(RexLaunchOutcome {
                session_id: parsed.session_id,
                session_label: Some(DEFAULT_AXO_SESSION_LABEL.to_owned()),
                window_id,
                block_id,
            })
        }
    }

    /// Focuses `block_id` inside its Rex session and selects its window in the connected Rex app
    /// client if one is attached.
    pub async fn focus_block(&self, block_id: &str) -> io::Result<RexBlockLocation> {
        let location = self.inspect_block(block_id).await?;
        let _ = self
            .run(&[
                "focus".into(),
                "-s".into(),
                location.session_id.clone(),
                block_id.into(),
            ])
            .await?;
        if let Ok(Some(client_id)) = self.connected_app_client_id().await {
            let mut args = vec![
                "-C".into(),
                client_id,
                "do".into(),
                "session.select".into(),
                format!("session_id={}", location.session_id),
            ];
            if let Some(window_id) = &location.window_id {
                args.push(format!("window_id={window_id}"));
            }
            let _ = self.run(&args).await;
        }
        Ok(location)
    }

    async fn connected_app_client_id(&self) -> io::Result<Option<String>> {
        #[derive(Deserialize)]
        struct ClientInfo {
            kind: Option<String>,
            name: Option<String>,
        }
        #[derive(Deserialize)]
        struct Client {
            client_id: String,
            info: Option<ClientInfo>,
            connection_state: Option<String>,
        }
        #[derive(Deserialize)]
        struct Response {
            #[serde(default)]
            clients: Vec<Client>,
        }
        let stdout = self
            .run(&["client".into(), "ls".into(), "--json".into()])
            .await?;
        let parsed: Response = serde_json::from_slice(&stdout).map_err(io::Error::other)?;
        let connected: Vec<_> = parsed
            .clients
            .into_iter()
            .filter(|c| {
                c.connection_state.as_deref() == Some("connected")
                    && c.info.as_ref().and_then(|i| i.kind.as_deref()) == Some("app")
            })
            .collect();
        let preferred = connected
            .iter()
            .find(|c| c.info.as_ref().and_then(|i| i.name.as_deref()) == Some("Rex"))
            .or_else(|| connected.first());
        Ok(preferred.map(|c| c.client_id.clone()))
    }

    /// Renames a Rex window (`rex window rename -s <session_id> <window_id> <label>`).
    pub async fn rename_window(
        &self,
        session_id: &str,
        window_id: &str,
        label: &str,
    ) -> io::Result<()> {
        let clean = sanitize_label(Some(label))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid window label"))?;
        let _ = self
            .run(&[
                "window".into(),
                "rename".into(),
                "-s".into(),
                session_id.into(),
                window_id.into(),
                clean,
            ])
            .await?;
        Ok(())
    }

    /// Sends raw text to `block_id` (`rex send -s <session_id> -b <block_id> <text>`).
    pub async fn send_text(&self, session_id: &str, block_id: &str, text: &str) -> io::Result<()> {
        let _ = self
            .run(&[
                "send".into(),
                "-s".into(),
                session_id.into(),
                "-b".into(),
                block_id.into(),
                text.into(),
            ])
            .await?;
        Ok(())
    }

    /// Sends text wrapped in bracketed paste markers (`\x1b[200~...\x1b[201~`) to `block_id`.
    pub async fn send_bracketed_paste(
        &self,
        session_id: &str,
        block_id: &str,
        text: &str,
    ) -> io::Result<()> {
        let sanitized = text.replace("\x1b[201~", "");
        let payload = format!("\x1b[200~{sanitized}\x1b[201~");
        self.send_text(session_id, block_id, &payload).await
    }

    /// Sends one or more keys to `block_id` (`rex send-key -s <session_id> -b <block_id> <key>`).
    pub async fn send_key(&self, session_id: &str, block_id: &str, key: &str) -> io::Result<()> {
        let _ = self
            .run(&[
                "send-key".into(),
                "-s".into(),
                session_id.into(),
                "-b".into(),
                block_id.into(),
                key.into(),
            ])
            .await?;
        Ok(())
    }

    /// Closes a Rex block (`rex block close -s <session_id> <block_id>`).
    pub async fn close_block(&self, session_id: &str, block_id: &str) -> io::Result<()> {
        let _ = self
            .run(&[
                "block".into(),
                "close".into(),
                "-s".into(),
                session_id.into(),
                block_id.into(),
            ])
            .await?;
        Ok(())
    }

    /// Spawns `rex events --json` and streams parsed [`RexServerEvent`]s until EOF or drop.
    pub fn spawn_event_stream(&self) -> io::Result<(mpsc::Receiver<RexServerEvent>, EventStreamGuard)> {
        let mut child = Command::new(&self.executable)
            .args(["events", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("rex events stdout missing"))?;
        let (tx, rx) = mpsc::channel(256);
        let task = tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(event) = RexServerEvent::parse(&line)
                    && tx.send(event).await.is_err()
                {
                    break;
                }
            }
            let _ = child.kill().await;
        });
        Ok((rx, EventStreamGuard { task }))
    }
}

/// Aborts the background `rex events --json` reader and kills the child process when dropped.
pub struct EventStreamGuard {
    task: tokio::task::JoinHandle<()>,
}

impl Drop for EventStreamGuard {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Ensures any lingering child handle is dropped cleanly.
#[allow(dead_code)]
fn _assert_child_send(_c: Child) {}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn parses_rex_server_events_and_filters_default_window_labels() {
        let created = r#"{"type":"session_created","payload":{"session":{"session_id":"session:1","label":"work"}}}"#;
        assert_eq!(
            RexServerEvent::parse(created),
            Some(RexServerEvent::SessionCreated {
                session_id: "session:1".into(),
                label: Some("work".into()),
            })
        );
        let closed = r#"{"type":"session_event","payload":{"session_id":"session:1","event":{"type":"block_closed","payload":{"block_id":"block:abc"}}}}"#;
        assert_eq!(
            RexServerEvent::parse(closed),
            Some(RexServerEvent::BlockClosed {
                session_id: "session:1".into(),
                block_id: "block:abc".into(),
            })
        );
        let renamed = r#"{"type":"session_event","payload":{"session_id":"session:1","event":{"type":"window_label_changed","payload":{"window_id":"window:1","label":"Refactor"}}}}"#;
        assert_eq!(
            RexServerEvent::parse(renamed),
            Some(RexServerEvent::WindowLabelChanged {
                session_id: "session:1".into(),
                window_id: "window:1".into(),
                label: "Refactor".into(),
            })
        );

        assert_eq!(valid_user_tab_label("Window 89abcdef"), None);
        assert_eq!(valid_user_tab_label("-bad"), None);
        assert_eq!(valid_user_tab_label("  "), None);
        assert_eq!(valid_user_tab_label("  API Work  "), Some("API Work"));
    }

    #[test]
    fn resolves_target_session_by_id_then_label_then_axo_fallback() {
        let sessions = vec![
            RexSession {
                session_id: "s1".into(),
                label: Some("Axo".into()),
            },
            RexSession {
                session_id: "s2".into(),
                label: Some("backend".into()),
            },
        ];
        assert_eq!(
            resolve_target_session(
                &sessions,
                Some(&RexSessionPreference {
                    session_id: "s2".into(),
                    label: Some("other".into()),
                }),
            )
            .map(|s| s.session_id.as_str()),
            Some("s2")
        );
        assert_eq!(
            resolve_target_session(
                &sessions,
                Some(&RexSessionPreference {
                    session_id: "gone".into(),
                    label: Some("backend".into()),
                }),
            )
            .map(|s| s.session_id.as_str()),
            Some("s2")
        );
        assert_eq!(
            resolve_target_session(&sessions, None).map(|s| s.session_id.as_str()),
            Some("s1")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_rex_cli_roundtrips_inspect_process_spawn_send_and_events() {
        let dir = std::env::temp_dir().join(format!("axo-rex-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log_file = dir.join("calls.log");
        let script = dir.join("rex");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
echo "$@" >> "{log}"
case "$1 $2" in
  "session ls")
    echo '{{"sessions":[{{"session_id":"session:axo","label":"Axo"}}]}}'
    ;;
  "block inspect")
    echo '{{"session_id":"session:axo","block":{{"window_id":"window:1"}}}}'
    ;;
  "block call")
    echo '{{"last_exit":null,"child":{{"pid":4242,"name":"claude","cwd":"/tmp"}},"foreground":{{"pid":4242}}}}'
    ;;
  "window new")
    echo '{{"window_id":"window:2","block_ids":["block:2"]}}'
    ;;
  "client ls")
    echo '{{"clients":[{{"client_id":"client:1","connection_state":"connected","info":{{"kind":"app","name":"Rex"}}}}]}}'
    ;;
  "events --json")
    echo '{{"type":"session_event","payload":{{"session_id":"session:axo","event":{{"type":"block_closed","payload":{{"block_id":"block:2"}}}}}}}}'
    ;;
  *)
    exit 0
    ;;
esac
"#,
                log = log_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let client = RexClient::new(script);
        let sessions = client.list_sessions().await.unwrap();
        assert_eq!(sessions.len(), 1);

        let loc = client.inspect_block("block:1").await.unwrap();
        assert_eq!(loc.session_id, "session:axo");
        assert_eq!(loc.window_id.as_deref(), Some("window:1"));

        let proc_info = client.block_process("block:1").await.unwrap();
        assert_eq!(proc_info.child_pid, Some(4242));
        assert_eq!(proc_info.child_name.as_deref(), Some("claude"));
        assert!(!proc_info.exited);

        let mut env = BTreeMap::new();
        env.insert("AXO_SESSION_ID".into(), "sid-1".into());
        let outcome = client
            .spawn_in_session(
                None,
                Path::new("/tmp"),
                Some("My Tab"),
                &env,
                &["claude".into(), "--resume".into(), "uuid-1".into()],
            )
            .await
            .unwrap();
        assert_eq!(outcome.block_id, "block:2");
        assert_eq!(outcome.window_id.as_deref(), Some("window:2"));

        client
            .send_bracketed_paste("session:axo", "block:2", "hello")
            .await
            .unwrap();
        client.send_key("session:axo", "block:2", "enter").await.unwrap();
        client.close_block("session:axo", "block:2").await.unwrap();

        let (mut rx, _guard) = client.spawn_event_stream().unwrap();
        let ev = rx.recv().await.unwrap();
        assert_eq!(
            ev,
            RexServerEvent::BlockClosed {
                session_id: "session:axo".into(),
                block_id: "block:2".into(),
            }
        );

        let calls = std::fs::read_to_string(&log_file).unwrap();
        assert!(calls.contains("window new -s session:axo"));
        assert!(calls.contains("block close -s session:axo block:2"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
