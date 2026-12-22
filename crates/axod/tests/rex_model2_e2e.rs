//! Live E2E verification of RFD0102 (Rex-Owned Sessions, Model 2) driving the real `axod`
//! binary and `axod hook claude` subprocess over a real Unix socket:
//! 1. Auto-adoption from a Rex block via `axod hook claude` with kernel `ppid` ancestry proof.
//! 2. Forged `REX_BLOCK` / `AXO_SESSION_ID` from a sibling process is rejected (`NOT_THAT_SESSION`).
//! 3. `SIGKILL` + restart of `axod` mid-turn leaves the running agent alive and reconnects hooks.
//! 4. `SIGKILL` of `axod` during a blocking `PermissionRequest` makes `axod hook claude` exit 0
//!    with empty stdout (fail-safe to local TUI prompt, zero hang).
//! 5. Archiving an `Attached` Session calls `rex block close` and removes it from open Sessions.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

fn axod_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_axod"))
}

struct GuardedChild(Child);
impl Drop for GuardedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn rpc_call(socket: &Path, method: &str, params: Value) -> Value {
    let mut stream = UnixStream::connect(socket).expect("connect axod.sock");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    writeln!(stream, "{req}").unwrap();
    stream.flush().unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(&line).expect("valid json-rpc reply")
}

fn wait_for_socket(socket: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if UnixStream::connect(socket).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("axod never opened socket {}", socket.display());
}

fn spawn_axod(server_dir: &Path, socket: &Path, fake_rex: &Path) -> GuardedChild {
    let child = Command::new(axod_bin())
        .args([
            "--server-dir",
            server_dir.to_str().unwrap(),
            "--socket",
            socket.to_str().unwrap(),
            "--host-credentials",
            "files",
        ])
        .env("AXO_REX_EXECUTABLE", fake_rex)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn axod");
    wait_for_socket(socket);
    GuardedChild(child)
}

fn write_fake_rex(dir: &Path, log_file: &Path, pid_file: &Path) -> PathBuf {
    let script = dir.join("fake-rex");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
echo "$@" >> "{log}"
PID=$(cat "{pid_file}")
case "$1 $2" in
  "session ls")
    echo '{{"sessions":[{{"session_id":"session:work","label":"work"}}]}}'
    ;;
  "block ls")
    echo '{{"blocks":[{{"block_id":"block:live","window_id":"window:1","placement":"placed"}}]}}'
    ;;
  "block inspect")
    echo '{{"session_id":"session:work","block":{{"window_id":"window:1"}}}}'
    ;;
  "block call")
    echo "{{\"last_exit\":null,\"child\":{{\"pid\":$PID,\"name\":\"claude\",\"cwd\":\"{cwd}\"}},\"foreground\":{{\"pid\":$PID}}}}"
    ;;
  "events --json")
    sleep 60
    ;;
  *)
    exit 0
    ;;
esac
"#,
            log = log_file.display(),
            pid_file = pid_file.display(),
            cwd = dir.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[test]
