use super::*;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::time::Instant;

type Sent = UnboundedReceiver<(String, Value)>;

/// Sends to the node "stuck" never finish.
fn service(dir: &std::path::Path) -> (Service, Sent) {
    let cfg = EscrowConfig {
        rooms: vec!["test-room".into()],
        ..EscrowConfig::default()
    };
    let mut service = Service::open(dir.to_path_buf(), cfg).unwrap();
    let (tx, rx) = unbounded_channel();
    service.send_reply = Arc::new(move |_, to, bytes| {
        let tx = tx.clone();
        Box::pin(async move {
            let message: Value = serde_json::from_slice(&bytes).unwrap();
            if to == "stuck" && message["type"] == "escrow_changed" {
                std::future::pending::<()>().await;
            }
            tx.send((to, message)).unwrap();
            Ok(())
        })
    });
    (service, rx)
}

fn send(service: &Arc<Service>, from: &str, msg: Value) {
    let rt = tokio::runtime::Handle::current();
    service.enqueue_request(&rt, "test-room", from, msg);
}

fn get(head: &Head) -> Value {
    json!({"v":1,"type":"escrow_get","id":"get","slot":head.slot})
}

fn put(head: &Head) -> Value {
    json!({"v":1,"type":"escrow_put","id":"put","head":head})
}

fn delete(head: &Head, seed: [u8; 32]) -> Value {
    let request = delete_request(head, seed);
    json!({"v":1,"type":"escrow_delete","id":"delete","slot":request.slot,"seq":request.seq,"head":request.head,"sig":request.sig})
}

fn changed(head: &Head, hash: Option<String>) -> Value {
    json!({"v":1,"type":"escrow_changed","slot":head.slot,"head":hash})
}

/// Everything sent until nothing more happens for a while.
async fn drain(rx: &mut Sent) -> Vec<(String, Value)> {
    let mut all = Vec::new();
    while let Ok(Some(sent)) = tokio::time::timeout(Duration::from_secs(3), rx.recv()).await {
        all.push(sent);
    }
    all
}

