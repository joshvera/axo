//! Scripted ACP tests and a separately gated native verification.
mod terminal;
mod verify;

use crate::agents::service::{self, CreateParams, PromptParams, SubmissionParams};
use crate::test_support::Fixture;
use axo_managed_agents::{Principal, Submission, SubmissionState};
use axo_protocol::{SessionId, ThinkingLevel, agent::AgentKind};
use std::{fs, os::unix::fs::PermissionsExt};

const PEER: &str = r#"#!/usr/bin/env python3
import os, json, sys
if sys.argv[1:]==["models"]:
    if os.path.exists("missing-profile"):
        print("gemini-helium-high\tGemini Helium (High)")
        sys.exit()
    print("gemini-helium-medium\tGemini Helium (Medium)")
    print("gemini-helium-low\tGemini Helium (Low)")
    print("gemini-4-neon-high\tGemini Neon (High)")
    sys.exit()
if sys.argv[1:]==["--version"]:
    print("1.6.1")
    sys.exit()
if sys.argv[1:]==["mcp","list"]:
    with open("inventory-context","w") as context:
        context.write(os.environ["AXO_SESSION_CONTEXT"])
    if os.path.exists("native-mcp"):
        print("NAME  TYPE  STATUS   COMMAND/URL")
        print("axo   http  enabled  http://127.0.0.1:9/mcp")
    elif os.path.exists("disabled"):
        print("NAME  TYPE  STATUS   COMMAND/URL")
        print("axo   http  disabled  http://127.0.0.1:9/mcp")
    elif os.path.exists("conflict"):
        print("NAME  TYPE  STATUS   COMMAND/URL")
        print("axo   http  enabled  http://127.0.0.1:99/mcp")
    elif os.path.exists("list-error"):
        print("private diagnostic")
        sys.exit(1)
    else:
        print("No MCP servers configured.")
    sys.exit()
def log(value):
    with open("agy.log","a") as file: print(value,file=file)
profile=os.path.exists("session-profile")
native = os.getenv("AXO_AGY_NATIVE_TERMINAL")=="1" or profile
conversation="native"
if native:
    import uuid
    conversation=str(uuid.uuid5(uuid.NAMESPACE_URL,os.getcwd()))
