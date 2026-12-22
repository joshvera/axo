//! Managed terminal contracts exercised against a scripted provider in a real PTY.
use super::{
    AgentKind, Fixture, Principal, PromptParams, SessionId, SubmissionState, ThinkingLevel,
    barrier, create, create_params, fs, prompt, result, service,
};

fn scripted_peer(name: &str) -> bool {
    super::scripted_peer(&format!("terminal::{name}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_late_turn_refusal_is_durable() {
    use std::io::Write;
    if !scripted_peer("native_terminal_late_turn_refusal_is_durable") {
        return;
    }
    let (mut f, id) = terminal_fixture().await;
    let mut bind = barrier(&f, "hold-bind");
    let mut turn = barrier(&f, "gate");
    f.restart().await;
    let send = |text: &str| {
        service::prompt(
            &f.core,
            &Principal::Person,
            PromptParams {
                agent_id: id.to_string(),
                request_id: format!("request-{text}"),
                text: text.into(),
                delivery: Some(axo_managed_agents::Delivery::Turn),
            },
        )
    };
    // Let both callers receive their durable handles while the link is starting.
    let first = send("first").await.unwrap();
    let refused = send("late").await.unwrap();
    let first: super::Submission = serde_json::from_value(first["submission"].clone()).unwrap();
    let second: super::Submission = serde_json::from_value(refused["submission"].clone()).unwrap();
    bind.write_all(b"x").unwrap();
    f.until("first turn dispatched", || {
        fs::read_to_string(f.directory.join("agy.log"))
            .unwrap()
            .contains("first")
    })
    .await;
    let rejected = result(&f, id, &second).await;
    turn.write_all(b"x").unwrap();
    assert_eq!(
        rejected.state,
        SubmissionState::Failed,
        "late refusal stranded: {rejected:?}"
    );
    assert_eq!(rejected.error.unwrap().code, "busy");
    let ok = result(&f, id, &first).await;
    assert_eq!(ok.state, SubmissionState::Completed, "{ok:?}");
    let retry = send("late").await.unwrap();
    assert_eq!(retry["duplicate"], true);
    assert_eq!(retry["submission"]["id"], second.id.as_str());
    assert!(
        !fs::read_to_string(f.directory.join("agy.log"))
            .unwrap()
            .lines()
            .any(|s| s == "late")
    );
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_approval_supersedes_provisional_idle() {
    use axo_protocol::elicitation::{ElicitationAnswer, Reply};
    if !scripted_peer("native_terminal_approval_supersedes_provisional_idle") {
        return;
    }
    let (f, id) = terminal_fixture().await;
    let (sub, _) = prompt(&f, id, "permission-after-idle").await;
    let questions = &f.core.questions;
    f.until("approval shown", || !questions.pending().is_empty())
        .await;
    let q = questions.pending().pop().unwrap();
    let held = service::submission(
        &f.core,
        &Principal::Person,
        super::SubmissionParams {
            agent_id: id.to_string(),
            submission_id: sub.id.as_str().into(),
            wait_ms: Some(2600),
        },
    )
    .await
    .unwrap();
    let held: super::Submission = serde_json::from_value(held["submission"].clone()).unwrap();
    assert_eq!(
        held.state,
        SubmissionState::Running,
        "idle killed a pending approval: {held:?}"
    );
    questions
        .resolve(
            f.core.as_ref(),
            &q.id,
            ElicitationAnswer::Decline,
            Reply::Bare,
        )
        .unwrap();
    let done = result(&f, id, &sub).await;
    assert_eq!(done.state, SubmissionState::Completed, "{done:?}");
    assert_eq!(done.reply.unwrap().text, "answer permission-after-idle");
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_event_gap_preserves_live_work() {
    use std::io::Write;
    if !scripted_peer("native_terminal_event_gap_preserves_live_work") {
        return;
    }
    let (f, id) = terminal_fixture().await;
    let mut gate = barrier(&f, "gate");
    let (first, _) = prompt(&f, id, "first").await;
    let (second, _) = prompt(&f, id, "second").await;
    crate::agents::tracker::reconcile_after_lag(&f.core).await;
    gate.write_all(b"x").unwrap();
    for (sub, reply) in [(first, "answer first"), (second, "answer second")] {
        let done = result(&f, id, &sub).await;
        assert_eq!(done.state, SubmissionState::Completed, "{done:?}");
        assert_eq!(done.reply.unwrap().text, reply);
    }
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_restart_failure_settles_pending_work() {
    use std::io::Write;
    if !scripted_peer("native_terminal_restart_failure_settles_pending_work") {
        return;
    }
    let (f, id) = terminal_fixture().await;
    let mut exit = barrier(&f, "hold-exit");
    crate::ops::restart_for_client(&f.core, id).await.unwrap();
    f.until("original writer exiting", || {
        f.directory.join("retiring").exists()
    })
    .await;
    let (next, _) = prompt(&f, id, "replacement").await;
    assert_eq!(next.state, SubmissionState::Queued);
    fs::rename(f.directory.join("native-mcp"), f.directory.join("conflict")).unwrap();
    exit.write_all(b"x").unwrap();
    let done = result(&f, id, &next).await;
    assert_eq!(
        done.state,
        SubmissionState::Dropped,
        "failed launch stranded pending work: {done:?}"
    );
    assert!(
        !fs::read_to_string(f.directory.join("agy.log"))
            .unwrap()
            .contains("replacement")
    );
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_restart_preserves_only_replacement_work() {
    use std::io::Write;
    if !scripted_peer("native_terminal_restart_preserves_only_replacement_work") {
        return;
    }
    let (f, id) = terminal_fixture().await;
    let stop = axo_ipc::stop::Stop::default();
    crate::agents::tracker::spawn_tracker(f.core.clone(), stop.clone());
    let mut exit = barrier(&f, "hold-exit");
    crate::ops::restart_for_client(&f.core, id).await.unwrap();
    f.until("original writer exiting", || {
        f.directory.join("retiring").exists()
    })
    .await;
    let (next, _) = prompt(&f, id, "replacement").await;
    assert_eq!(next.state, SubmissionState::Queued);
    exit.write_all(b"x").unwrap();
    let log = f.directory.join("agy.log");
    f.until("replacement turn reached AGY", || {
        fs::read_to_string(&log).unwrap().contains("replacement")
    })
    .await;
    let done = result(&f, id, &next).await;
    assert_eq!(
        done.state,
        SubmissionState::Completed,
        "executed but misreported: {done:?}"
    );
    assert_eq!(done.reply.unwrap().text, "answer replacement");
    assert_eq!(
        fs::read_to_string(log)
            .unwrap()
            .matches("replacement")
            .count(),
        1
    );
    stop.stop();
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_declines_invalid_input_before_a_slow_bind() {
    use std::io::Write;
    if !scripted_peer("native_terminal_declines_invalid_input_before_a_slow_bind") {
        return;
    }
    let (mut f, id) = terminal_fixture().await;
    let mut gate = barrier(&f, "hold-bind");
    f.restart().await;
    let refused = service::prompt(
        &f.core,
        &Principal::Person,
        PromptParams {
            agent_id: id.to_string(),
            request_id: "fresh-request".into(),
            text: "/fork".into(),
            delivery: None,
        },
    )
    .await;
    gate.write_all(b"x").unwrap();
    assert_eq!(
        refused.unwrap_err().code,
        axo_managed_agents::ErrorCode::Unsupported
    );
    let open = f
        .core
        .store
        .call(move |db| axo_store::list_open_submissions_for_session(db, id))
        .await
        .unwrap();
    assert!(open.is_empty());
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_continuing_activity_supersedes_provisional_idle() {
    use std::io::Write;
    if !scripted_peer("native_terminal_continuing_activity_supersedes_provisional_idle") {
        return;
    }
    for name in ["continuing-status", "continuing-invocation"] {
        let (f, id) = terminal_fixture().await;
        let mut gate = barrier(&f, "gate");
        let (sub, _) = prompt(&f, id, name).await;
        f.until("provider confirmed ongoing work", || {
            fs::read_to_string(f.directory.join("agy.log"))
                .unwrap()
                .contains("\ncontinuing\n")
        })
        .await;
        // Hold the provider beyond the two-second idle grace. A premature
        // terminal state wakes the waiter immediately and fails the assertion.
        let held = service::submission(
            &f.core,
            &Principal::Person,
            super::SubmissionParams {
                agent_id: id.to_string(),
                submission_id: sub.id.as_str().into(),
                wait_ms: Some(2600),
            },
        )
        .await
        .unwrap();
        let held: super::Submission = serde_json::from_value(held["submission"].clone()).unwrap();
        assert_eq!(held.state, SubmissionState::Running, "{name} {held:?}");
        gate.write_all(b"x").unwrap();
        let done = result(&f, id, &sub).await;
        assert_eq!(done.state, SubmissionState::Completed, "{name} {done:?}");
        assert_eq!(done.reply.unwrap().text, format!("answer {name}"));
        crate::sessions::close(&f.core, id).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_classifies_malformed_mcp_calls_as_denied() {
    if !scripted_peer("native_terminal_classifies_malformed_mcp_calls_as_denied") {
        return;
    }
    let (f, id) = terminal_fixture().await;
    for case in ["no-server", "invalid-server", "no-args", "no-call"] {
        let (sub, _) = prompt(&f, id, &format!("permission-{case}")).await;
        let done = result(&f, id, &sub).await;
        assert_eq!(done.state, SubmissionState::Completed, "{case}: {done:?}");
        assert!(f.core.questions.pending().is_empty());
    }
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_adoption_requires_a_saved_selection() {
    if !super::scripted_peer_with_default(
        "terminal::native_terminal_adoption_requires_a_saved_selection",
        false,
    ) {
        return;
    }
    let mut f = Fixture::new().await;
    fs::write(f.directory.join("native-mcp"), "").unwrap();
    fs::write(f.directory.join("session-profile"), "gemini-helium-medium").unwrap();
    let created = create(&f, None).await.unwrap();
    let id = SessionId::parse(created["agent"]["id"].as_str().unwrap()).unwrap();
    f.wait_for_pi(id).await;
    let opt_ins = f.core.pi_directories.bridges.with_file_name("agy-terminal");
    fs::create_dir_all(&opt_ins).unwrap();
    fs::write(opt_ins.join(id.to_string()), "").unwrap();
    f.restart().await;
    let log = f.directory.join("agy.log");
    f.until("refusal or accidental launch", || {
        f.listed(id)
            .is_some_and(|row| row.status == axo_protocol::SessionStatus::Unavailable)
            || fs::read_to_string(&log).unwrap().contains("terminal ")
    })
    .await;
    let trace = fs::read_to_string(log).unwrap();
    assert!(
        !trace.contains("terminal "),
        "silently chose a model: {trace}"
    );
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_unconfirmed_start_drops_waiting_work_without_pasting() {
    if !scripted_peer("native_terminal_unconfirmed_start_drops_waiting_work_without_pasting") {
        return;
    }
    let (mut f, id) = terminal_fixture().await;
    let mut gate = barrier(&f, "wrong-model");
    f.restart().await;
    let stop = axo_ipc::stop::Stop::default();
    crate::agents::tracker::spawn_tracker(f.core.clone(), stop.clone());
    let (sub, _) = prompt(&f, id, "never-paste").await;
    assert_eq!(sub.state, SubmissionState::Queued);
    std::io::Write::write_all(&mut gate, b"x").unwrap();
    let response = service::submission(
        &f.core,
        &Principal::Person,
        super::SubmissionParams {
            agent_id: id.to_string(),
            submission_id: sub.id.as_str().into(),
            wait_ms: Some(20_000),
        },
    )
    .await
    .unwrap();
    let done: super::Submission = serde_json::from_value(response["submission"].clone()).unwrap();
    stop.stop();
    assert_eq!(
        done.state,
        SubmissionState::Dropped,
        "stranded work: {done:?}"
    );
    f.until("unconfirmed terminal retired", || {
        f.listed(id)
            .is_some_and(|row| row.status == axo_protocol::SessionStatus::Unavailable)
    })
    .await;
    let trace = fs::read_to_string(f.directory.join("agy.log")).unwrap();
    assert_eq!(trace.matches("terminal ").count(), 2, "{trace}");
    assert!(!trace.contains("never-paste"));
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_resumes_only_opted_in_sessions_with_their_saved_selection() {
    use crate::test_support::pid;
    use axo_protocol::PaneRole;

    if !super::scripted_peer_with_default(
        "terminal::native_terminal_resumes_only_opted_in_sessions_with_their_saved_selection",
        false,
    ) {
        return;
    }
    for (model, effort) in [
        ("gemini-4-neon", ThinkingLevel::High),
        ("gemini-helium", ThinkingLevel::Low),
        ("gemini-helium", ThinkingLevel::Medium),
    ] {
        let mut f = Fixture::new().await;
        fs::write(f.directory.join("native-mcp"), "").unwrap();
        fs::write(
            f.directory.join("session-profile"),
            format!("{model}-{}", effort.as_str()),
        )
        .unwrap();
        let mut params = create_params(&f, None);
        params.model = Some(format!("antigravity/{model}"));
        params.thinking_level = Some(effort);
        let created = service::create(&f.core, &Principal::Person, params)
            .await
            .unwrap();
        let id = SessionId::parse(created["agent"]["id"].as_str().unwrap()).unwrap();
        let initial = f.listed(id).unwrap();
        assert_eq!(
            pid(&initial, PaneRole::Pi),
            0,
            "an unmarked session starts on ACP"
        );
        let opt_ins = f.core.pi_directories.bridges.with_file_name("agy-terminal");
        fs::create_dir_all(&opt_ins).unwrap();
        fs::write(opt_ins.join(id.to_string()), "").unwrap();
        for input in ["handoff", "continued"] {
            f.restart().await;
            f.wait_for_pi(id).await;
            let record = f.listed(id).unwrap();
            assert!(
                pid(&record, PaneRole::Pi) > 0,
                "opted-in {model} {effort:?} must wake on a real PTY"
            );
            // Bound and pi.state are separate events.
            f.until("the native model announcement", || {
                f.listed(id)
                    .and_then(|r| r.pi)
                    .and_then(|pi| pi.model)
                    .is_some()
            })
            .await;
            let pi = f.listed(id).unwrap().pi.unwrap();
            assert_eq!(pi.model.unwrap().id, model);
            assert_eq!(pi.thinking_level, effort);
            let (sub, _) = prompt(&f, id, input).await;
            let done = result(&f, id, &sub).await;
            assert_eq!(done.state, SubmissionState::Completed, "{done:?}");
            assert_eq!(done.reply.unwrap().text, format!("answer {input}"));
        }
        fs::write(opt_ins.join(id.to_string()), "invalid").unwrap();
        f.restart().await;
        f.until("refusal or accidental ACP fallback", || {
            f.listed(id)
                .is_some_and(|row| row.status == axo_protocol::SessionStatus::Unavailable)
                || fs::read_to_string(f.directory.join("agy.log"))
                    .unwrap()
                    .contains("session/load")
        })
        .await;
        let trace = fs::read_to_string(f.directory.join("agy.log")).unwrap();
        assert!(!trace.contains("session/load"), "fell back to ACP: {trace}");
        fs::write(opt_ins.join(id.to_string()), "").unwrap();
        fs::write(f.directory.join("missing-profile"), "").unwrap();
        f.restart().await;
        f.until("a missing native profile must prevent launch", || {
            f.listed(id)
                .is_some_and(|row| row.status == axo_protocol::SessionStatus::Unavailable)
        })
        .await;
        crate::sessions::close(&f.core, id).await.unwrap();
        let trace = fs::read_to_string(f.directory.join("agy.log")).unwrap();
        assert_eq!(trace.matches("session/new").count(), 1, "{trace}");
        assert_eq!(trace.matches("terminal ").count(), 2, "{trace}");
        assert_eq!(trace.matches("handoff").count(), 1, "{trace}");
        assert_eq!(trace.matches("continued").count(), 1, "{trace}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_catalog_matches_the_selectable_profile() {
    if !scripted_peer("native_terminal_catalog_matches_the_selectable_profile") {
        return;
    }
    let f = Fixture::new().await;
    fs::write(f.directory.join("catalog"), "").unwrap();
    let models = axo_agent::catalog::models(&f.directory, AgentKind::Agy)
        .await
        .unwrap();
    assert_eq!(
        models,
        vec![axo_protocol::PiModelInfo {
            provider: "antigravity".into(),
            id: "gemini-helium".into(),
            name: "Gemini Helium".into(),
            thinking_levels: vec![ThinkingLevel::Medium],
        }]
    );
    fs::write(f.directory.join("no-helium"), "").unwrap();
    assert!(
        axo_agent::catalog::models(&f.directory, AgentKind::Agy)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_rejects_unusable_workspace_before_pty_launch() {
    if !scripted_peer("native_terminal_rejects_unusable_workspace_before_pty_launch") {
        return;
    }
    for case in ["missing", "conflict", "no-helium"] {
        let f = Fixture::new().await;
        if case == "no-helium" {
            fs::write(f.directory.join("native-mcp"), "").unwrap();
        }
        fs::write(f.directory.join(case), "").unwrap();
        create(&f, None).await.unwrap_err();
        let trace = fs::read_to_string(f.directory.join("agy.log")).unwrap_or_default();
        assert!(!trace.contains("terminal "), "{case}: {trace}");
        assert_eq!(trace.contains("session/new"), case == "no-helium");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal() {
    if !scripted_peer("native_terminal") {
        return;
    }
    let mut f = Fixture::new().await;
    f.listen();
    fs::write(f.directory.join("native-mcp"), "").unwrap();
    let mut params = create_params(&f, None);
    params.model = Some("antigravity/gemini-helium".into());
    params.thinking_level = Some(ThinkingLevel::Medium);
    let created = service::create(&f.core, &Principal::Person, params)
        .await
        .unwrap();
    let id = SessionId::parse(created["agent"]["id"].as_str().unwrap()).unwrap();
    f.wait_for_pi(id).await;
    let record = f.listed(id).unwrap();
    assert!(
        crate::test_support::pid(&record, axo_protocol::PaneRole::Pi) > 0,
        "native AGY must expose a live terminal pane to axo attach"
    );
    let shell = crate::test_support::pane(&record, axo_protocol::PaneRole::Pi);
    let socket = f.core.attach_socket_path.clone();
    let attachment =
        tokio::task::spawn_blocking(move || axo_pty::attach::open_snapshot(&socket, shell.get()))
            .await
            .unwrap()
            .unwrap();
    assert!(String::from_utf8_lossy(attachment.replay()).contains("Native AGY pane"));
    drop(attachment);
    let (first, _) = prompt(&f, id, "first").await;
    let done = result(&f, id, &first).await;
    assert_eq!(done.state, SubmissionState::Completed, "{done:?}");
    assert_eq!(done.reply.unwrap().text, "answer first");
    f.restart().await;
    let (again, reused) = prompt(&f, id, "first").await;
    assert!(reused);
    assert_eq!(again.id, first.id);
    let (second, _) = prompt(&f, id, "second").await;
    assert_eq!(
        result(&f, id, &second).await.reply.unwrap().text,
        "answer second"
    );
    crate::sessions::close(&f.core, id).await.unwrap();
    let trace = fs::read_to_string(f.directory.join("agy.log")).unwrap();
    let session = trace
        .lines()
        .find_map(|line| line.strip_prefix("terminal "))
        .unwrap();
    assert!(axo_protocol::is_uuid(session));
    assert_eq!(
        trace,
        format!("session/new\nclose\nterminal {session}\nfirst\nterminal {session}\nsecond\n")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_and_remote_chat_share_one_history() {
    use axo_ipc::Extension;
    use axo_managed_agents::HistoryItemKind::{Assistant, User};
    use serde_json::{Value, json};
    use std::io::Write;

    if !scripted_peer("native_terminal_and_remote_chat_share_one_history") {
        return;
    }
    let (mut f, id) = terminal_fixture().await;
    f.listen();
    let record = f.listed(id).unwrap();
    let shell = crate::test_support::pane(&record, axo_protocol::PaneRole::Pi);
    let path = record.pi_session_file.unwrap();
    let history = || crate::agents::history::read_messages(&path, &Default::default());
    let socket = f.core.attach_socket_path.clone();
    let pane = tokio::task::spawn_blocking(move || axo_pty::attach::connect(&socket, shell.get()))
        .await
        .unwrap()
        .unwrap();
    fs::File::from(pane.pty.try_clone().unwrap())
        .write_all(b"desktop\r")
        .unwrap();
    f.until("the terminal reply in Axo history", || {
        history()
            .iter()
            .any(|item| item.text.as_deref() == Some("answer desktop"))
    })
    .await;

    let mut handler = jsonrpc_core::IoHandler::new();
    crate::remote::Remote::new(f.core.clone()).register(&mut handler);
    let send = async |params: Value| -> Value {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "axo.remote.session.prompt", "params": params});
        let answer = axo_ipc::peer::as_relay(handler.handle_request(&request.to_string())).await;
        serde_json::from_str(&answer.unwrap()).unwrap()
    };
    // The phone and web retry a refused interrupt as a follow-up with the same command ID.
    let mut params = json!({
        "target": {"hostId": f.core.host_id, "hostGeneration": f.core.host_generation},
        "sessionId": id, "commandId": axo_protocol::new_uuid_v4().unwrap(),
        "text": "mobile", "delivery": "interrupt"
    });
    let mut response = send(params.clone()).await;
    if response["error"]["code"] == -32602 {
        params.as_object_mut().unwrap().remove("delivery");
        response = send(params).await;
    }
    assert_eq!(response["result"]["accepted"], true, "{response}");
    drop(pane);
    f.until("the remote reply in the same history", || {
        history()
            .iter()
            .any(|item| item.text.as_deref() == Some("answer mobile"))
    })
    .await;
    crate::sessions::close(&f.core, id).await.unwrap();
    let entries = history();
    let messages: Vec<_> = entries
        .iter()
        .filter_map(|it| Some((it.kind, it.text.as_deref()?)))
        .collect();
    assert_eq!(
        messages,
        [
            (User, "desktop"),
            (Assistant, "answer desktop"),
            (User, "mobile"),
            (Assistant, "answer mobile")
        ]
    );
    let trace = fs::read_to_string(f.directory.join("agy.log")).unwrap();
    assert_eq!(trace.matches("terminal ").count(), 1, "{trace}");
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_restart_with_pending_approval_and_follow_up() {
    use crate::test_support::{alive, pid};
    use axo_protocol::PaneRole;
    if !scripted_peer("native_terminal_restart_with_pending_approval_and_follow_up") {
        return;
    }
    let (f, id) = terminal_fixture().await;
    let previous = pid(&f.listed(id).unwrap(), PaneRole::Pi);
    let (active, _) = prompt(&f, id, "permission-restart").await;
    f.until("pending approval", || {
        !f.core.questions.pending().is_empty()
    })
    .await;
    let (queued, _) = prompt(&f, id, "queued").await;
    assert_eq!(queued.state, SubmissionState::Queued);
    let handle = f.core.registry.get(id).unwrap();
    assert!(!handle.with(|session| session.sleep_pi()).await.unwrap());
    crate::ops::restart_for_client(&f.core, id).await.unwrap();
    f.until("replaced the original AGY writer", || {
        let current = pid(&f.listed(id).unwrap(), PaneRole::Pi);
        current != previous && alive(current) && !alive(previous)
    })
    .await;
    f.wait_for_pi(id).await;
    assert!(f.core.questions.pending().is_empty());
    let interrupted = result(&f, id, &active).await;
    assert_eq!(
        interrupted.state,
        SubmissionState::Failed,
        "{interrupted:?}"
    );
    assert_eq!(interrupted.error.unwrap().code, "indeterminate");
    assert_eq!(
        result(&f, id, &queued).await.state,
        SubmissionState::Dropped
    );
    let (next, _) = prompt(&f, id, "restarted").await;
    assert_eq!(
        result(&f, id, &next).await.reply.unwrap().text,
        "answer restarted"
    );
    let trace = fs::read_to_string(f.directory.join("agy.log")).unwrap();
    assert!(
        !trace.contains("queued") && trace.matches("permission-restart").count() == 1,
        "{trace}"
    );
    assert!(
        trace.contains(&format!("graceful {previous}\n")),
        "AGY was killed without a graceful exit: {trace}"
    );
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_sleep_releases_writer_before_wake() {
    use crate::test_support::{alive, pid};
    use axo_protocol::PaneRole;
    if !scripted_peer("native_terminal_sleep_releases_writer_before_wake") {
        return;
    }
    let (f, id) = terminal_fixture().await;
    let previous = pid(&f.listed(id).unwrap(), PaneRole::Pi);
    assert!(
        f.core
            .registry
            .get(id)
            .unwrap()
            .with(|s| s.sleep_pi())
            .await
            .unwrap()
    );
    f.until("AGY pane asleep", || {
        !alive(previous) && pid(&f.listed(id).unwrap(), PaneRole::Pi) == 0
    })
    .await;
    let (next, _) = prompt(&f, id, "awake").await;
    assert_eq!(
        result(&f, id, &next).await.reply.unwrap().text,
        "answer awake"
    );
    let trace = fs::read_to_string(f.directory.join("agy.log")).unwrap();
    assert_eq!(trace.matches("session/new").count(), 1);
    assert!(
        trace.contains(&format!("graceful {previous}\n")),
        "idle terminal was killed without a graceful exit: {trace}"
    );
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_follow_up_waits_for_idle_and_refreshes_project_context() {
    if !scripted_peer("native_terminal_follow_up_waits_for_idle_and_refreshes_project_context") {
        return;
    }
    let (f, id) = terminal_fixture().await;
    let mut writer = barrier(&f, "gate");
    let (first, _) = prompt(&f, id, "first").await;
    let (next, duplicate) = prompt(&f, id, "member").await;
    assert!(!duplicate);
    assert_eq!(next.state, SubmissionState::Queued);
    let (again, duplicate) = prompt(&f, id, "member").await;
    assert!(duplicate);
    assert_eq!(next.id, again.id);
    crate::session_context::apply(
        &crate::session_context::path(&f.core, id),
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
    for (sub, expected) in [(first, "answer first"), (next, "answer member")] {
        let done = result(&f, id, &sub).await;
        assert_eq!(done.state, SubmissionState::Completed, "{done:?}");
        assert_eq!(done.reply.unwrap().text, expected);
    }
    let trace = fs::read_to_string(f.directory.join("agy.log")).unwrap();
    assert!(trace.ends_with("\nfirst\nmember\n"), "{trace}");
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_withdraws_a_disconnected_approval_once() {
    use axo_protocol::elicitation::{ElicitationAnswer, Reply};
    use std::io::Write;
    if !scripted_peer("native_terminal_withdraws_a_disconnected_approval_once") {
        return;
    }
    let (f, id) = terminal_fixture().await;
    let mut gate = barrier(&f, "gate");
    let mut resume = barrier(&f, "resume");
    let (sub, _) = prompt(&f, id, "permission-disconnect").await;
    let questions = &f.core.questions;
    f.until("Axo question opened", || !questions.pending().is_empty())
        .await;
    let q = questions.pending().pop().unwrap();
    gate.write_all(b"x").unwrap();
    f.until("hook EOF retired the question", || {
        questions.pending().is_empty()
    })
    .await;
    assert!(
        questions
            .resolve(
                f.core.as_ref(),
                &q.id,
                ElicitationAnswer::Accept,
                Reply::Bare
            )
            .is_err()
    );
    resume.write_all(b"x").unwrap();
    let result = result(&f, id, &sub).await;
    assert_eq!(result.state, SubmissionState::Completed, "{result:?}");
    assert!(questions.pending().is_empty());
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_adopts_an_existing_history_without_a_native_cursor() {
    if !scripted_peer("native_terminal_adopts_an_existing_history_without_a_native_cursor") {
        return;
    }
    let mut f = Fixture::new().await;
    fs::write(f.directory.join("native-mcp"), "").unwrap();
    fs::write(f.directory.join("old-history"), "").unwrap();
    let created = create(&f, None).await.unwrap();
    let id = SessionId::parse(created["agent"]["id"].as_str().unwrap()).unwrap();
    f.wait_for_pi(id).await;
    f.restart().await;
    let (sent, _) = prompt(&f, id, "previous").await;
    let done = result(&f, id, &sent).await;
    assert_eq!(done.state, SubmissionState::Completed, "{done:?}");
    assert_eq!(done.reply.unwrap().text, "answer previous");
    let trace = fs::read_to_string(f.directory.join("agy.log")).unwrap();
    assert_eq!(trace.matches("session/new").count(), 1);
    assert_eq!(trace.matches("previous").count(), 1);
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_permissions() {
    use axo_protocol::elicitation::{ElicitationAnswer, Reply};
    if !scripted_peer("native_terminal_permissions") {
        return;
    }
    let f = Fixture::new().await;
    fs::write(f.directory.join("native-mcp"), "").unwrap();
    let created = create(&f, None).await.unwrap();
    let id = SessionId::parse(created["agent"]["id"].as_str().unwrap()).unwrap();
    f.wait_for_pi(id).await;
    let questions = &f.core.questions;
    for case in [
        "accept",
        "decline",
        "withdraw",
        "wrong",
        "malformed",
        "foreign",
        "stop",
        "after-stop",
    ] {
        let text = if case == "after-stop" {
            "recovered".to_owned()
        } else {
            format!("permission-{case}")
        };
        let (sub, _) = prompt(&f, id, &text).await;
        if matches!(case, "accept" | "decline" | "withdraw" | "stop") {
            f.until(
                "the native Axo tool call reached the question service",
                || {
                    !questions.pending().is_empty()
                        || f.listed(id).unwrap().status == axo_protocol::SessionStatus::Unavailable
                },
            )
            .await;
            let q = questions
                .pending()
                .pop()
                .expect("missing Axo question for native AGY");
            assert_eq!(q.session_id, id);
            assert!(q.message.contains("axo/projects_get") && q.message.contains("test-project"));
            let answer = |choice| questions.resolve(f.core.as_ref(), &q.id, choice, Reply::Bare);
            match case {
                "accept" => {
                    answer(ElicitationAnswer::Accept).unwrap();
                }
                "decline" => {
                    answer(ElicitationAnswer::Decline).unwrap();
                }
                "withdraw" => assert!(questions.cancel(f.core.as_ref(), &q.id)),
                _ => assert!(crate::ops::cancel_turn(&f.core, id).await.unwrap()),
            }
            f.until("question retired", || questions.pending().is_empty())
                .await;
            assert!(answer(ElicitationAnswer::Accept).is_err());
        }
        let done = result(&f, id, &sub).await;
        if case == "stop" {
            assert_eq!(done.state, SubmissionState::Cancelled);
        } else {
            assert_eq!(done.state, SubmissionState::Completed, "{done:?}");
            if case == "accept" {
                assert_eq!(done.reply.unwrap().text, "answer permission-accept");
            }
        }
    }
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_recovers_after_cancelled_input() {
    if !scripted_peer("native_terminal_recovers_after_cancelled_input") {
        return;
    }
    for restart in [false, true] {
        let (mut f, id) = terminal_fixture().await;
        let (sub, _) = prompt(&f, id, "aborted").await;
        assert_eq!(result(&f, id, &sub).await.state, SubmissionState::Cancelled);
        f.until("idle following cancellation", || {
            fs::read_to_string(f.directory.join("agy.log"))
                .unwrap()
                .contains("cancel settled")
        })
        .await;
        if restart {
            f.restart().await;
        }
        let (next, _) = prompt(&f, id, "next").await;
        let done = result(&f, id, &next).await;
        assert_eq!(
            done.state,
            SubmissionState::Completed,
            "restart={restart} {done:?}"
        );
        assert_eq!(done.reply.unwrap().text, "answer next");
        crate::sessions::close(&f.core, id).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_finishing_during_cancellation_preserves_reply() {
    if !scripted_peer("native_terminal_finishing_during_cancellation_preserves_reply") {
        return;
    }
    let (f, id) = terminal_fixture().await;
    let (sub, _) = prompt(&f, id, "cancel-race").await;
    assert!(
        !crate::ops::cancel_turn(&f.core, id).await.unwrap(),
        "Ctrl-C alone cannot confirm cancellation"
    );
    assert_eq!(
        result(&f, id, &sub).await.reply.unwrap().text,
        "answer cancel-race"
    );
    crate::sessions::close(&f.core, id).await.unwrap();
}

async fn terminal_fixture() -> (Fixture, SessionId) {
    let f = Fixture::new().await;
    fs::write(f.directory.join("native-mcp"), "").unwrap();
    let created = create(&f, None).await.unwrap();
    let id = SessionId::parse(created["agent"]["id"].as_str().unwrap()).unwrap();
    f.wait_for_pi(id).await;
    (f, id)
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_unconfirmed_idle_or_stop_fails_without_replay() {
    if !scripted_peer("native_terminal_unconfirmed_idle_or_stop_fails_without_replay") {
        return;
    }
    for name in ["lost-stop", "cancel-ignored"] {
        let (f, id) = terminal_fixture().await;
        let (sub, _) = prompt(&f, id, name).await;
        if name == "cancel-ignored" {
            assert!(
                crate::ops::cancel_turn(&f.core, id).await.is_err(),
                "no cancellation proof"
            );
        }
        let failed = result(&f, id, &sub).await;
        assert_eq!(failed.state, SubmissionState::Failed, "{name}: {failed:?}");
        assert_eq!(failed.error.unwrap().code, "indeterminate");
        assert_eq!(
            fs::read_to_string(f.directory.join("agy.log"))
                .unwrap()
                .matches(name)
                .count(),
            1
        );
        crate::sessions::close(&f.core, id).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_refuses_drift_during_dispatch() {
    if !scripted_peer("native_terminal_refuses_drift_during_dispatch") {
        return;
    }
    let (f, id) = terminal_fixture().await;
    let _ = service::prompt(
        &f.core,
        &Principal::Person,
        PromptParams {
            agent_id: id.to_string(),
            request_id: "cross-session".into(),
            text: "switched".into(),
            delivery: None,
        },
    )
    .await
    .unwrap_err();
    f.until("wrong conversation refused by the provider hook", || {
        fs::read_to_string(f.directory.join("agy.log"))
            .unwrap()
            .contains("blocked")
    })
    .await;
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_refused_input_has_no_durable_submission() {
    if !scripted_peer("native_terminal_refused_input_has_no_durable_submission") {
        return;
    }
    let (f, id) = terminal_fixture().await;
    let invalid = PromptParams {
        agent_id: id.to_string(),
        request_id: "request-second".into(),
        text: "/fork".into(),
        delivery: None,
    };
    service::prompt(&f.core, &Principal::Person, invalid)
        .await
        .unwrap_err();
    let open = f
        .core
        .store
        .call(move |db| axo_store::list_open_submissions_for_session(db, id))
        .await
        .unwrap();
    assert!(
        open.is_empty(),
        "a rejected terminal command left a submission"
    );
    let (sub, reused) = prompt(&f, id, "second").await;
    assert!(!reused);
    assert_eq!(
        result(&f, id, &sub).await.reply.unwrap().text,
        "answer second"
    );
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_joins_human_steering_to_the_current_turn() {
    if !scripted_peer("native_terminal_joins_human_steering_to_the_current_turn") {
        return;
    }
    let (f, id) = terminal_fixture().await;
    let (sub, _) = prompt(&f, id, "steering").await;
    let done = result(&f, id, &sub).await;
    assert_eq!(done.state, SubmissionState::Completed, "{done:?}");
    assert_eq!(done.reply.unwrap().text, "answer new direction");
    crate::sessions::close(&f.core, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn native_terminal_lost_reply_is_never_replayed() {
    if !scripted_peer("native_terminal_lost_reply_is_never_replayed") {
        return;
    }
    let mut f = Fixture::new().await;
    fs::write(f.directory.join("native-mcp"), "").unwrap();
    let created = create(&f, None).await.unwrap();
    let id = SessionId::parse(created["agent"]["id"].as_str().unwrap()).unwrap();
    f.wait_for_pi(id).await;
    let (lost, _) = prompt(&f, id, "lost").await;
    let failed = result(&f, id, &lost).await;
    assert_eq!(failed.state, SubmissionState::Failed, "{failed:?}");
    assert_eq!(failed.error.unwrap().code, "indeterminate");
    f.restart().await;
    let (again, reused) = prompt(&f, id, "lost").await;
    assert!(reused);
    assert_eq!(again.id, lost.id);
    assert_eq!(
        fs::read_to_string(f.directory.join("agy.log"))
            .unwrap()
            .lines()
            .filter(|&l| l == "lost")
            .count(),
        1
    );
    crate::sessions::close(&f.core, id).await.unwrap();
}
