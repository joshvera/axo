use super::*;
use CommandResult::{Accepted, Rejected};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use tokio::sync::mpsc;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);

#[tokio::test]
#[ignore = "manual, runs installed agy --version and ACP initialize only"]
async fn installed_initialize_only() {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let installed = discover(&home).await.unwrap();
    let capabilities = installed.probe().await.unwrap();
    eprintln!(
        "{} {} {}",
        installed.executable().display(),
        installed.version,
        capabilities
    );
    assert!(capabilities.is_object());
}

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap()
    }
}
impl Fixture {
    async fn start(
        script: &str,
    ) -> (
        Self,
        LinkCommands,
        mpsc::UnboundedReceiver<AgentEvent>,
        tokio::task::JoinHandle<()>,
    ) {
        let (home, installed) = Self::install(script).await;
        let (commands, requests) = command_channel();
        let (tx, rx) = mpsc::unbounded_channel();
        let cwd = home.0.clone();
        let task = tokio::spawn(async move {
            installed
                .run(&cwd, requests, |event| tx.send(event).is_ok())
                .await
        });
        (home, commands, rx, task)
    }

    async fn install(script: &str) -> (Self, Installed) {
        let home = Self(crate::test_directory());
        let bin = home.0.join(".local/bin/agy");
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin,format!(r#"#!/usr/bin/env python3
import json, os, sys
if sys.argv[1:] == ["--version"]:
    print("1.6.1")
    sys.exit()
assert sys.argv[1:6] == ["acp","--stdio","--sandbox","--disable-telemetry","--include-default-customizations=false"]
if len(sys.argv)>6:
    assert sys.argv[6]=="--gemini-dir" and sys.argv[8]=="--cli_log_file" and len(sys.argv)==10
def read():
    frame = json.loads(input())
    assert frame.pop("jsonrpc") == "2.0"
    return frame
def send(**fields):
    result=fields.get("result",dict())
    if "sessionId" in result and "_meta" not in result:
        result["_meta"]=dict(antigravity=dict(tier=dict(id="g1-ultra-tier",name="Google AI Ultra")))
    print(json.dumps(dict(jsonrpc="2.0", **fields)), flush=True)
def prompt(text):
    frame = read()
    assert frame["method"] == "session/prompt"
    assert frame["params"] == dict(sessionId="s",prompt=[dict(type="text",text=text)])
    return frame["id"]
def chunk(text, session="s"):
    send(method="session/update",params=dict(sessionId=session,update=dict(sessionUpdate="agent_message_chunk",content=dict(type="text",text=text))))
init = read()
assert init["method"] == "initialize" and init["params"] == dict(protocolVersion=1,clientCapabilities=dict())
send(id=init["id"],result=dict(protocolVersion=1,agentInfo=dict(name="Antigravity ACP Server",version="1.6.1"),agentCapabilities=dict(loadSession=True,sessionCapabilities=dict(close=dict()))))
def close():
    req=read()
    assert req["method"]=="session/close" and req["params"]==dict(sessionId="s")
    send(id=req["id"],result=dict())
    assert sys.stdin.read()==""
new = read()
assert new["method"] == "session/new" and new["params"] == dict(cwd=os.getcwd(),mcpServers=[])
{script}
"#)).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let installed = find(&SearchPlaces {
            home: home.0.clone(),
            path: vec![],
            explicit: None,
        })
        .await
        .unwrap();
        assert_eq!(installed.executable(), bin);
        (home, installed)
    }
}
#[tokio::test]
async fn denies_requests_streams_text_and_waits_for_cancel_before_reuse() {
    let (_home, commands, mut events, task) = Fixture::start(
        r#"
send(id="ask",method="session/request_permission",params=dict(options=[dict(kind="allow_always")]))
assert read() == dict(id="ask",result=dict(outcome=dict(outcome="cancelled")))
send(id=new["id"],result=dict(sessionId="s"))
first = prompt("hi")
send(id=first,method="terminal/create",params=dict())
reply = read()
assert reply["id"] == first and reply["error"]["code"] == -32601
chunk("foreign","other")
chunk("a")
chunk("β")
assert read() == dict(method="session/cancel",params=dict(sessionId="s"))
send(id=first,result=dict(stopReason="cancelled"))
second = prompt("next")
assert second != first
send(id=second,result=dict(stopReason="end_turn"))
close()
"#,
    )
    .await;
    assert_eq!(
        timeout(WAIT, events.recv()).await.unwrap(),
        Some(AgentEvent::Bound {
            agent_session_id: "s".into()
        })
    );
    assert_eq!(
        commands.cancel_turn(WAIT).await.unwrap(),
        Rejected(RejectReason::Idle)
    );
    assert_eq!(
        commands
            .send_message("hi", None, None, &[], WAIT)
            .await
            .unwrap(),
        Accepted
    );
    let Some(AgentEvent::Event {
        name,
        data,
        sequence: 1,
        ..
    }) = events.recv().await
    else {
        panic!("missing entitlement")
    };
    assert_eq!(name, "antigravity.entitlement");
    assert_eq!(data["tier"], "g1-ultra-tier");
    assert_eq!(data["eligible"], true);
    let mut sequence = 0;
    for expected in [
        "agent.start",
        "message.start",
        "message.end",
        "message.start",
        "message.update",
        "message.update",
        "message.end",
        "agent.settled",
        "agent.start",
        "message.start",
        "message.end",
        "agent.settled",
    ] {
        let event = timeout(WAIT, events.recv()).await.unwrap().unwrap();
        let AgentEvent::Event {
            name,
            data,
            sequence: n,
            agent_session_id,
            ..
        } = event
        else {
            panic!("{event:?}")
        };
        sequence += 1;
        assert_eq!(n, sequence + 1);
        assert_eq!(name, expected);
        assert_eq!(agent_session_id, "s");
        match sequence {
            5 => assert_eq!(data["message"]["content"][0]["text"], "a"),
            6 => {
                assert_eq!(data["message"]["content"][0]["text"], "aβ");
                assert_eq!(
                    commands
                        .send_message("busy", None, None, &[], WAIT)
                        .await
                        .unwrap(),
                    Rejected(RejectReason::Busy)
                );
                assert_eq!(
                    commands
                        .send_message("later", Some(QueuedDelivery::Steer), None, &[], WAIT)
                        .await
                        .unwrap(),
                    Rejected(RejectReason::Invalid)
                );
                assert_eq!(commands.cancel_turn(WAIT).await.unwrap(), Accepted);
            }
            8 => {
                assert_eq!(data["stopReason"], "cancelled");
                assert_eq!(
                    commands
                        .send_message("next", None, None, &[], WAIT)
                        .await
                        .unwrap(),
                    Accepted
                );
            }
            12 => assert_eq!(data["stopReason"], "end_turn"),
            _ => {}
        }
    }
    assert_eq!(commands.shutdown(WAIT).await.unwrap(), Accepted);
    timeout(WAIT, task).await.unwrap().unwrap();
    assert!(events.recv().await.is_none());
}