if "--no-server" in sys.argv:
    from pathlib import Path
    import socket, tty
    assert native and os.isatty(0) and "--server" not in sys.argv and "--sandbox" in sys.argv
    assert "--disable-telemetry" not in sys.argv
    def arg(name):
        return sys.argv[sys.argv.index(name)+1]
    expected=Path("session-profile").read_text() if profile else "gemini-helium-medium"
    family,effort=expected.rsplit("-",1)
    label={"gemini-helium":"Gemini Helium","gemini-4-neon":"Gemini Neon"}[family]+" ("+effort.capitalize()+")"
    assert arg("-r")==conversation and arg("--model")==expected and arg("--effort")==effort
    hooks=Path(arg("--add-dir"))/".agents/hooks.json"
    config=json.loads(hooks.read_text())["axo"]
    settings=json.loads(arg("--settings"))
    assert settings["queuedMessages"]=="queue"
    assert settings["statusLine"]["command"].endswith("agy-hook status")
    for event_name in ("PreInvocation","Stop"):
        assert config[event_name][0]["command"].endswith("agy-hook "+event_name)
    assert "PreToolUse" not in config
    assert not Path(".agents/hooks.json").exists()
    path=Path.home()/".gemini/antigravity-cli/brain"/conversation/".system_generated/logs/transcript_full.jsonl"
    path.parent.mkdir(parents=True, exist_ok=True)
    def event(**data):
        with socket.socket(socket.AF_UNIX) as s:
            s.settimeout(4)
            s.connect(os.environ["AXO_AGY_SOCKET"])
            payload=json.dumps(data).encode()
            s.sendall(len(payload).to_bytes(4,"big")+payload)
            if (data.get("toolCall") or {}).get("id")=="permission-disconnect" and not Path("withdrawn").exists():
                with open("gate","rb") as gate:gate.read(1)
                Path("withdrawn").touch()
                return None
            return json.loads(s.makefile().read())
    def status(state,model=label):
        event(conversation_id=conversation,agent_state=state,model=dict(id=model,effort=effort))
    def step(source,kind,text,**extra):
        idx=len(path.read_text().splitlines()) if path.exists() else 0
        with path.open("a") as file:
            record=dict(step_index=idx,source=source,type=kind,status="DONE",**extra)
            if text is not None:record["content"]=text
            if kind=="PLANNER_RESPONSE":record["model"]=arg("--model")
            print(json.dumps(record),file=file)
        # Keep a stale display transcript beside the full log across restart.
        if idx == 0:
            path.with_name("transcript.jsonl").write_bytes(path.read_bytes())
    import signal
    def graceful(signum, frame):
        if Path("hold-exit").exists():
            Path("retiring").touch()
            with open("hold-exit","rb") as gate:gate.read(1)
        log("graceful "+str(os.getpid()))
        sys.exit()
    if os.environ.get("AXO_OBSERVE_AGY_EXIT"):
        signal.signal(signal.SIGTERM,graceful)
    log("terminal "+conversation)
    if Path("old-history").exists() and not path.exists():
        step("USER_EXPLICIT","USER_INPUT","<USER_REQUEST>\nprevious\n</USER_REQUEST>")
        step("MODEL","PLANNER_RESPONSE","old answer")
    tty.setraw(0)
    print("Native AGY pane",flush=True)
    if Path("wrong-model").exists():
        with open("wrong-model","rb") as gate:gate.read(1)
        status("idle","Neon")
        signal.pause()
    status("idle","Neon")
    if Path("hold-bind").exists():
        with open("hold-bind","rb") as gate:gate.read(1)
    status("idle")
    buf=b""
    while True:
        chunk=os.read(0,4096)
        if not chunk:sys.exit()
        buf+=chunk
        if not buf.endswith(b"\r"):continue
        # Enter submits both typed text and a bracketed paste.
        name=buf[:-1].removeprefix(b"\x1b[200~").removesuffix(b"\x1b[201~").decode()
        buf=b""
        log(name)
        status("working")
        data=dict(conversationId=conversation,transcriptPath=str(path),lastUserInput=name,modelName=arg("--model"))
        if name=="switched":
            decision=event(hookEventName="PreInvocation",**dict(data,conversationId="another"))
            log("blocked" if decision.get("terminationBehavior")=="terminate" else "ran on another conversation")
            sys.exit()
        metadata="\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-21T20:37:46-06:00.\n</ADDITIONAL_METADATA>"
        if not path.exists():
            metadata+="\n<USER_SETTINGS_CHANGE>\nModel selected.\n</USER_SETTINGS_CHANGE>"
        step("USER_EXPLICIT","USER_INPUT","<USER_REQUEST>\n"+name+"\n</USER_REQUEST>"+metadata)
        response=event(hookEventName="PreInvocation",**data)
        if name=="first":
            assert "Current Axo role: None" in response["injectSteps"][0]["systemMessage"]["systemMessage"]
        if name=="member":
            brief=response["injectSteps"][0]["systemMessage"]["systemMessage"]
            assert "role: Member" in brief and "editable sentinel" not in brief
        if name=="lost":sys.exit()
        if name=="aborted":
            event(hookEventName="Stop",terminationReason="USER_CANCELED",fullyIdle=True,**data)
            status("idle")
            log("cancel settled")
            continue
        if name=="lost-stop":
            step("MODEL","PLANNER_RESPONSE","unconfirmed")
            status("idle")
            continue
        if name in ("continuing-invocation","continuing-status"):
            if name=="continuing-status":
                status("idle")
                status("working")
            else:
                event(hookEventName="Stop",terminationReason="NO_TOOL_CALL",fullyIdle=False,**data)
                event(hookEventName="PreInvocation",invocationNum=1,**data)
            log("continuing")
            with open("gate","rb") as gate:gate.read(1)
        if name in ("cancel-race","cancel-ignored"):
            assert os.read(0,1)==b"\x03"
            if name=="cancel-ignored":
                status("working")
                continue
        if name=="steering":
            step("MODEL","PLANNER_RESPONSE","intermediate")
            data["lastUserInput"]="new direction"
            step("USER_EXPLICIT","USER_INPUT","<USER_REQUEST>\nnew direction\n</USER_REQUEST>")
            event(hookEventName="PreInvocation",invocationNum=1,**data)
            name="new direction"
        if name.startswith("permission-"):
            case=name.removeprefix("permission-")
            call=dict(id=name,name="call_mcp_tool",args=dict(ServerName="axo",
                ToolName="projects_get",Arguments=dict(projectId="test-project")))
            if case=="foreign":call["args"]["ServerName"]="other"
            if case=="malformed":del call["id"]
            if case=="no-server":del call["args"]["ServerName"]
            if case=="invalid-server":call["args"]["ServerName"]=1
            if case=="no-args":del call["args"]
            if case=="no-call":call=None
            if case=="wrong":data["conversationId"]="another"
            if case=="after-idle":status("idle")
            decision=event(hookEventName="PreToolUse",toolCall=call,**data)
            if case=="disconnect":
                assert decision is None, decision
                with open("resume","rb") as gate:gate.read(1)
                decision=event(hookEventName="PreToolUse",toolCall=call,**data)
            expected={"accept":None,"decline":None,"withdraw":None,"after-idle":None,
                "restart":None,"stop":None,"foreign":None}.get(case,"deny")
            assert decision.get("decision")==expected, decision
            if case=="accept":
                assert event(hookEventName="PreToolUse",toolCall=call,**data)["decision"]=="deny"
                step("MODEL","PLANNER_RESPONSE",None,tool_calls=[
                    dict(name="read_file",args=dict(Path="README.md")),
                    dict(name=call["name"],args=call["args"])])
                step("MODEL","GENERIC","private file contents")
                step("MODEL","GENERIC","private project details")
                event(hookEventName="PreInvocation",invocationNum=1,**data)
            data["conversationId"]=conversation
            if case=="restart":
                with open("gate","rb") as gate:gate.read(1)
            if case=="stop":
                step("MODEL","PLANNER_RESPONSE","answer "+name)
                event(hookEventName="Stop",terminationReason="NO_TOOL_CALL",fullyIdle=True,**data)
                status("idle")
                continue
        if name=="first" and os.path.exists("gate"):
            with open("gate","rb") as gate:gate.read(1)
        step("MODEL","PLANNER_RESPONSE","answer "+name)
        event(hookEventName="Stop",terminationReason="NO_TOOL_CALL",fullyIdle=True,**data)
        status("idle")