fn live_axod_sigkill_survival_blocking_approval_failsafe_and_forged_caller_rejection() {
    let dir = PathBuf::from(format!(
        "/tmp/axo-m2-e2e-{}",
        &axo_protocol::new_uuid_v4().unwrap().replace('-', "")[..10]
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let server_dir = dir.join("server");
    std::fs::create_dir_all(&server_dir).unwrap();
    let socket = dir.join("axod.sock");
    let rex_log = dir.join("rex.log");
    let pid_file = dir.join("block.pid");

    // This test process acts as the live Rex block's root process so hooks spawned by this test
    // genuinely descend from `block:live`'s root PID in the kernel process tree.
    std::fs::write(&pid_file, std::process::id().to_string()).unwrap();
    let fake_rex = write_fake_rex(&dir, &rex_log, &pid_file);

    // Also spawn an unrelated agent-standin process to verify SIGKILL of axod never kills it.
    let mut agent_standin = GuardedChild(
        Command::new("/bin/sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

    // 1. Start real axod and auto-adopt via real `axod hook claude`.
    let mut axod = spawn_axod(&server_dir, &socket, &fake_rex);
    let run_hook = |payload: Value| {
        let mut child = Command::new(axod_bin())
            .args(["--socket", socket.to_str().unwrap(), "hook", "claude"])
            .env("REX_BLOCK", "block:live")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn axod hook claude");
        writeln!(child.stdin.take().unwrap(), "{payload}").unwrap();
        child.wait_with_output().unwrap()
    };

    let out = run_hook(json!({
        "hook_event_name": "SessionStart",
        "session_id": "claude-e2e-uuid-1",
        "cwd": dir.to_string_lossy(),
    }));
    assert!(out.status.success());

    let out = run_hook(json!({
        "hook_event_name": "UserPromptSubmit",
        "session_id": "claude-e2e-uuid-1",
        "cwd": dir.to_string_lossy(),
    }));
    assert!(out.status.success());

    let list = rpc_call(&socket, "axo.session.list", json!({}));
    let sessions = list["result"]["sessions"].as_array().expect("sessions array");
    assert_eq!(sessions.len(), 1);
    let session_id = sessions[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(sessions[0]["status"], "working");
    assert_eq!(sessions[0]["attachment"], "attached");
    assert_eq!(sessions[0]["rexBlockId"], "block:live");

    // 2. Forged REX_BLOCK from a sibling process (change block.pid to agent_standin so this test
    // process does NOT descend from it) is rejected with NOT_THAT_SESSION (-32099).
    std::fs::write(&pid_file, agent_standin.0.id().to_string()).unwrap();
    let forged = rpc_call(
        &socket,
        "axo.hook.event",
        json!({
            "harness": "claude",
            "rexBlockId": "block:live",
            "payload": {
                "hook_event_name": "Stop",
                "session_id": "claude-e2e-uuid-1",
            }
        }),
    );
    assert_eq!(forged["error"]["code"], -32099, "forged sibling must be rejected");
    // Restore block.pid to this process for legitimate descendant hooks.
    std::fs::write(&pid_file, std::process::id().to_string()).unwrap();

    // 3. SIGKILL axod during active turn -> agent_standin stays alive, restart axod -> Session
    // survives and `Stop` hook reconnects cleanly.
    axod.0.kill().unwrap();
    axod.0.wait().unwrap();
    assert!(
        agent_standin.0.try_wait().unwrap().is_none(),
        "axod SIGKILL must never kill running agents"
    );
    let mut axod = spawn_axod(&server_dir, &socket, &fake_rex);
    let list_after = rpc_call(&socket, "axo.session.list", json!({}));
    assert_eq!(list_after["result"]["sessions"].as_array().unwrap().len(), 1);
    let out = run_hook(json!({
        "hook_event_name": "Stop",
        "session_id": "claude-e2e-uuid-1",
        "cwd": dir.to_string_lossy(),
    }));
    assert!(out.status.success());
    let list_ready = rpc_call(&socket, "axo.session.list", json!({}));
    assert_eq!(list_ready["result"]["sessions"][0]["status"], "ready");

    // 4. Blocking PermissionRequest hook: SIGKILL axod mid-approval -> hook exits 0 with empty
    // stdout (fail-safe to Claude's local TUI prompt, zero hang).
    let mut blocking_hook = Command::new(axod_bin())
        .args(["--socket", socket.to_str().unwrap(), "hook", "claude"])
        .env("REX_BLOCK", "block:live")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        blocking_hook.stdin.take().unwrap(),
        "{}",
        json!({
            "hook_event_name": "PermissionRequest",
            "session_id": "claude-e2e-uuid-1",
            "tool_name": "Bash",
            "tool_input": { "command": "rm -rf /tmp/demo" },
        })
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let pending = rpc_call(&socket, "axo.elicitation.list", json!({}));
        if pending["result"]["elicitations"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
        {
            break;
        }
        assert!(Instant::now() < deadline, "PermissionRequest never created elicitation");
        std::thread::sleep(Duration::from_millis(25));
    }
    axod.0.kill().unwrap();
    axod.0.wait().unwrap();
    let hook_out = blocking_hook.wait_with_output().unwrap();
    assert!(hook_out.status.success(), "hook must fail-safe with exit 0");
    assert!(
        hook_out.stdout.is_empty(),
        "hook must print empty stdout on axod disconnect so Claude falls back to local TUI"
    );

    // 5. Restart axod and archive the Attached Session -> closes live Rex block and removes Session.
    let _axod = spawn_axod(&server_dir, &socket, &fake_rex);
    let closed = rpc_call(&socket, "axo.session.close", json!({ "sessionId": session_id }));
    assert_eq!(closed["result"]["archivedSessionId"], session_id);
    let list_final = rpc_call(&socket, "axo.session.list", json!({}));
    assert!(list_final["result"]["sessions"].as_array().unwrap().is_empty());
    let calls = std::fs::read_to_string(&rex_log).unwrap();
    assert!(
        calls.contains("block close -s session:work block:live"),
        "archiving Attached Session must close live Rex block; got:\n{calls}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