#[tokio::test]
async fn rejects_auth_failure_bad_id_and_eof_without_binding_or_leaking_diagnostics() {
    for script in [
        r#"send(id=new["id"],error=dict(code=-32000,message="private"))"#,
        r#"send(id=77,result=dict(sessionId="s"))"#,
        "sys.exit()",
    ] {
        let (_home, _commands, mut events, task) = Fixture::start(script).await;
        timeout(WAIT, task).await.unwrap().unwrap();
        let Some(AgentEvent::LinkFailed { reason }) = events.recv().await else {
            panic!("expected failure")
        };
        assert!(!reason.contains("private"));
        assert!(events.recv().await.is_none());
    }
}

#[tokio::test]
async fn lost_prompt_response_fails_the_link_without_settling_or_retrying() {
    let (_home, commands, mut events, task) = Fixture::start(
        r#"
send(id=new["id"],result=dict(sessionId="s"))
prompt("one")
chunk("partial")
"#,
    )
    .await;
    assert!(matches!(
        timeout(WAIT, events.recv()).await.unwrap(),
        Some(AgentEvent::Bound { .. })
    ));
    assert_eq!(
        commands
            .send_message("one", None, None, &[], WAIT)
            .await
            .unwrap(),
        Accepted
    );
    timeout(WAIT, task).await.unwrap().unwrap();
    let mut names = vec![];
    while let Some(event) = events.recv().await {
        match event {
            AgentEvent::Event { name, .. } => names.push(name),
            AgentEvent::LinkFailed { .. } => names.push("failed".into()),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(
        names,
        [
            "antigravity.entitlement",
            "agent.start",
            "message.start",
            "message.end",
            "message.start",
            "message.update",
            "failed"
        ]
    );
}

#[tokio::test]
async fn incompatible_override_cannot_fall_back_to_installed_agent() {
    let home = Fixture(crate::test_directory());
    let bin = home.0.join("agy");
    let places = SearchPlaces {
        home: home.0.clone(),
        path: vec![],
        explicit: Some(bin.clone()),
    };
    assert_eq!(
        find(&places).await.unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    fs::write(&bin, "#!/bin/sh\necho 1.6.0\n").unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        find(&places).await.unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
}

#[tokio::test]
async fn catalog_uses_offered_options_without_prompting_or_assuming_a_tier() {
    let (home, installed) = Fixture::install(
        r#"
send(id=new["id"],result=dict(sessionId="s",_meta=dict(),configOptions=[
    dict(id="model",currentValue="neon",options=[dict(value="neon"),dict(value="gemini-helium")]),
    dict(id="thought_level",currentValue="high",options=[dict(value="high")])]))
close()
"#,
    )
    .await;
    let models = installed.catalog(&home.0).await.unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(
        models[0].thinking_levels,
        [axo_protocol::ThinkingLevel::High]
    );
    assert_eq!(models[1].id, "gemini-helium");
    assert!(models[1].thinking_levels.is_empty());
}

const HELIUM: (&str, &str) = ("antigravity", "gemini-helium");

#[tokio::test]
async fn selects_model_then_effort_and_checks_both_before_acceptance() {
    let (_home, commands, mut events, task) = Fixture::start(
        r#"
def options(model, effort):
    return [dict(id="model",currentValue=model, options=[dict(value="gemini-helium")]),
            dict(id="thought_level",currentValue=effort,options=[dict(value="medium")])]
send(id=new["id"],result=dict(sessionId="s",configOptions=options("neon","high")))
for key, value, effort in [("model","gemini-helium","high"),("thought_level","medium","medium")]:
    req=read()
    assert req["method"]=="session/set_config_option"
    assert req["params"]==dict(sessionId="s",configId=key,value=value)
    if key=="thought_level":
        # agy 1.6.1 can echo the previous model selection during the effort RPC.
        send(method="session/update",params=dict(sessionId="s",update=dict(sessionUpdate="config_option_update",configOptions=options("gemini-helium","high"))))
    send(id=req["id"],result=dict(configOptions=options("gemini-helium",effort)))
close()
"#,
    )
    .await;
    assert!(matches!(
        timeout(WAIT, events.recv()).await.unwrap(),
        Some(AgentEvent::Bound { .. })
    ));
    assert_eq!(
        commands
            .set_model(Some(("antigravity", "missing")), Some("medium"), WAIT)
            .await
            .unwrap(),
        Rejected(RejectReason::Invalid)
    );
    assert_eq!(
        commands
            .set_model(Some(HELIUM), Some("medium"), WAIT)
            .await
            .unwrap(),
        Accepted
    );
    assert!(
        matches!(events.recv().await, Some(AgentEvent::Event{name,..}) if name=="antigravity.entitlement")
    );
    let Some(AgentEvent::Event { name, data, .. }) = timeout(WAIT, events.recv()).await.unwrap()
    else {
        panic!("missing model confirmation")
    };
    assert_eq!(name, "pi.state");
    assert_eq!(data["model"]["id"], "gemini-helium");
    assert_eq!(data["thinkingLevel"], "medium");
    assert_eq!(commands.shutdown(WAIT).await.unwrap(), Accepted);
    timeout(WAIT, task).await.unwrap().unwrap();
    assert!(events.recv().await.is_none());
}

#[tokio::test]
async fn a_silent_effort_fallback_ends_the_link_before_a_prompt() {
    let (_home, commands, mut events, task) = Fixture::start(
        r#"
opts=[dict(id="model",currentValue="gemini-helium", options=[dict(value="gemini-helium")]),
      dict(id="thought_level",currentValue="high",options=[dict(value="medium")])]
send(id=new["id"],result=dict(sessionId="s",configOptions=opts))
for _ in range(2):
    req=read()
    send(id=req["id"],result=dict(configOptions=opts))
assert sys.stdin.read()==""
"#,
    )
    .await;
    assert!(matches!(
        timeout(WAIT, events.recv()).await.unwrap(),
        Some(AgentEvent::Bound { .. })
    ));
    assert!(
        commands
            .set_model(Some(HELIUM), Some("medium"), WAIT)
            .await
            .is_err()
    );
    timeout(WAIT, task).await.unwrap().unwrap();
    assert!(
        matches!(events.recv().await, Some(AgentEvent::Event{name,..}) if name=="antigravity.entitlement")
    );
    assert!(
        matches!(events.recv().await,Some(AgentEvent::LinkFailed{reason}) if reason.contains("did not confirm"))
    );
    assert!(events.recv().await.is_none());
}

#[tokio::test]
#[ignore = "manual, opens and closes a real isolated agy session without prompting"]
async fn installed_helium_selection() {
    installed_session(false).await;
}

#[tokio::test]
#[ignore = "manual, requires explicit one-turn authorization and native Ultra"]
async fn installed_helium_one_turn() {
    assert_eq!(
        std::env::var("AXO_AGY_ONE_TURN").as_deref(),
        Ok("helium-medium")
    );
    installed_session(true).await;
}

async fn installed_session(generate: bool) {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let installed = discover(&home).await.unwrap();
    if generate {
        let answer = installed
            .helium_medium("Do not use tools. Reply with exactly AXO_OK and nothing else.")
            .await
            .unwrap();
        assert!(answer.trim() == "AXO_OK", "unexpected reply; do not retry");
    } else {
        installed.isolated_turn(None).await.unwrap();
    }
}

const DRAIN: &str = r#"
send(id=new["id"],result=dict(sessionId="s"))
turn=prompt("work")
assert read()==dict(method="session/cancel",params=dict(sessionId="s"))
chunk("late")
send(id=turn,method="session/request_permission",params=dict())
assert read()==dict(id=turn,result=dict(outcome=dict(outcome="cancelled")))
send(id=turn,result=dict(stopReason="cancelled"))
close()
open("drained","w").close()
"#;

#[tokio::test]
async fn shutdown_sender_and_reporter_loss_cancel_before_closing() {
    for exit in ["shutdown", "sender", "reporter"] {
        let (home, commands, mut events, task) = Fixture::start(DRAIN).await;
        assert!(matches!(
            timeout(WAIT, events.recv()).await.unwrap(),
            Some(AgentEvent::Bound { .. })
        ));
        if exit == "reporter" {
            drop(events);
        }
        let accepted = commands.send_message("work", None, None, &[], WAIT).await;
        if exit != "reporter" {
            assert_eq!(accepted.unwrap(), Accepted);
        }
        if exit == "shutdown" {
            assert_eq!(commands.shutdown(WAIT).await.unwrap(), Accepted);
        }
        drop(commands);
        timeout(WAIT, task).await.unwrap().unwrap();
        assert!(
            home.0.join("drained").exists(),
            "{exit} must drain before close"
        );
    }
}

#[tokio::test]
async fn pending_cancel_is_not_resent_and_close_cannot_consume_its_reply() {
    let (home, commands, mut events, task) = Fixture::start(
        r#"
send(id=new["id"],result=dict(sessionId="s"))
turn=prompt("work")
assert read()["method"]=="session/cancel"
# Wait until both cancellation requests have been acknowledged locally.
with open("release","rb") as gate: gate.read(1)
send(id=turn,result=dict(stopReason="cancelled"))
close()
open("drained","w").close()
"#,
    )
    .await;
    assert!(matches!(
        timeout(WAIT, events.recv()).await.unwrap(),
        Some(AgentEvent::Bound { .. })
    ));
    let gate = home.0.join("release");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&gate)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        commands
            .send_message("work", None, None, &[], WAIT)
            .await
            .unwrap(),
        Accepted
    );
    let mut writer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(gate)
        .unwrap();
    for _ in 0..2 {
        assert_eq!(commands.cancel_turn(WAIT).await.unwrap(), Accepted);
    }
    assert_eq!(commands.shutdown(WAIT).await.unwrap(), Accepted);
    std::io::Write::write_all(&mut writer, b"x").unwrap();
    timeout(WAIT, task).await.unwrap().unwrap();
    while let Some(event) = events.recv().await {
        assert!(!matches!(event, AgentEvent::LinkFailed { .. }), "{event:?}");
    }
    assert!(
        home.0.join("drained").exists(),
        "close raced prompt response"
    );
}

#[tokio::test]
async fn missing_or_mismatched_cancel_reply_fails_without_sending_close() {
    for response in ["pass", "send(id=999,result=dict(stopReason='cancelled'))"] {
        let script = format!(
            r#"
send(id=new["id"],result=dict(sessionId="s"))
prompt("work")
assert read()["method"]=="session/cancel"
{response}
assert sys.stdin.read()==""
open("eof","w").close()
"#
        );
        let (home, commands, mut events, task) = Fixture::start(&script).await;
        assert!(matches!(
            timeout(WAIT, events.recv()).await.unwrap(),
            Some(AgentEvent::Bound { .. })
        ));
        commands
            .send_message("work", None, None, &[], WAIT)
            .await
            .unwrap();
        commands.shutdown(WAIT).await.unwrap();
        timeout(WAIT, task).await.unwrap().unwrap();
        assert!(
            home.0.join("eof").exists(),
            "expected cancellation and EOF without close"
        );
        let mut failure = false;
        while let Some(event) = events.recv().await {
            failure |= matches!(event, AgentEvent::LinkFailed { .. });
        }
        assert!(failure);
    }
}

#[tokio::test]
async fn normal_exit_and_task_abort_release_descendant_resources() {
    for abort in [false, true] {
        let (home, commands, mut events, task) = Fixture::start(
            r#"
import fcntl,signal
lock=open("descendant","w")
fcntl.flock(lock,fcntl.LOCK_EX)
if os.fork()==0:
    signal.alarm(4)
    signal.pause()
    os._exit(0)
lock.close()
send(id=new["id"],result=dict(sessionId="s"))
close()
"#,
        )
        .await;
        assert!(matches!(
            timeout(WAIT, events.recv()).await.unwrap(),
            Some(AgentEvent::Bound { .. })
        ));
        if abort {
            task.abort();
        } else {
            commands.shutdown(WAIT).await.unwrap();
        }
        let result = timeout(WAIT, task).await.unwrap();
        assert_eq!(result.is_err(), abort);
        let file = fs::File::open(home.0.join("descendant")).unwrap();
        timeout(Duration::from_secs(1), async {
            loop {
                match file.try_lock() {
                    Ok(()) => break,
                    Err(fs::TryLockError::WouldBlock) => tokio::task::yield_now().await,
                    Err(error) => panic!("{error:?}"),
                }
            }
        })
        .await
        .expect("descendant retained a live lock after the link ended");
    }
}

#[tokio::test]
async fn stop_rejects_stale_and_unmapped_records_and_only_accepts_current_command() {
    use axo_protocol::commands::{CommandId, EntryId, StopTarget};
    let (home, commands, mut events, task) = Fixture::start(DRAIN).await;
    assert!(matches!(
        timeout(WAIT, events.recv()).await.unwrap(),
        Some(AgentEvent::Bound { .. })
    ));
    let command = CommandId::try_from(axo_protocol::new_uuid_v4().unwrap()).unwrap();
    let stale = CommandId::try_from(axo_protocol::new_uuid_v4().unwrap()).unwrap();
    let record = EntryId::try_from("old-record".to_owned()).unwrap();
    commands
        .send_message("work", None, Some(&command), &[], WAIT)
        .await
        .unwrap();
    for target in [
        StopTarget::new(Some(record.clone()), None, vec![]),
        StopTarget::new(None, Some(record), vec![]),
        StopTarget::new(None, None, vec![stale]),
    ] {
        assert_eq!(
            commands.stop_turn(target.unwrap(), WAIT).await.unwrap(),
            Rejected(RejectReason::Stale)
        );
    }
    let target = StopTarget::new(None, None, vec![command]).unwrap();
    assert_eq!(commands.stop_turn(target, WAIT).await.unwrap(), Accepted);
    commands.shutdown(WAIT).await.unwrap();
    timeout(WAIT, task).await.unwrap().unwrap();
    assert!(home.0.join("drained").exists());
    let caps = serde_json::to_value(crate::AgentKind::Agy.capabilities()).unwrap();
    assert_eq!(
        caps["stop"], false,
        "entry-targeted stops need transcript mapping"
    );
}

#[tokio::test]
async fn receipt_timeout_after_prompt_bytes_forces_drain_and_blocks_retry() {
    let (home, commands, mut events, task) = Fixture::start(
        r#"
send(id=new["id"],result=dict(sessionId="s"))
first=sys.stdin.read(1)
open("started","w").close()
with open("release","rb") as gate: gate.read(1)
p=json.loads(first+sys.stdin.readline())
command=read()
if command["method"]=="session/cancel":
    send(id=p["id"],result=dict(stopReason="cancelled"))
    close()
    open("cancelled","w").close()
"#,
    )
    .await;
    assert!(matches!(
        timeout(WAIT, events.recv()).await.unwrap(),
        Some(AgentEvent::Bound { .. })
    ));
    let gate = home.0.join("release");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&gate)
            .status()
            .unwrap()
            .success()
    );
    let mut writer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(gate)
        .unwrap();
    let message = "x".repeat(2 * 1024 * 1024);
    let result = commands
        .send_message(&message, None, None, &[], Duration::from_secs(1))
        .await;
    assert!(
        home.0.join("started").exists(),
        "must have dispatched before timeout"
    );
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    std::io::Write::write_all(&mut writer, b"x").unwrap();
    let retry = commands.send_message("retry", None, None, &[], WAIT).await;
    drop(commands);
    timeout(WAIT, task).await.unwrap().unwrap();
    assert!(
        home.0.join("cancelled").exists() && retry.is_err(),
        "an indeterminate write must retire this link, got {retry:?}"
    );
    let mut failed = false;
    while let Some(event) = events.recv().await {
        if let AgentEvent::LinkFailed { reason } = event {
            failed = reason.contains("indeterminate");
        }
    }
    assert!(failed);
}