expected=["acp","--stdio","--sandbox","--disable-telemetry"]
if os.path.exists("catalog"):expected.append("--include-default-customizations=false")
assert sys.argv[1:]==expected
def send(**values):
    print(json.dumps(dict(jsonrpc="2.0",**values)),flush=True)
def reply(**values):
    send(id=req["id"],result=values)
model,level="neon","high"
def options():
    models=[dict(value="neon")]
    if profile:models.append(dict(value="gemini-4-neon"))
    if not os.path.exists("no-helium"):models.append(dict(value="gemini-helium"))
    return [dict(id="model",currentValue=model,options=models),
            dict(id="thought_level",currentValue=level,options=[dict(value="medium"),dict(value="high")]+([dict(value="low")] if profile else []))]
for line in sys.stdin:
    req=json.loads(line)
    m=req["method"]
    p=req["params"]
    if m=="initialize":
        reply(protocolVersion=1,agentInfo=dict(name="Antigravity ACP Server",version="1.6.1"),
            agentCapabilities=dict(loadSession=True,mcpCapabilities={} if os.path.exists("no-http") else dict(http=True),sessionCapabilities=dict(close=dict())))
    elif m in ["session/new","session/load"]:
        assert p["cwd"]==os.getcwd()
        if os.path.exists("unauthenticated"):
            log("access denied")
            send(id=req["id"],error=dict(code=-32000,message="Authentication required"))
            continue
        if os.path.exists("catalog"):
            assert not p["mcpServers"]
            reply(sessionId=conversation,configOptions=options())
            continue
        if not p["mcpServers"]: log("missing axo registration")
        assert p["mcpServers"]==[dict(type="http",name="axo",url="http://127.0.0.1:9/mcp",headers=[])]
        with open("inventory-context") as context:
            assert context.read()==os.environ["AXO_SESSION_CONTEXT"]
        log(m)
        if m=="session/new":reply(sessionId=conversation,configOptions=options())
        else:
            assert p["sessionId"]==conversation
            if profile:
                with open("session-profile") as saved:model,level=saved.read().rsplit("-",1)
            else:model,level="gemini-helium",("high" if os.path.exists("drift") else "medium")
            reply(configOptions=options())
    elif m=="session/set_config_option":
        if p["configId"]=="model":model=p["value"]
        else:level=p["value"]
        reply(configOptions=options())
    elif m=="session/prompt":
        assert p["sessionId"]=="native" and (model,level)==("gemini-helium","medium")
        text=p["prompt"][0]["text"]
        assert "http://127.0.0.1:9/mcp" in text
        name=text.splitlines()[-1]
        log(name)
        if name.startswith("Use only axo/projects_get for project "):
            project=name.split()[5].rstrip(".")
            assert "Current Axo role: None" in text
            raw=dict(ServerName="axo",ToolName="projects_get",Arguments=dict(projectId=project))
            choices=[dict(kind="reject_once",optionId="no"),dict(kind="allow_once",optionId="yes")]
            send(id=41,method="session/request_permission",params=dict(sessionId="native",toolCall=dict(rawInput=raw),options=choices))
            response=json.loads(input())
            assert response["id"]==41 and response["result"]["outcome"]["outcome"]=="selected"
            option=response["result"]["outcome"]["optionId"]
            assert option in ["yes","no"]
            log(option)
            answer=project+" Axo 17" if option=="yes" else "DENIED"
            send(method="session/update",params=dict(sessionId="native",update=dict(sessionUpdate="agent_message_chunk",content=dict(type="text",text=answer))))
            reply(stopReason="end_turn")
            continue
        if name=="first":
            assert "role: None" in text
            with open("gate","rb") as gate:gate.read(1)
        if name=="second":
            assert "role: Member" in text and "editable sentinel" not in text
        if name.startswith("permission-"):
            case=name.removeprefix("permission-")
            raw=dict(ServerName="axo",ToolName="projects_get",Arguments=dict(projectId="test-project"))
            choices=[dict(kind="reject_once",optionId="no-7"),dict(kind="allow_once",optionId="yes-9")]
            if case=="unknown":choices[1]["kind"]="allow_always"
            if case=="duplicate":choices[1]["optionId"]="no-7"
            if case=="foreign":raw["ServerName"]="other"
            send(id=name,method="session/request_permission",params=dict(
                sessionId="other" if case=="wrong" else "native",toolCall=dict(rawInput=raw),options=choices))
            if case=="ended":
                with open("finish","rb") as gate:gate.read(1)
                reply(stopReason="end_turn")
            answer=json.loads(input())
            expected=dict(outcome="cancelled")
            if case in ("accept","decline"):
                expected=dict(outcome="selected",optionId="yes-9" if case=="accept" else "no-7")
            assert answer==dict(jsonrpc="2.0",id=name,result=dict(outcome=expected))
            if case=="ended":continue
            if case=="stop":
                assert json.loads(input())["method"]=="session/cancel"
                log("stopped")
                reply(stopReason="cancelled")
                continue
        if name=="lost":sys.exit()
        send(method="session/update",params=dict(sessionId="native",update=dict(sessionUpdate="agent_message_chunk",content=dict(type="text",text="answer "+name))))
        reply(stopReason="end_turn")
    elif m=="session/close":
        log("close")
        reply()
    else:raise AssertionError(m)
