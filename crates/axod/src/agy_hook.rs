//! Forward a single AGY callback without starting a daemon, creating logs or
//! printing the incoming payload (the status line includes account details).
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

const LIMIT: u64 = 1024 * 1024;

/// The event comes from our own hook command, so we can still return the
/// right policy response when AGY's stdin is corrupt or too large to parse.
pub(super) fn run(kind: &str) -> io::Result<()> {
    let response = match forward(kind) {
        Ok(output) => output,
        Err(_) if kind == "PreToolUse" => serde_json::json!({
            "decision":"deny","reason":"Axo approval unavailable."
        }),
        Err(_) if kind == "PreInvocation" => serde_json::json!({
            "terminationBehavior":"terminate",
            "injectSteps":[{"errorMessage":{"userMessage":"Axo session unavailable."}}]
        }),
        Err(_) => return Ok(()),
    };
    if !response.is_null() {
        serde_json::to_writer(io::stdout().lock(), &response)?;
    }
    Ok(())
}

fn bounded(reader: impl Read) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    reader.take(LIMIT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(data)
}

fn forward(kind: &str) -> io::Result<serde_json::Value> {
    let data = bounded(io::stdin().lock())?;
    let frame: serde_json::Value = serde_json::from_slice(&data)?;
    let valid = match kind {
        "PreToolUse" | "PreInvocation" | "Stop" => frame["hookEventName"] == kind,
        "status" => frame.is_object() && frame.get("hookEventName").is_none(),
        _ => false,
    };
    if !valid {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let path = std::env::var_os("AXO_AGY_SOCKET").ok_or(io::ErrorKind::NotConnected)?;
    let mut socket = UnixStream::connect(path)?;
    socket.set_write_timeout(Some(Duration::from_secs(2)))?;
    socket.set_read_timeout(Some(Duration::from_secs(if kind == "PreToolUse" {
        305
    } else {
        5
    })))?;
    socket.write_all(&(data.len() as u32).to_be_bytes())?;
    socket.write_all(&data)?;
    let response: serde_json::Value = serde_json::from_slice(&bounded(socket)?)?;
    let valid = match kind {
        "status" => response.is_null(),
        "PreToolUse" => {
            response.as_object().is_some_and(|map| map.is_empty())
                || matches!(response["decision"].as_str(), Some("auto_approve" | "deny"))
        }
        _ => response.is_object(),
    };
    if !valid {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(response)
}