#[tokio::test]
async fn a_settled_command_id_cannot_be_dispatched_twice() {
    let (_home, commands, mut events, task) = Fixture::start(
        r#"
send(id=new["id"],result=dict(sessionId="s"))
send(id=prompt("one"),result=dict(stopReason="end_turn"))
close()
"#,
    )
    .await;
    let command =
        axo_protocol::commands::CommandId::try_from(axo_protocol::new_uuid_v4().unwrap()).unwrap();
    assert_eq!(
        commands
            .send_message("one", None, Some(&command), &[], WAIT)
            .await
            .unwrap(),
        Accepted
    );
    loop {
        let event = timeout(WAIT, events.recv()).await.unwrap().unwrap();
        if matches!(event,AgentEvent::Event{name,..} if name=="agent.settled") {
            break;
        }
    }
    assert_eq!(
        commands
            .send_message("one", None, Some(&command), &[], WAIT)
            .await
            .unwrap(),
        Rejected(RejectReason::Stale)
    );
    drop(commands);
    timeout(WAIT, task).await.unwrap().unwrap();
}

#[tokio::test]
async fn conflicting_config_notifications_during_and_after_selection_invalidate_the_link() {
    for during in [false, true] {
        let script = format!(
            r#"
def options(level):
    return [dict(id="model",currentValue="gemini-helium",options=[dict(value="gemini-helium")]),
            dict(id="thought_level",currentValue=level,options=[dict(value="medium"),dict(value="high")])]
def update(level,session="s"):
    send(method="session/update",params=dict(sessionId=session,update=dict(sessionUpdate="config_option_update",configOptions=options(level))))
send(id=new["id"],result=dict(sessionId="s",configOptions=options("high")))
send(id=read()["id"],result=dict(configOptions=options("high")))
req=read()
update("high","foreign")
update("medium")
if {during}: update("high")
send(id=req["id"],result=dict(configOptions=options("medium")))
if not {during}:
    p=prompt("go")
    update("high")
    chunk("incorrect effort")
    msg=read()
    if msg["method"]=="session/cancel":
        send(id=p,result=dict(stopReason="cancelled"))
        close()
        open("cancelled","w").close()
"#,
            during = if during { "True" } else { "False" }
        );
        let (home, commands, mut events, task) = Fixture::start(&script).await;
        let result = commands.set_model(Some(HELIUM), Some("medium"), WAIT).await;
        if during {
            assert!(result.is_err(), "accepted conflicting configuration");
        } else {
            assert_eq!(result.unwrap(), Accepted);
            assert_eq!(
                commands
                    .send_message("go", None, None, &[], WAIT)
                    .await
                    .unwrap(),
                Accepted
            );
        }
        let mut failed = false;
        while let Some(event) = timeout(WAIT, events.recv()).await.unwrap() {
            match event {
                AgentEvent::Event { name, .. } => assert_ne!(
                    name, "message.update",
                    "published text after configuration drift"
                ),
                AgentEvent::LinkFailed { .. } => failed = true,
                _ => {}
            }
        }
        timeout(WAIT, task).await.unwrap().unwrap();
        assert!(failed);
        if !during {
            assert!(home.0.join("cancelled").exists());
        }
    }
}