"#;

async fn prompt(f: &Fixture, id: SessionId, text: &str) -> (Submission, bool) {
    let response = service::prompt(
        &f.core,
        &Principal::Person,
        PromptParams {
            agent_id: id.to_string(),
            request_id: format!("request-{text}"),
            text: text.into(),
            delivery: None,
        },
    )
    .await
    .unwrap_or_else(|e| panic!("prompt {text} failed: {e:?}, record {:?}", f.listed(id)));
    (
        serde_json::from_value(response["submission"].clone()).unwrap(),
        response["duplicate"] == true,
    )
}

async fn result(f: &Fixture, id: SessionId, sub: &Submission) -> Submission {
    let response = service::submission(
        &f.core,
        &Principal::Person,
        SubmissionParams {
            agent_id: id.to_string(),
            submission_id: sub.id.as_str().into(),
            wait_ms: Some(5000),
        },
    )
    .await
    .unwrap();
    serde_json::from_value(response["submission"].clone()).unwrap()
}

fn scripted_peer(test: &str) -> bool {
    scripted_peer_with_default(test, test.starts_with("terminal::"))
}

fn scripted_peer_with_default(test: &str, terminal_default: bool) -> bool {
    // Isolate executable discovery without mutating the test process environment.
    if std::env::var_os("AXO_TEST_AGY_WORKER").is_none() {
        let root = crate::test_support::test_directory("agy-peer");
        fs::create_dir_all(&root).unwrap();
        let peer = root.join("agy");
        fs::write(&peer, PEER).unwrap();
        fs::set_permissions(&peer, fs::Permissions::from_mode(0o700)).unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        let native = test.starts_with("terminal::");
        if native {
            // Isolate the provider transcript and avoid per-user interpreter shims.
            command.env("HOME", root.canonicalize().unwrap());
            if test.contains("_sleep_") || test.contains("_restart_") {
                command.env("AXO_OBSERVE_AGY_EXIT", "1");
            }
            if std::path::Path::new("/usr/bin/python3").exists() {
                command.env("PATH", "/usr/bin:/bin");
            }
        }
        let status = command
            .env("AXO_TEST_AGY_WORKER", "1")
            .env(
                "AXO_AGY_NATIVE_TERMINAL",
                if terminal_default { "1" } else { "0" },
            )
            .env("AXO_AGY_EXECUTABLE", &peer)
            .args(["--exact", &format!("agents::agy::{test}"), "--nocapture"])
            .status()
            .unwrap();
        let ran = root.join("test-started").exists();
        fs::remove_dir_all(root).unwrap();
        assert!(
            status.success() && ran,
            "scripted test did not complete: {test}"
        );
        return false;
    }
    let peer = std::env::var_os("AXO_AGY_EXECUTABLE").unwrap();
    let peer = std::path::PathBuf::from(peer);
    assert_eq!(fs::read_to_string(&peer).unwrap(), PEER);
    fs::write(peer.with_file_name("test-started"), "").unwrap();
    true
}

