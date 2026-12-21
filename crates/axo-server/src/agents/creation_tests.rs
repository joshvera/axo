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