#[tokio::test]
async fn non_ultra_tiers_are_redacted_and_can_prompt() {
    for tier in [
        "None",
        "dict(id='ws-gemini-teams-premium-tier',name='Gemini Teams Premium')",
        "dict(id='ws-gemini-teams-premium-tier',name='Google AI Ultra')",
    ] {
        let script = format!(
            r#"
meta=dict(antigravity=dict(tier={tier},account=dict(email="sensitive@example.invalid")))
send(id=new["id"],result=dict(sessionId="s",_meta=meta))
msg=read()
assert msg["method"]=="session/prompt"
open("sent","w").close()
send(id=msg["id"],result=dict(stopReason="end_turn"))
last=read()
if last["method"]=="session/cancel":last=read()
send(id=last["id"],result=dict())
"#
        );
        let (home, commands, mut events, task) = Fixture::start(&script).await;
        let result = commands
            .send_message("forbidden", None, None, &[], WAIT)
            .await;
        drop(commands);
        timeout(WAIT, task).await.unwrap().unwrap();
        assert!(
            home.0.join("sent").exists(),
            "missing prompt with tier {tier}"
        );
        assert_eq!(result.ok(), Some(Accepted));
        let mut evidence = false;
        while let Some(event) = events.recv().await {
            assert!(!format!("{event:?}").contains("sensitive"));
            if let AgentEvent::Event { name, data, .. } = event
                && name == "antigravity.entitlement"
            {
                assert_eq!(data["accountPresent"], true);
                assert_eq!(data["eligible"], false);
                evidence = true;
            }
        }
        assert!(evidence);
    }
}