async fn create(
    f: &Fixture,
    target: Option<SessionId>,
) -> Result<serde_json::Value, axo_managed_agents::ManagedError> {
    create_in(f, target, &f.directory).await
}

async fn create_in(
    f: &Fixture,
    target: Option<SessionId>,
    folder: &std::path::Path,
) -> Result<serde_json::Value, axo_managed_agents::ManagedError> {
    let mut params = create_params(f, target);
    params.workspace = Some(folder.display().to_string());
    service::create(&f.core, &Principal::Person, params).await
}

fn create_params(f: &Fixture, target: Option<SessionId>) -> CreateParams {
    CreateParams {
        idempotency_key: if target.is_some() {
            "agy-attach"
        } else {
            "agy-create"
        }
        .into(),
        harness: "agy".into(),
        workspace: Some(f.directory.display().to_string()),
        name: None,
        emoji: None,
        session_id: target.map(|id| id.to_string()),
        model: None,
        thinking_level: None,
        instructions: None,
    }
}

fn barrier(f: &Fixture, name: &str) -> fs::File {
    let path = f.directory.join(name);
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_agy_attachment_allows_pi_retry_only_without_prior_binding() {
    if !scripted_peer("failed_agy_attachment_allows_pi_retry_only_without_prior_binding") {
        return;
    }
    for bound in [true, false] {
        let f = Fixture::with(crate::test_support::Pi::Fake { turn_ms: 0 }).await;
        let id = crate::agents::creation_tests::log_session(&f, &Principal::Person).await;
        if bound {
            crate::sessions::attach_compute(&f.core, id, AgentKind::Agy, None, false)
                .await
                .unwrap();
            f.wait_for_pi(id).await;
            crate::sessions::close(&f.core, id).await.unwrap();
        }
        let mut attempt = create_params(&f, Some(id));
        attempt.model = Some("antigravity/missing".into());
        let error = service::create(&f.core, &Principal::Person, attempt)
            .await
            .unwrap_err();
        assert_eq!(error.code, axo_managed_agents::ErrorCode::AgentUnavailable);
        assert!(!f.core.registry.contains(id));
        let trace = fs::read_to_string(f.directory.join("agy.log")).unwrap();
        assert!(
            trace.contains(if bound { "session/load" } else { "session/new" }),
            "{trace}"
        );

        let mut retry = create_params(&f, Some(id));
        retry.harness = "pi".into();
        retry.model = Some("fake/fake-2".into());
        let result = service::create(&f.core, &Principal::Person, retry).await;
        if bound {
            assert!(result.is_err(), "Pi reused an existing AGY conversation");
            create(&f, Some(id)).await.unwrap();
            let trace = fs::read_to_string(f.directory.join("agy.log")).unwrap();
            assert_eq!(trace.matches("session/load").count(), 2, "{trace}");
        } else {
            let attached = result.unwrap();
            assert_eq!(attached["agent"]["model"], "fake/fake-2");
            prompt(&f, id, "pi-retry").await;
            assert!(f.pi_log().contains("SENT:pi-retry"));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn managed_agy_requires_http_and_session_access() {
    if !scripted_peer("managed_agy_requires_http_and_session_access") {
        return;
    }
    for marker in [
        "unauthenticated",
        "no-http",
        "disabled",
        "conflict",
        "list-error",
    ] {
        let f = Fixture::new().await;
        fs::write(f.directory.join(marker), "").unwrap();
        axo_agent::antigravity::discover(&f.directory)
            .await
            .unwrap();
        let error = create(&f, None)
            .await
            .err()
            .unwrap_or_else(|| panic!("launch should reject {marker}"));
        assert!(!error.message.contains("Authentication required"));
        assert!(!error.message.contains("private diagnostic"));

        let trace = f.directory.join("agy.log");
        if marker == "unauthenticated" {
            assert_eq!(fs::read_to_string(trace).unwrap(), "access denied\n");
        } else {
            assert!(!trace.exists(), "session/new sent despite {marker}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn managed_agy_attach_failures() {
    if !scripted_peer("managed_agy_attach_failures") {
        return;
    }

    for case in [
        "cloud",
        "missing",
        "empty",
        "wrong-session",
        "drift",
        "unauthenticated",
        "intact",
    ] {
        let f = Fixture::new().await;
        let created = create(&f, None).await.unwrap();
        let id = SessionId::parse(created["agent"]["id"].as_str().unwrap()).unwrap();
        f.wait_for_pi(id).await;
        crate::ops::set_model(
            &f.core,
            id,
            Some(("antigravity".into(), "gemini-helium".into())),
            Some(ThinkingLevel::Medium),
        )
        .await
        .unwrap();
        let path = f.listed(id).unwrap().pi_session_file.unwrap();
        crate::sessions::close(&f.core, id).await.unwrap();
        match case {
            "cloud" => {
                f.core
                    .store
                    .call(move |db| {
                        axo_store::store_sync_cursor(db, id, 2, "absent")?;
                        assert!(axo_store::mark_transcript_in_cloud(db, id, 2, "absent")?);
                        Ok(())
                    })
                    .await
                    .unwrap();
            }
            "missing" => fs::remove_file(&path).unwrap(),
            "empty" => fs::write(&path, "").unwrap(),
            "wrong-session" => {
                let log = fs::read_to_string(&path).unwrap();
                fs::write(&path, log.replacen(&id.to_string(), "another-session", 1)).unwrap();
            }
            "intact" => {
                // Native setup may have changed since the original launch.
                fs::write(f.directory.join("native-mcp"), "").unwrap();
                let attached = create(&f, Some(id)).await.unwrap();
                assert_eq!(attached["agent"]["id"], id.to_string());
                f.wait_for_pi(id).await;
                let (sub, _) = prompt(&f, id, "restored").await;
                assert_eq!(
                    result(&f, id, &sub).await.reply.unwrap().text,
                    "answer restored"
                );
                continue;
            }
            marker => fs::write(f.directory.join(marker), "").unwrap(),
        }
        for _ in 0..2 {
            let error = create(&f, Some(id)).await.unwrap_err();
            assert_eq!(
                error.code,
                axo_managed_agents::ErrorCode::AgentUnavailable,
                "{case}"
            );
        }
        if case == "missing" {
            assert!(!path.exists())
        }
        if case == "empty" {
            assert_eq!(fs::metadata(path).unwrap().len(), 0)
        }
        assert_eq!(
            fs::read_to_string(f.directory.join("agy.log"))
                .unwrap()
                .matches("session/load")
                .count(),
            usize::from(case == "drift")
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn managed_agy_turns() {
    if !scripted_peer("managed_agy_turns") {
        return;
    }
    let mut f = Fixture::new().await;
    fs::write(f.directory.join("native-mcp"), "").unwrap();
    let mut writer = barrier(&f, "gate");
    let mut params = create_params(&f, None);
    params.model = Some("antigravity/gemini-helium".into());
    params.thinking_level = Some(ThinkingLevel::Medium);
    let launch = service::create(&f.core, &Principal::Person, params).await;
    let trace = fs::read_to_string(f.directory.join("agy.log")).unwrap_or_default();
    assert!(
        !trace.contains("missing axo registration"),
        "ACP omitted axo despite saved registration"
    );
    let created = launch.unwrap();
    assert_eq!(created["agent"]["model"], "antigravity/gemini-helium");
    assert_eq!(created["agent"]["harness"], "agy");
    let id = SessionId::parse(created["agent"]["id"].as_str().unwrap()).unwrap();
    f.wait_for_pi(id).await;
    assert!(
        crate::ops::pi_models(&f.core, id)
            .await
            .unwrap()
            .iter()
            .any(|m| m.id == "gemini-helium")
    );
    let invalid = crate::ops::set_model(
        &f.core,
        id,
        Some(("antigravity".into(), "missing".into())),
        Some(ThinkingLevel::Medium),
    )
    .await;
    assert!(invalid.is_err());
    let unsupported = service::prompt(
        &f.core,
        &Principal::Person,
        PromptParams {
            agent_id: id.to_string(),
            request_id: "request-first".into(),
            text: "first".into(),
            delivery: Some(axo_managed_agents::Delivery::Steer),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(unsupported.code, axo_managed_agents::ErrorCode::Unsupported);
    let (first, _) = prompt(&f, id, "first").await;
    let trace = f.directory.join("agy.log");
    f.until("first prompt", || {
        fs::read_to_string(&trace).unwrap().contains("first")
    })
    .await;
    let (second, _) = prompt(&f, id, "second").await;
    assert_eq!(second.state, SubmissionState::Queued);
    let path = crate::session_context::path(&f.core, id);
    crate::session_context::apply(
        &path,
        crate::session_context::Assignment {
            role: crate::session_context::Role::Member,
            revision: 1,
            project_id: Some(SessionId::new_v4().unwrap()),
            project_name: Some("test".into()),
            instructions: Some("editable sentinel".into()),
        },
    )
    .unwrap();
    std::io::Write::write_all(&mut writer, b"x").unwrap();
    for (sub, text) in [(first, "first"), (second, "second")] {
        let done = result(&f, id, &sub).await;
        assert_eq!(done.state, SubmissionState::Completed, "{done:?}");
        assert_eq!(done.reply.unwrap().text, format!("answer {text}"));
    }
    f.restart().await;
    assert_eq!(f.listed(id).unwrap().agent, AgentKind::Agy);
    let (third, _) = prompt(&f, id, "third").await;
    assert_eq!(
        result(&f, id, &third).await.reply.unwrap().text,
        "answer third"
    );
    let (lost, _) = prompt(&f, id, "lost").await;
    let failed = result(&f, id, &lost).await;
    assert_eq!(failed.state, SubmissionState::Failed);
    assert_eq!(failed.error.unwrap().code, "indeterminate");
    fs::write(f.directory.join("drift"), "").unwrap();
    f.restart().await;
    f.until("a changed effort must prevent rebinding", || {
        f.listed(id)
            .is_some_and(|row| row.status == axo_protocol::SessionStatus::Unavailable)
    })
    .await;
    let (duplicate, reused) = prompt(&f, id, "lost").await;
    assert!(reused);
    assert_eq!(duplicate.id, lost.id);
    crate::sessions::close(&f.core, id).await.unwrap();
    let archived = service::get(
        &f.core,
        &Principal::Person,
        service::GetParams {
            agent_id: id.to_string(),
        },
    )
    .await
    .unwrap();
    assert_eq!(archived["agent"]["harness"], "agy");
    assert!(
        crate::sessions::attach_compute(&f.core, id, AgentKind::Pi, None, false)
            .await
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(trace).unwrap(),
        "session/new\nfirst\nsecond\nclose\nsession/load\nthird\nlost\nsession/load\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn managed_agy_permissions() {
    use axo_protocol::elicitation::{Asker, ElicitationAnswer, Reply};
    if !scripted_peer("managed_agy_permissions") {
        return;
    }
    let f = Fixture::new().await;
    let created = create(&f, None).await.unwrap();
    let id = SessionId::parse(created["agent"]["id"].as_str().unwrap()).unwrap();
    f.wait_for_pi(id).await;
    crate::ops::set_model(
        &f.core,
        id,
        Some(("antigravity".into(), "gemini-helium".into())),
        Some(ThinkingLevel::Medium),
    )
    .await
    .unwrap();
    let questions = &f.core.questions;
    let gate = f.directory.join("finish");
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
    for case in [
        "withdraw",
        "ended",
        "accept",
        "decline",
        "wrong",
        "unknown",
        "duplicate",
        "foreign",
        "stop",
    ] {
        let text = format!("permission-{case}");
        let (sub, _) = prompt(&f, id, &text).await;
        if matches!(case, "accept" | "decline" | "withdraw" | "ended" | "stop") {
            f.until("AGY permission to reach the user", || {
                !questions.pending().is_empty()
            })
            .await;
            let q = questions.pending().pop().unwrap();
            assert_eq!(q.session_id, id);
            assert_eq!(q.asked_by, Asker::Agent);
            for part in ["axo", "projects_get", "test-project"] {
                assert!(q.message.contains(part), "missing {part}");
            }
            let resolve = |answer| questions.resolve(f.core.as_ref(), &q.id, answer, Reply::Bare);
            match case {
                "accept" => {
                    resolve(ElicitationAnswer::Accept).unwrap();
                }
                "decline" => {
                    resolve(ElicitationAnswer::Decline).unwrap();
                }
                "ended" => {
                    std::io::Write::write_all(&mut writer, b"x").unwrap();
                    f.until("question withdrawn on turn completion", || {
                        questions.pending().is_empty()
                    })
                    .await;
                }
                "withdraw" => assert!(questions.cancel(f.core.as_ref(), &q.id)),
                _ => {
                    assert!(crate::ops::cancel_turn(&f.core, id).await.unwrap());
                    f.until("permission cancellation and stop", || {
                        fs::read_to_string(f.directory.join("agy.log"))
                            .unwrap()
                            .contains("stopped")
                    })
                    .await;
                }
            }
            assert!(resolve(ElicitationAnswer::Accept).is_err());
        }
        if case != "stop" {
            let done = result(&f, id, &sub).await;
            if case == "ended" {
                // The peer ended without assistant text while the question was open.
                assert_eq!(done.state, SubmissionState::Failed);
                assert_eq!(done.error.unwrap().code, "incompleteTurn");
            } else {
                assert_eq!(done.state, SubmissionState::Completed, "{case}: {done:?}");
            }
        }
        assert!(questions.pending().is_empty());
    }
}
