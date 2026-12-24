//! Shell commands use the id assigned by the shared pending counter.

use crate::tunnel::auth::{AuthDecision, AuthRequest, PendingAuthorizations};
use crate::tunnel::control_shell::execute_line_with_context;
use crate::tunnel::controller::ForwardController;

#[tokio::test]
async fn pending_lists_auth_requests() {
    let controller = ForwardController::new_inert();
    let pending = PendingAuthorizations::new();
    let request = AuthRequest {
        peer_id: "peer-a".to_string(),
        forward_key: "tcp:80".to_string(),
        target_addr: "127.0.0.1:80".to_string(),
        proto: "tcp".to_string(),
        auth: None,
    };
    let receiver = pending.enqueue_for_test(request).await;

    let id = pending.list().await[0].id;
    let outcome = execute_line_with_context(&controller, None, None, Some(&pending), "pending")
        .await
        .unwrap();

    assert!(outcome.output.contains("id peer target proto addr"));
    assert!(
        outcome
            .output
            .contains(&format!("{id} peer-a tcp:80 tcp 127.0.0.1:80"))
    );
    drop(receiver);
}

#[tokio::test]
async fn approve_resolves_pending_auth_request() {
    let controller = ForwardController::new_inert();
    let pending = PendingAuthorizations::new();
    let receiver = pending
        .enqueue_for_test(AuthRequest {
            peer_id: "peer-a".to_string(),
            forward_key: "tcp:80".to_string(),
            target_addr: "127.0.0.1:80".to_string(),
            proto: "tcp".to_string(),
            auth: None,
        })
        .await;

    let id = pending.list().await[0].id;
    let outcome = execute_line_with_context(
        &controller,
        None,
        None,
        Some(&pending),
        &format!("approve {id}"),
    )
    .await
    .unwrap();

    assert_eq!(outcome.output, format!("approved pending {id}\n"));
    assert_eq!(receiver.await.unwrap(), AuthDecision::Allow);
}

#[tokio::test]
async fn deny_always_resolves_pending_auth_request() {
    let controller = ForwardController::new_inert();
    let pending = PendingAuthorizations::new();
    let receiver = pending
        .enqueue_for_test(AuthRequest {
            peer_id: "peer-a".to_string(),
            forward_key: "tcp:80".to_string(),
            target_addr: "127.0.0.1:80".to_string(),
            proto: "tcp".to_string(),
            auth: None,
        })
        .await;

    let id = pending.list().await[0].id;
    let outcome = execute_line_with_context(
        &controller,
        None,
        None,
        Some(&pending),
        &format!("deny {id} always"),
    )
    .await
    .unwrap();

    assert_eq!(outcome.output, format!("denied pending {id}\n"));
    assert_eq!(receiver.await.unwrap(), AuthDecision::DenyAlways);
}