#[tokio::test]
async fn pending_config_change_precedes_a_queued_prompt() {
    for partial in [false, true] {
        let script = format!(
            r#"
def options(level):
    return [dict(id="model",currentValue="gemini-helium",options=[dict(value="gemini-helium")]),
            dict(id="thought_level",currentValue=level,options=[dict(value="medium")])]
send(id=new["id"],result=dict(sessionId="s",configOptions=options("high")))
send(id=read()["id"],result=dict(configOptions=options("high")))
# Buffer a burst and drift in the same write as the success response.
reply=dict(id=read()["id"],result=dict(configOptions=options("medium")))
def frame(**fields):
    return json.dumps(dict(jsonrpc="2.0",**fields))+"\n"
drift=frame(method="session/update",params=dict(sessionId="s",update=dict(sessionUpdate="config_option_update",configOptions=options("high"))))
if {partial}: drift=drift[:-1]
os.write(1,(frame(**reply)+frame(method="progress")*32+drift).encode())
for line in sys.stdin:
    req=json.loads(line)
    if req["method"]=="session/prompt":
        open("sent","w").close()
        send(id=req["id"],result=dict(stopReason="end_turn"))
    elif req["method"]=="session/close":
        send(id=req["id"],result=dict())
"#,
            partial = if partial { "True" } else { "False" }
        );
        let (home, commands, _events, task) = Fixture::start(&script).await;
        let (selection, prompt) = tokio::join!(
            biased;
            commands.set_model(Some(HELIUM), Some("medium"), WAIT),
            commands.send_message("not allowed", None, None, &[], WAIT)
        );
        assert_eq!(selection.unwrap(), Accepted);
        drop(commands);
        timeout(WAIT, task).await.unwrap().unwrap();
        assert!(
            !home.0.join("sent").exists(),
            "prompt outran buffered drift, partial={partial}"
        );
        assert_ne!(prompt.ok(), Some(Accepted));
    }
}

