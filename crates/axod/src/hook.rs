//! `axod hook <claude|agy|codex>` (RFD0102): fast, fail-safe command-hook forwarder over
//! `axod`'s stable local Unix socket.
//!
//! Reads the harness's JSON payload from stdin, attaches `REX_BLOCK` and `AXO_SESSION_ID` hints
//! from the environment, and forwards `axo.hook.event` to `axod`. If `axod` is down, restarts
//! mid-approval, or returns no decision, prints nothing and exits 0 so the harness falls back
//! cleanly to its local TUI prompt.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use axo_protocol::SessionId;
use axo_protocol::rpc::{HookEvent, HookEventResult, method};
use serde_json::{Value, json};

const MAX_HOOK_BYTES: u64 = 8 * 1024 * 1024;
const NON_BLOCKING_TIMEOUT: Duration = Duration::from_secs(2);
const BLOCKING_APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) fn run(harness: &str, socket_override: Option<PathBuf>) {
    let mut raw = String::new();
    let _ = io::stdin().take(MAX_HOOK_BYTES).read_to_string(&mut raw);
    let payload: Value = match serde_json::from_str(raw.trim()) {
        Ok(value) => value,
        Err(_) => return,
    };

    let socket_path = socket_override
        .or_else(|| std::env::var_os("AXO_SOCKET").map(PathBuf::from))
        .or_else(|| {
            axo_server::default_server_directory()
                .ok()
                .map(|dir| dir.join("axod.sock"))
        });
    let Some(socket_path) = socket_path else {
        return;
    };

    let Ok(mut stream) = UnixStream::connect(&socket_path) else {
        return;
    };

    let is_blocking = payload
        .get("hook_event_name")
        .or_else(|| payload.get("hookEventName"))
        .and_then(Value::as_str)
        .is_some_and(|e| matches!(e, "PermissionRequest"));
    let timeout = if is_blocking {
        BLOCKING_APPROVAL_TIMEOUT
    } else {
        NON_BLOCKING_TIMEOUT
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(NON_BLOCKING_TIMEOUT));

    let rex_block_id = std::env::var("REX_BLOCK").ok().filter(|s| !s.is_empty());
    let session_id = std::env::var("AXO_SESSION_ID")
        .ok()
        .and_then(|s| SessionId::parse(&s));
    let params = HookEvent {
        harness: harness.to_owned(),
        rex_block_id,
        session_id,
        payload,
    };
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method::HOOK_EVENT,
        "params": params,
    });
    let Ok(mut line) = serde_json::to_string(&request) else {
        return;
    };
    line.push('\n');
    if stream.write_all(line.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }

    let mut reader = BufReader::new(stream);
    let mut reply_line = String::new();
    if reader.read_line(&mut reply_line).unwrap_or(0) == 0 {
        // axod disconnected or restarted mid-hook: fail safe to local TUI prompt.
        return;
    }
    let Ok(envelope) = serde_json::from_str::<Value>(&reply_line) else {
        return;
    };
    let Some(result_val) = envelope.get("result") else {
        return;
    };
    let Ok(result) = serde_json::from_value::<HookEventResult>(result_val.clone()) else {
        return;
    };
    if let Some(response) = result.response
        && let Ok(text) = serde_json::to_string(&response)
    {
        let _ = writeln!(io::stdout(), "{text}");
    }
}
