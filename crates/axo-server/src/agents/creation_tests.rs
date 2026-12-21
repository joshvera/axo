use crate::agents::{service, sessions_service};
use crate::test_support::{Fixture, Pi};
use axo_managed_agents::{ErrorCode, Principal};
use axo_protocol::{SessionId, ThinkingLevel};

fn request(f: &Fixture, target: Option<SessionId>) -> service::CreateParams {
    service::CreateParams {
        idempotency_key: "create-configured".into(),
        harness: "pi".into(),
        workspace: Some(f.directory.display().to_string()),
        name: None,
        emoji: None,
        session_id: target.map(|id| id.to_string()),
        model: Some("fake/fake-2".into()),
        thinking_level: Some(ThinkingLevel::High),
        instructions: None,
    }
}

pub(super) async fn log_session(f: &Fixture, principal: &Principal) -> SessionId {
    let result = sessions_service::create(
        &f.core,
        principal,
        sessions_service::CreateParams {
            idempotency_key: "create-log".into(),
            workspace: Some(f.directory.display().to_string()),
            name: None,
            labels: None,
            entries: None,
        },
    )
    .await
    .unwrap();
    SessionId::parse(result["session"]["id"].as_str().unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn session_cannot_configure_its_owned_child_by_attaching() {
    let f = Fixture::with(Pi::Fake { turn_ms: 0 }).await;
    let caller = Principal::Session {
        session_id: f.new_session().await.id.to_string(),
    };
    let target = log_session(&f, &caller).await;
    let result = service::create(&f.core, &caller, request(&f, Some(target))).await;
    assert_eq!(result.unwrap_err().code, ErrorCode::UnknownAgent);
    assert!(f.listed(target).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_retries_start_and_configure_once() {
    let f = Fixture::with(Pi::Fake { turn_ms: 0 }).await;
    let create = || service::create(&f.core, &Principal::Person, request(&f, None));
    let (a, b) = tokio::join!(create(), create());
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a["agent"]["id"], b["agent"]["id"]);
    assert_ne!(a["created"], b["created"]);
    assert_eq!(f.pi_log().matches("MODEL:").count(), 1);
    assert_eq!(f.core.catalog.records().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_different_efforts_conflict_before_second_launch() {
    let f = Fixture::with(Pi::Fake { turn_ms: 0 }).await;
    let mut other = request(&f, None);
    other.thinking_level = Some(ThinkingLevel::Low);
    let (a, b) = tokio::join!(
        service::create(&f.core, &Principal::Person, request(&f, None)),
        service::create(&f.core, &Principal::Person, other)
    );
    assert_ne!(a.is_ok(), b.is_ok(), "{a:?} {b:?}");
    assert_eq!(
        a.err().or(b.err()).unwrap().code,
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(f.pi_log().matches("MODEL:").count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn competing_attachment_keys_cannot_both_configure_one_session() {
    let f = Fixture::with(Pi::Fake { turn_ms: 0 }).await;
    let id = f.new_session().await.id;
    f.wait_for_pi(id).await;
    let mut other = request(&f, Some(id));
    other.idempotency_key = "another-attach".into();
    let (a, b) = tokio::join!(
        service::create(&f.core, &Principal::Person, request(&f, Some(id))),
        service::create(&f.core, &Principal::Person, other)
    );
    assert_ne!(a.is_ok(), b.is_ok(), "{a:?} {b:?}");
    assert_eq!(a.err().or(b.err()).unwrap().code, ErrorCode::Unsupported);
    assert_eq!(f.pi_log().matches("MODEL:").count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_attach_releases_only_new_compute_and_preserves_the_log() {
    let f = Fixture::with(Pi::Fake { turn_ms: 0 }).await;
    let log = log_session(&f, &Principal::Person).await;
    let live = f.new_session().await.id;
    f.wait_for_pi(live).await;
    for id in [live, log] {
        let mut req = request(&f, Some(id));
        req.model = Some("fake/unknown".into());
        let error = service::create(&f.core, &Principal::Person, req)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::AgentUnavailable);
        assert_eq!(
            f.core.registry.contains(id),
            id == live,
            "wrong compute lifetime"
        );
    }
    let summary = f
        .core
        .store
        .read(move |db| axo_store::read_session_summary(db, log))
        .await
        .unwrap()
        .unwrap();
    assert!(!summary.archived);
    assert!(summary.pi_session_file.unwrap().is_file());
    let retry = service::create(&f.core, &Principal::Person, request(&f, Some(log)))
        .await
        .unwrap();
    assert_eq!(retry["agent"]["id"], log.to_string());
}

async fn send(f: &Fixture, id: SessionId) -> Result<(), crate::session::prompts::PromptError> {
    use crate::session::prompts::{Origin, Outgoing};
    use axo_protocol::rpc::{PromptDelivery, PromptText};
    crate::sessions::prompt(
        &f.core,
        Outgoing {
            session_id: id,
            text: PromptText::parse("first turn".to_owned()).unwrap(),
            delivery: PromptDelivery::FollowUp,
            origin: Origin::Person,
        },
        None,
        Vec::new(),
        std::time::Duration::ZERO,
    )
    .await
    .map(|_| ())
}

#[tokio::test(flavor = "multi_thread")]
async fn binding_cannot_flush_a_prompt_before_configuration() {
    use crate::session::prompts::PromptError;
    let f = Fixture::with(Pi::Fake { turn_ms: 0 }).await;
    let gate = f.directory.join("startup-gate");
    std::fs::write(&gate, "hold").unwrap();
    let (created, (id, early)) = tokio::join!(
        service::create(&f.core, &Principal::Person, request(&f, None)),
        async {
            f.until("published session", || !f.core.catalog.records().is_empty())
                .await;
            let id = f.core.catalog.records()[0].id;
            let early = send(&f, id).await;
            std::fs::remove_file(gate).unwrap();
            (id, early)
        }
    );
    created.unwrap();
    assert!(
        matches!(early, Err(PromptError::Busy)),
        "{early:?} {}",
        f.pi_log()
    );
    assert!(!f.pi_log().contains("SENT:"));
    send(&f, id).await.unwrap();
    assert!(f.pi_log().contains("SENT:first turn"));
}

#[tokio::test(flavor = "multi_thread")]
async fn connected_attachment_refuses_prompts_until_state_matches() {
    use crate::session::prompts::PromptError;
    let f = Fixture::with(Pi::Fake { turn_ms: 0 }).await;
    let id = f.new_session().await.id;
    f.wait_for_pi(id).await;
    let mut req = request(&f, Some(id));
    // Fake Pi accepts the command but reports provider "fake".
    req.model = Some("other/fake-2".into());
    let (failed, early) = tokio::join!(service::create(&f.core, &Principal::Person, req), async {
        f.until("accepted switch", || f.pi_log().contains("MODEL:"))
            .await;
        send(&f, id).await
    });
    assert_eq!(failed.unwrap_err().code, ErrorCode::AgentUnavailable);
    assert!(
        matches!(early, Err(PromptError::Busy)),
        "{early:?} {}",
        f.pi_log()
    );
    assert!(!f.pi_log().contains("SENT:"));
    assert!(matches!(send(&f, id).await, Err(PromptError::Busy)));
    // A rejected retry must not clear the hold from a prior uncertain switch.
    let mut wrong = request(&f, Some(id));
    wrong.harness = "agy".into();
    assert!(
        service::create(&f.core, &Principal::Person, wrong)
            .await
            .is_err()
    );
    assert!(matches!(send(&f, id).await, Err(PromptError::Busy)));
    for (model, thinking_level) in [
        (None, None),
        (None, Some(ThinkingLevel::High)),
        (Some("fake/fake-2".into()), None),
    ] {
        let mut partial = request(&f, Some(id));
        partial.model = model;
        partial.thinking_level = thinking_level;
        let error = service::create(&f.core, &Principal::Person, partial)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Busy);
    }
    service::create(&f.core, &Principal::Person, request(&f, Some(id)))
        .await
        .unwrap();
    send(&f, id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn preexisting_queue_waits_and_refused_managed_prompt_can_retry() {
    let f = Fixture::with(Pi::Fake { turn_ms: 0 }).await;
    let gate = f.directory.join("startup-gate");
    std::fs::write(&gate, "hold").unwrap();
    let id = f.new_session().await.id;
    send(&f, id).await.unwrap();
    let prompt = || {
        service::prompt(
            &f.core,
            &Principal::Person,
            service::PromptParams {
                agent_id: id.to_string(),
                request_id: "retry-after-config".into(),
                text: "second turn".into(),
                delivery: None,
            },
        )
    };
    let (created, early) = tokio::join!(
        service::create(&f.core, &Principal::Person, request(&f, Some(id))),
        async {
            f.until("attachment in progress", || f.core.creates.configuring(id))
                .await;
            let early = prompt().await;
            std::fs::remove_file(gate).unwrap();
            early
        }
    );
    created.unwrap();
    f.until("first prompt after bind", || {
        f.pi_log().contains("SENT:first turn")
    })
    .await;
    let log = f.pi_log();
    assert!(
        log.find("MODEL:").unwrap() < log.find("SENT:first turn").unwrap(),
        "{log}"
    );
    assert_eq!(early.unwrap_err().code, ErrorCode::Busy);
    prompt().await.unwrap();
    assert_eq!(f.pi_log().matches("SENT:second turn").count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn rejected_switch_holds_preexisting_queue_until_confirmed_retry() {
    let f = Fixture::with(Pi::Fake { turn_ms: 0 }).await;
    let gate = f.directory.join("startup-gate");
    std::fs::write(&gate, "hold").unwrap();
    let id = f.new_session().await.id;
    send(&f, id).await.unwrap();

    let mut attempt = request(&f, Some(id));
    attempt.model = Some("fake/unknown".into());
    let (failed, ()) = tokio::join!(
        service::create(&f.core, &Principal::Person, attempt),
        async {
            f.until("attachment in progress", || f.core.creates.configuring(id))
                .await;
            std::fs::remove_file(gate).unwrap();
        }
    );
    assert_eq!(failed.unwrap_err().code, ErrorCode::AgentUnavailable);
    service::create(&f.core, &Principal::Person, request(&f, Some(id)))
        .await
        .unwrap();
    f.until("preserved first prompt", || {
        f.pi_log().contains("SENT:first turn")
    })
    .await;
    let log = f.pi_log();
    assert!(
        log.find("MODEL:").unwrap() < log.find("SENT:first turn").unwrap(),
        "{log}"
    );
    assert_eq!(log.matches("SENT:first turn").count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn rejecting_wrong_harness_before_switch_leaves_running_pi_promptable() {
    let f = Fixture::with(Pi::Fake { turn_ms: 0 }).await;
    let id = f.new_session().await.id;
    f.wait_for_pi(id).await;
    let mut wrong = request(&f, Some(id));
    wrong.harness = "agy".into();
    wrong.model = Some("antigravity/gemini-helium".into());
    let error = service::create(&f.core, &Principal::Person, wrong)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::AgentUnavailable);
    assert!(error.message.contains("different harness"), "{error:?}");
    send(&f, id)
        .await
        .expect("preflight rejection must not block healthy Pi");
    assert!(f.pi_log().contains("SENT:first turn"));
    assert!(!f.pi_log().contains("MODEL:"));
}

fn plain(f: &Fixture, target: Option<SessionId>, key: &str) -> service::CreateParams {
    let mut params = request(f, target);
    params.idempotency_key = key.into();
    params.model = None;
    params.thinking_level = None;
    params
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_attachment_replay_cannot_change_target_or_create_instead() {
    let f = Fixture::with(Pi::Fake { turn_ms: 0 }).await;
    let a = f.new_session().await.id;
    let b = f.new_session().await.id;
    let create = |id| service::create(&f.core, &Principal::Person, plain(&f, id, "plain-attach"));
    let first = create(Some(a)).await.unwrap();
    let replay = create(Some(a)).await.unwrap();
    assert_eq!(first["agent"]["id"], replay["agent"]["id"]);
    assert_eq!(replay["created"], false);
    for target in [Some(b), None] {
        assert_eq!(
            create(target).await.unwrap_err().code,
            ErrorCode::IdempotencyConflict
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_creation_replays_but_cannot_become_an_attachment() {
    let f = Fixture::with(Pi::Fake { turn_ms: 0 }).await;
    let create = |id| service::create(&f.core, &Principal::Person, plain(&f, id, "plain-create"));
    let first = create(None).await.unwrap();
    let replay = create(None).await.unwrap();
    assert_eq!(first["agent"]["id"], replay["agent"]["id"]);
    assert_eq!(replay["created"], false);
    let same = SessionId::parse(first["agent"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        create(Some(same)).await.unwrap_err().code,
        ErrorCode::IdempotencyConflict
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn secondary_attachment_key_is_durable_without_overwriting_original_owner_key() {
    let f = Fixture::with(Pi::Fake { turn_ms: 0 }).await;
    let create = |id, key| service::create(&f.core, &Principal::Person, plain(&f, id, key));
    let first = create(None, "original-key").await.unwrap();
    let id = SessionId::parse(first["agent"]["id"].as_str().unwrap()).unwrap();
    create(Some(id), "additional-key").await.unwrap();
    assert_eq!(
        create(Some(id), "additional-key").await.unwrap()["created"],
        false
    );
    assert_eq!(
        create(None, "additional-key").await.unwrap_err().code,
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(
        create(None, "original-key").await.unwrap()["created"],
        false
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_fingerprint_replays_only_for_the_original_session() {
    use axo_managed_agents::{Fingerprint, IdempotencyKey};
    let f = Fixture::with(Pi::Fake { turn_ms: 0 }).await;
    let a = f.new_session().await.id;
    let b = f.new_session().await.id;
    let params = plain(&f, Some(a), "legacy-key");
    let fp = Fingerprint::for_create(
        &params.harness,
        None,
        None,
        None,
        params.workspace.as_deref(),
    );
    let key = IdempotencyKey::parse(params.idempotency_key.clone()).unwrap();
    let other = IdempotencyKey::parse("legacy-new").unwrap();
    f.core
        .store
        .call(move |db| {
            axo_store::record_agent_owner(db, a, &Principal::Person, Some((&key, &fp)))?;
            axo_store::record_agent_owner(db, b, &Principal::Person, Some((&other, &fp)))
        })
        .await
        .unwrap();
    let original = |id| service::create(&f.core, &Principal::Person, plain(&f, id, "legacy-new"));
    let replay = original(None).await.unwrap();
    assert_eq!(replay["created"], false);
    assert_eq!(replay["agent"]["id"], b.to_string());
    assert_eq!(
        original(Some(b)).await.unwrap_err().code,
        ErrorCode::IdempotencyConflict
    );
    let create = |id| service::create(&f.core, &Principal::Person, plain(&f, id, "legacy-key"));
    assert_eq!(
        create(Some(b)).await.unwrap_err().code,
        ErrorCode::IdempotencyConflict
    );
    assert_eq!(create(Some(a)).await.unwrap()["created"], false);
    assert_eq!(
        create(None).await.unwrap_err().code,
        ErrorCode::IdempotencyConflict
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_after_owner_commit_does_not_strand_the_gate() {
    use std::future::poll_fn;
    use std::task::Poll;
    use std::time::Duration;
    let f = Fixture::with(Pi::Fake { turn_ms: 0 }).await;
    let id = f.new_session().await.id;
    f.wait_for_pi(id).await;
    let create = || service::create(&f.core, &Principal::Person, request(&f, Some(id)));
    // Pause the RPC between polls and fence the real writer. Once the key
    // commits, drop the caller without ever letting it observe that commit.
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut rpc = std::pin::pin!(create());
        loop {
            let (release, paused) = std::sync::mpsc::channel();
            let mut fence = std::pin::pin!(f.core.store.call(move |_| {
                paused.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(())
            }));
            poll_fn(|cx| {
                assert!(fence.as_mut().poll(cx).is_pending());
                assert!(rpc.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            release.send(()).unwrap();
            fence.await.unwrap();
            let owner = f
                .core
                .store
                .call(move |db| axo_store::find_agent_owner_by_session(db, id))
                .await
                .unwrap();
            if owner.is_some() {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(create().await.unwrap()["created"], false);
    send(&f, id).await.unwrap();
    assert_eq!(f.pi_log().matches("MODEL:").count(), 1);
    assert!(f.pi_log().contains("SENT:first turn"));
}