const SINGLE_PEER: &str = r#"
from pathlib import Path
audit=Path(__file__).parent
def record(line):
    with (audit/"trace").open("a") as f: print(line,file=f)
state=Path(sys.argv[7])
record(str(state.parent))
assert state.parent==Path.cwd().parent and state!=Path.cwd()
assert Path(sys.argv[9]).parent==state and Path(os.environ["TMPDIR"])==state
assert (state.parent.stat().st_mode & 0o077)==0
assert not list(Path.cwd().iterdir())
settings=state/"antigravity-cli"/"settings.json"
deny=["read_file(*)","write_file(*)","command(*)","unsandboxed(*)","read_url(*)","execute_url(*)","mcp(*)"]
if settings.exists() and json.loads(settings.read_text())==dict(permissions=dict(deny=deny)):
    record("restricted")
def options(model,level):
    return [dict(id="model",currentValue=model,options=[dict(value="gemini-helium")]),
            dict(id="thought_level",currentValue=level,options=[dict(value="medium")])]
models=[] if case=="unavailable" else [dict(modelId="gemini-helium-medium")]
result=dict(sessionId="s",models=dict(availableModels=models),configOptions=options("neon","high"))
if case=="unknown": result["_meta"]=dict()
send(id=new["id"],result=result)
for line in sys.stdin:
    req=json.loads(line)
    if req["method"]=="session/set_config_option":
        key=req["params"]["configId"]
        assert req["params"]["value"]==dict(model="gemini-helium",thought_level="medium")[key]
        record(key)
        if case=="rejected":
            send(id=req["id"],error=dict(code=-1,message="rejected"))
            continue
        level="high" if key=="model" or case=="wrong effort" else "medium"
        model="neon" if case=="wrong model" else "gemini-helium"
        if case=="dirty": Path("unexpected").touch()
        if case=="profile": settings.write_text('{"permissions":{"allow":["command(*)"]}}')
        if case=="no effort":
            send(id=req["id"],result=dict(configOptions=options(model,level)[:1]))
            continue
        if case=="drift" and key=="thought_level":
            reply=dict(jsonrpc="2.0",id=req["id"],result=dict(configOptions=options(model,level)))
            drift=dict(jsonrpc="2.0",method="session/update",params=dict(sessionId="s",update=dict(sessionUpdate="config_option_update",configOptions=options(model,"high"))))
            os.write(1,(json.dumps(reply)+"\n"+json.dumps(drift)+"\n").encode())
            continue
        send(id=req["id"],result=dict(configOptions=options(model,level)))
    elif req["method"]=="session/prompt":
        record("sent")
        assert req["params"]==dict(sessionId="s",prompt=[dict(type="text",text="one")])
        if case=="lost": sys.exit()
        if case=="hold": continue
        if case=="empty":
            send(id=req["id"],result=dict(stopReason="end_turn"))
            continue
        chunk("Ax")
        chunk("o")
        send(id=req["id"],result=dict(stopReason="end_turn"))
    elif req["method"]=="session/close":
        record("closed")
        send(id=req["id"],result=dict())