fn hints(sent: &[(String, Value)]) -> Vec<(&str, &Value)> {
    sent.iter()
        .filter(|(_, msg)| msg["type"] == "escrow_changed")
        .map(|(to, msg)| (to.as_str(), msg))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn escrow_notify_tells_other_clients_after_put_and_delete_only() {
    let dir = scratch();
    let (mut service, mut rx) = service(&dir);
    let (head, manifest) = fixture(b"checkpoint", 1, None);
    fetch_blocks(&mut service, &head, &manifest, b"checkpoint");
    let service = Arc::new(service);
    send(&service, "reader", get(&head));
    send(&service, "greeter", json!({"v":1,"type":"escrow_hello"}));
    drain(&mut rx).await;

    send(&service, "writer", put(&head));
    let sent = drain(&mut rx).await;
    let hint = changed(&head, Some(head.hash()));
    assert_eq!(hints(&sent), [("reader", &hint)]);

    // A repeat, a conflict and a bad signature change nothing.
    let (other, _) = fixture(b"other", 1, None);
    let mut unsigned = head.clone();
    unsigned.sig = "A".repeat(86);
    for msg in [
        put(&head),
        put(&other),
        put(&unsigned),
        delete(&head, [8; 32]),
    ] {
        send(&service, "writer", msg);
        assert!(hints(&drain(&mut rx).await).is_empty());
    }

    send(&service, "writer", delete(&head, [7; 32]));
    let sent = drain(&mut rx).await;
    assert_eq!(hints(&sent), [("reader", &changed(&head, None))]);
    send(&service, "writer", delete(&head, [7; 32]));
    assert!(hints(&drain(&mut rx).await).is_empty());
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn escrow_notify_stuck_recipient_delays_no_reply() {
    let dir = scratch();
    let (mut service, mut rx) = service(&dir);
    let (head, manifest) = fixture(b"checkpoint", 1, None);
    fetch_blocks(&mut service, &head, &manifest, b"checkpoint");
    let service = Arc::new(service);
    send(&service, "stuck", get(&head));
    drain(&mut rx).await;
    let start = Instant::now();
    send(&service, "writer", put(&head));
    let (to, reply) = rx.recv().await.unwrap();
    assert_eq!(
        (to.as_str(), &reply["type"]),
        ("writer", &json!("escrow_ack"))
    );
    assert_eq!(start.elapsed(), Duration::ZERO);
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn escrow_notify_latency_from_put() {
    let dir = scratch();
    let (mut service, mut rx) = service(&dir);
    let (head, manifest) = fixture(b"checkpoint", 1, None);
    fetch_blocks(&mut service, &head, &manifest, b"checkpoint");
    let service = Arc::new(service);
    send(&service, "reader", get(&head));
    assert_eq!(rx.recv().await.unwrap().1["type"], "escrow_head");
    let start = std::time::Instant::now();
    send(&service, "writer", put(&head));
    while rx.recv().await.unwrap().1["type"] != "escrow_changed" {}
    let elapsed = start.elapsed();
    println!("escrow_notify: PUT request to notification {elapsed:?}");
    assert!(elapsed < Duration::from_secs(2));
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn escrow_notify_coalesces_a_burst_into_first_and_newest() {
    let dir = scratch();
    let (service, mut rx) = service(&dir);
    let service = Arc::new(service);
    let (first, manifest) = fixture(b"one", 1, None);
    let (second, sm) = fixture(b"two", 2, Some(first.hash()));
    let (third, tm) = fixture(b"three", 3, Some(second.hash()));
    service.notifier.attach(&service);
    service.notifier.seen("test-room", &"reader".into());
    accept(&service.repo, &first, b"one", &manifest);
    service.changed("test-room", &first.slot, None);
    let start = Instant::now();
    let (_, hint) = rx.recv().await.unwrap();
    assert_eq!(hint, changed(&first, Some(first.hash())));
    assert_eq!(start.elapsed(), Duration::ZERO);
    accept(&service.repo, &second, b"two", &sm);
    service.changed("test-room", &first.slot, None);
    accept(&service.repo, &third, b"three", &tm);
    service.changed("test-room", &first.slot, None);
    let (_, hint) = rx.recv().await.unwrap();
    assert_eq!(hint, changed(&first, Some(third.hash())));
    assert_eq!(start.elapsed(), Duration::from_millis(500));
    assert!(drain(&mut rx).await.is_empty());
    assert_eq!(service.notifier.sizes("test-room").1, 0);
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn escrow_notify_checks_access_when_sending() {
    let dir = scratch();
    let (service, mut rx) = service(&dir);
    let service = Arc::new(service);
    let allowed = Arc::new(StdMutex::new(true));
    let gate = allowed.clone();
    service.opened.lock().unwrap().insert(
        "vault-room".into(),
        vault::Opened::for_test(Arc::new(move |node: &str| {
            node == "member" && *gate.lock().unwrap()
        })),
    );
    let peer = |node: &str| Sender::from(crate::net::session::AuthenticatedPeer::from(node));
    let slot = "a".repeat(32);
    service.notifier.attach(&service);
    service.notifier.seen("vault-room", &peer("member"));
    service.notifier.seen("vault-room", &peer("stranger"));
    service.changed("vault-room", &slot, None);
    let sent = drain(&mut rx).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "member");

    // Access ends before the next change.
    *allowed.lock().unwrap() = false;
    service.changed("vault-room", &slot, None);
    assert!(drain(&mut rx).await.is_empty());
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn escrow_notify_state_is_bounded_and_expires() {
    let dir = scratch();
    let (service, mut rx) = service(&dir);
    let service = Arc::new(service);
    service.notifier.attach(&service);
    for i in 0..notify::MAX_RECIPIENTS + 10 {
        let node = format!("node-{i}");
        service.notifier.seen("test-room", &node.into());
    }
    assert_eq!(
        service.notifier.sizes("test-room").0,
        notify::MAX_RECIPIENTS
    );
    tokio::time::advance(Duration::from_secs(601)).await;
    for i in 0..notify::MAX_ACTIVE_SLOTS + 10 {
        service.changed("test-room", &format!("{i:032x}"), None);
    }
    assert_eq!(
        service.notifier.sizes("test-room").1,
        notify::MAX_ACTIVE_SLOTS
    );
    assert!(drain(&mut rx).await.is_empty());
    assert_eq!(service.notifier.sizes("test-room"), (0, 0));
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn escrow_notify_frees_idle_rooms_without_further_traffic() {
    let dir = scratch();
    let (service, _rx) = service(&dir);
    let service = Arc::new(service);
    let notifier = &service.notifier;
    notifier.attach(&service);
    for i in 0..50 {
        notifier.seen(&format!("room-{i}"), &"reader".into());
    }
    tokio::time::sleep(Duration::from_secs(500)).await;
    notifier.seen("room-0", &"reader".into());
    assert_eq!(notifier.rooms(), (50, true));
    tokio::time::sleep(Duration::from_secs(170)).await;
    assert_eq!(notifier.rooms(), (1, true), "the room in use is kept");
    assert_eq!(notifier.sizes("room-0").0, 1);
    tokio::time::sleep(Duration::from_secs(500)).await;
    assert_eq!(notifier.rooms(), (0, false), "the task ends too");
    // And it starts again with the next client.
    notifier.seen("room-1", &"reader".into());
    assert_eq!(notifier.rooms(), (1, true));
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}
