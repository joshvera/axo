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

async fn log_session(f: &Fixture, principal: &Principal) -> SessionId {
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