"#;

async fn single_peer(case: &str) -> (Vec<String>, Result<String, TurnError>) {
    let (home, installed) = Fixture::install(&format!("case={case:?}\n{SINGLE_PEER}")).await;
    let sent = installed.helium_medium("one").await;
    let trace = fs::read_to_string(home.0.join(".local/bin/trace")).unwrap();
    let mut lines = trace.lines();
    assert!(
        !Path::new(lines.next().unwrap()).exists(),
        "temporary root leaked"
    );
    (lines.map(str::to_owned).collect(), sent)
}

#[tokio::test]
async fn single_turn_requires_the_restrictive_profile_and_verified_selection() {
    let (trace, ok) = single_peer("success").await;
    assert_eq!(
        trace,
        ["restricted", "model", "thought_level", "sent", "closed"]
    );
    assert_eq!(ok.unwrap(), "Axo");
}

#[tokio::test]
async fn single_turn_never_sends_without_every_prerequisite() {
    for case in [
        "unavailable",
        "unknown",
        "rejected",
        "wrong effort",
        "wrong model",
        "no effort",
        "drift",
        "dirty",
        "profile",
    ] {
        let (trace, ok) = single_peer(case).await;
        assert!(
            !trace.iter().any(|s| s == "sent"),
            "sent despite {case}: {trace:?}"
        );
        assert!(matches!(ok, Err(TurnError::NotSent(_))));
    }
}

