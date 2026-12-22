//! Private, per-launch hook configuration and socket. No project or user files are changed.
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

const LIMIT: usize = 1024 * 1024;

struct Directory(PathBuf);

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) struct Hooks {
    listener: UnixListener,
    root: Directory,
}

impl Hooks {
    pub(super) fn new() -> io::Result<Self> {
        // Keep the socket name within sockaddr_un even on macOS with a long TMPDIR.
        let path = PathBuf::from("/tmp").join(format!("axo-agy-{}", axo_protocol::new_uuid_v4()?));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let root = Directory(path);
        let listener = UnixListener::bind(root.0.join("events"))?;
        let workspace = root.0.join("config/.agents");
        fs::create_dir_all(&workspace)?;
        let callback =
            |kind: &str| json!({"type":"command","command":format!("\"$AXOD\" agy-hook {kind}")});
        fs::write(
            workspace.join("hooks.json"),
            serde_json::to_vec(&json!({
                "axo": {"PreInvocation":[callback("PreInvocation")],"Stop":[callback("Stop")],
                    "PreToolUse":[{"matcher":"call_mcp_tool","hooks":[
                        {"type":"command","command":"\"$AXOD\" agy-hook PreToolUse","timeout":315}
                    ]}]}
            }))?,
        )?;
        Ok(Self { listener, root })
    }

    pub(super) fn configure(&self, command: &mut Command) {
        let settings = json!({
            "queuedMessages": "queue",
            "statusLine": {
                "type": "command",
                "command": "\"$AXOD\" agy-hook status",
                "stack_with_default": true
            }
        });
        command
            .env("AXO_AGY_SOCKET", self.root.0.join("events"))
            .arg("--add-dir")
            .arg(self.root.0.join("config"))
            .arg("--settings")
            .arg(settings.to_string());
    }

    pub(super) async fn accept(&self) -> io::Result<UnixStream> {
        self.listener.accept().await.map(|(stream, _)| stream)
    }
}

pub(super) async fn read(socket: &mut UnixStream) -> io::Result<Value> {
    // Keep the write half open after the frame so EOF withdraws a pending question.
    tokio::time::timeout(Duration::from_secs(2), async {
        let len = socket.read_u32().await? as usize;
        if len > LIMIT {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut buffer = vec![0; len];
        socket.read_exact(&mut buffer).await?;
        serde_json::from_slice(&buffer).map_err(Into::into)
    })
    .await?
}

pub(super) async fn respond(mut socket: UnixStream, response: Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(&response)?;
    tokio::time::timeout(Duration::from_secs(2), socket.write_all(&bytes)).await??;
    socket.shutdown().await
}