#[tokio::test]
async fn single_turn_does_not_retry_an_uncertain_prompt() {
    for case in ["lost", "empty"] {
        let (trace, result) = timeout(WAIT, single_peer(case))
            .await
            .expect("missing text must not stall shutdown");
        assert!(
            matches!(result, Err(TurnError::Indeterminate(_))),
            "{result:?}"
        );
        assert_eq!(trace.iter().filter(|line| *line == "sent").count(), 1);
        assert_eq!(trace.iter().filter(|line| *line == "restricted").count(), 1);
    }
}

#[tokio::test]
async fn dropping_single_turn_after_dispatch_removes_private_state() {
    let (home, installed) = Fixture::install(&format!("case='hold'\n{SINGLE_PEER}")).await;
    let trace = home.0.join(".local/bin/trace");
    let mut turn = Box::pin(installed.helium_medium("one"));
    let dispatched = async {
        loop {
            if let Ok(text) = fs::read_to_string(&trace)
                && text.ends_with("sent\n")
            {
                break PathBuf::from(text.lines().next().unwrap());
            }
            tokio::task::yield_now().await;
        }
    };
    let root = tokio::select! {
        path = timeout(WAIT, dispatched) => path.expect("fixture never received prompt"),
        _ = &mut turn => panic!("turn finished while peer withheld its response"),
    };
    assert!(root.is_dir());
    drop(turn);
    assert!(!root.exists(), "dropped turn leaked its workspace");
}
