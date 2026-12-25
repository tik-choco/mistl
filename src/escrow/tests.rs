use super::protocol::{check_cas, digest};
use super::repository::{validate_blob, validate_manifest};
use super::*;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use mistlib::storage::BlockProvider;
use mistlib_core::storage::cid::{MULTICODEC_DAG_CBOR, MULTICODEC_RAW, compute_cid};
use mistlib_core::storage::{CHUNK_SIZE, FileManifest};
use mistlib_core::types::NodeId;
use provider::EscrowBlockProvider;

#[path = "notify_tests.rs"]
mod notify_tests;
#[path = "portable_tests.rs"]
mod portable_tests;

fn vector() -> Value {
    serde_json::from_str(include_str!("fixtures/vectors.json")).unwrap()
}
fn sign(head: &mut Head, seed: [u8; 32]) {
    let key = SigningKey::from_bytes(&seed);
    head.writer = URL_SAFE_NO_PAD.encode(key.verifying_key().as_bytes());
    head.sig = URL_SAFE_NO_PAD.encode(key.sign(&head.signing_payload()).to_bytes());
}
fn fixture(blob: &[u8], seq: u64, parent: Option<String>) -> (Head, Vec<u8>) {
    let manifest = FileManifest {
        name: "tc-escrow.bin".into(),
        size: blob.len() as u64,
        chunks: blob
            .chunks(CHUNK_SIZE)
            .map(|c| compute_cid(c, MULTICODEC_RAW))
            .collect(),
    };
    let bytes = serde_cbor::to_vec(&manifest).unwrap();
    let mut head: Head = serde_json::from_value(vector()["head_signed"].clone()).unwrap();
    head.seq = seq;
    head.parent = parent;
    head.cid = compute_cid(&bytes, MULTICODEC_DAG_CBOR);
    head.size = blob.len() as u64;
    head.sha256 = digest(blob);
    sign(&mut head, [7; 32]);
    (head, bytes)
}
fn scratch() -> std::path::PathBuf {
    let dir =
        std::env::temp_dir().join(format!("mistl-escrow-test-{:016x}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
fn accept(repo: &Repository, head: &Head, blob: &[u8], bytes: &[u8]) {
    let reservation = repo
        .reserve("test-room", head, None, None)
        .unwrap()
        .unwrap();
    repo.commit("test-room", head, blob, bytes).unwrap();
    drop(reservation);
}

fn accept_owned(repo: &Repository, head: &Head, blob: &[u8], bytes: &[u8], owner: &str) {
    let reservation = repo
        .reserve("test-room", head, Some(owner), None)
        .unwrap()
        .unwrap();
    repo.commit("test-room", head, blob, bytes).unwrap();
    drop(reservation);
}

#[test]
fn escrow_frozen_room_takes_nothing_new_from_anyone_even_after_restart() {
    let dir = scratch();
    let open = || Repository::open(dir.clone(), EscrowConfig::default()).unwrap();
    let repo = open();
    let (one, bytes) = fixture(b"one", 1, None);
    accept(&repo, &one, b"one", &bytes);
    let (two, two_bytes) = fixture(b"two", 2, Some(one.hash()));
    // A write that had started when the room was frozen is not finished.
    let started = repo.reserve("test-room", &two, None, None).unwrap();
    repo.freeze(&["test-room".into(), "never-used".into()])
        .unwrap();
    let late = repo.commit("test-room", &two, b"two", &two_bytes);
    assert_eq!(late.unwrap_err().code, "forbidden");
    drop(started);

    let check = |repo: &Repository| {
        let expected = [(one.slot.clone(), one.hash())].into();
        assert_eq!(repo.frozen_heads("test-room"), Some(expected));
        let put = repo.reserve("test-room", &two, None, None);
        assert_eq!(put.err().unwrap().code, "forbidden");
        let removal = delete_request(&one, [7; 32]);
        for result in [
            repo.delete("test-room", &removal),
            repo.mesh_delete("test-room", &removal),
            repo.learn("test-room", &two, None, None).map(drop),
        ] {
            assert_eq!(result.unwrap_err().code, "forbidden");
        }
        let import = repo.import("test-room", &two, b"two", &two_bytes).unwrap();
        assert_eq!(import, repository::ImportOutcome::Skipped("read_only"));
        assert_eq!(repo.head("test-room", &one.slot).as_ref(), Some(&one));
        // An empty room stays empty; a repeated put of the kept head is fine.
        assert!(repo.learn("never-used", &one, None, None).is_err());
        assert!(
            repo.reserve("test-room", &one, None, None)
                .unwrap()
                .is_none()
        );
    };
    check(&repo);
    // Freezing again does not take a new picture.
    repo.freeze(&["test-room".into()]).unwrap();
    check(&repo);
    drop(repo);
    let repo = open();
    check(&repo);
    assert!(repo.learn("other-room", &two, None, None).is_ok());

    repo.empty_frozen("test-room").unwrap();
    assert!(repo.head("test-room", &one.slot).is_none());
    drop(repo);
    let repo = open();
    assert!(repo.learn("test-room", &one, None, None).is_err());
    drop(repo);
    std::fs::write(dir.join("frozen.json"), b"{broken").unwrap();
    assert!(Repository::open(dir.clone(), EscrowConfig::default()).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn escrow_owner_quota_counts_pending_reservations_and_releases_on_drop() {
    const ALICE: &str = "0123456789abcdef";
    const BOB: &str = "fedcba9876543210";
    let dir = scratch();
    let repo = Repository::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (first, manifest) = fixture(b"blob", 1, None);
    let amount = first.size + repository::manifest_limit(first.size) as u64;
    let mut second = first.clone();
    second.slot = "b".repeat(32);
    sign(&mut second, [7; 32]);
    let pending = repo
        .reserve("test-room", &first, Some(ALICE), Some(amount))
        .unwrap()
        .unwrap();
    assert!(repo.owner_bytes().is_empty());
    assert_eq!(
        repo.reserve("test-room", &second, Some(ALICE), Some(amount))
            .err()
            .unwrap()
            .code,
        "quota"
    );
    let other = repo
        .reserve("test-room", &second, Some(BOB), Some(amount))
        .unwrap()
        .unwrap();
    drop(other);
    drop(pending);
    assert_eq!(
        repo.reserve("test-room", &first, Some(ALICE), Some(amount - 1))
            .err()
            .unwrap()
            .code,
        "quota"
    );
    let pending = repo
        .reserve("test-room", &first, Some(ALICE), Some(amount))
        .unwrap()
        .unwrap();
    repo.commit("test-room", &first, b"blob", &manifest)
        .unwrap();
    drop(pending);
    let stored = first.size + manifest.len() as u64;
    assert_eq!(repo.owner_bytes(), HashMap::from([(ALICE.into(), stored)]));
    assert_eq!(
        repo.reserve("test-room", &second, Some(ALICE), Some(stored + amount - 1))
            .err()
            .unwrap()
            .code,
        "quota"
    );
    // A committed reservation no longer consumes capacity once its guard drops.
    let pending = repo
        .reserve("test-room", &second, Some(ALICE), Some(stored + amount))
        .unwrap()
        .unwrap();
    drop(pending);
    let pending = repo
        .reserve("test-room", &second, Some(BOB), Some(amount))
        .unwrap()
        .unwrap();
    repo.commit("test-room", &second, b"blob", &manifest)
        .unwrap();
    drop(pending);
    assert_eq!(
        repo.owner_bytes(),
        HashMap::from([(ALICE.into(), stored), (BOB.into(), stored)])
    );
    drop(repo);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn escrow_owner_replacement_moves_retained_bytes_prunes_and_reloads() {
    const ALICE: &str = "0123456789abcdef";
    const BOB: &str = "fedcba9876543210";
    let dir = scratch();
    let cfg = EscrowConfig::default();
    let repo = Repository::open(dir.clone(), cfg.clone()).unwrap();
    let (first, first_manifest) = fixture(b"first", 1, None);
    accept_owned(&repo, &first, b"first", &first_manifest, ALICE);
    let first_bytes = first.size + first_manifest.len() as u64;
    let (second, second_manifest) = fixture(b"second", 2, Some(first.hash()));
    let second_bytes = second.size + second_manifest.len() as u64;
    let amount = second.size + repository::manifest_limit(second.size) as u64;
    assert_eq!(
        repo.reserve("test-room", &second, Some(BOB), Some(amount))
            .err()
            .unwrap()
            .code,
        "quota"
    );
    let pending = repo
        .reserve("test-room", &second, Some(BOB), Some(amount + first_bytes))
        .unwrap()
        .unwrap();
    repo.commit("test-room", &second, b"second", &second_manifest)
        .unwrap();
    drop(pending);
    assert_eq!(
        repo.owner_bytes(),
        HashMap::from([(BOB.into(), first_bytes + second_bytes)])
    );
    assert_eq!(repo.total_bytes(), first_bytes + second_bytes);
    let (third, third_manifest) = fixture(b"third", 3, Some(second.hash()));
    accept_owned(&repo, &third, b"third", &third_manifest, BOB);
    let held_bytes = second_bytes + third.size + third_manifest.len() as u64;
    assert_eq!(
        repo.owner_bytes(),
        HashMap::from([(BOB.into(), held_bytes)])
    );
    assert_eq!(repo.total_bytes(), held_bytes);
    assert!(repo.block("test-room", &first.cid).is_none());
    drop(repo);
    let repo = Repository::open(dir.clone(), cfg).unwrap();
    assert_eq!(
        repo.owner_bytes(),
        HashMap::from([(BOB.into(), held_bytes)])
    );
    assert_eq!(repo.total_bytes(), held_bytes);
    repo.delete("test-room", &delete_request(&third, [7; 32]))
        .unwrap();
    assert!(repo.owner_bytes().is_empty());
    assert_eq!(repo.total_bytes(), 0);
    let pending = repo
        .reserve(
            "test-room",
            &first,
            Some(BOB),
            Some(first.size + repository::manifest_limit(first.size) as u64),
        )
        .unwrap()
        .unwrap();
    drop(pending);
    drop(repo);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn escrow_owner_mesh_deletion_and_holding_release_free_bytes() {
    const OWNER: &str = "0123456789abcdef";
    let dir = scratch();
    let repo = Repository::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (head, manifest) = fixture(b"blob", 1, None);
    accept_owned(&repo, &head, b"blob", &manifest, OWNER);
    repo.drop_holding("test-room", &head).unwrap();
    assert!(repo.owner_bytes().is_empty());
    assert_eq!(repo.total_bytes(), 0);
    accept_owned(&repo, &head, b"blob", &manifest, OWNER);
    assert_eq!(repo.owner_bytes()[OWNER], repo.total_bytes());
    repo.mesh_delete("test-room", &delete_request(&head, [7; 32]))
        .unwrap();
    assert!(repo.owner_bytes().is_empty());
    assert_eq!(repo.total_bytes(), 0);
    drop(repo);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn escrow_owner_legacy_record_loads_without_owner_and_counts_globally() {
    const OWNER: &str = "0123456789abcdef";
    let dir = scratch();
    let cfg = EscrowConfig::default();
    let repo = Repository::open(dir.clone(), cfg.clone()).unwrap();
    let (head, manifest) = fixture(b"blob", 1, None);
    accept_owned(&repo, &head, b"blob", &manifest, OWNER);
    let total = repo.total_bytes();
    drop(repo);
    let path = std::fs::read_dir(dir.join("heads"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(record["owner"], OWNER);
    record.as_object_mut().unwrap().remove("owner");
    crate::statefile::write_private(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
    let repo = Repository::open(dir.clone(), cfg).unwrap();
    assert_eq!(repo.total_bytes(), total);
    assert!(repo.owner_bytes().is_empty());
    assert_eq!(repo.head("test-room", &head.slot), Some(head));
    drop(repo);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn escrow_owner_import_and_mesh_successor_are_unattributed() {
    const OWNER: &str = "0123456789abcdef";
    let dir = scratch();
    let repo = Repository::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (first, first_manifest) = fixture(b"first", 1, None);
    accept_owned(&repo, &first, b"first", &first_manifest, OWNER);
    let (second, second_manifest) = fixture(b"second", 2, Some(first.hash()));
    repo.import("test-room", &second, b"second", &second_manifest)
        .unwrap();
    assert!(repo.owner_bytes().is_empty());
    assert_eq!(
        repo.total_bytes(),
        first.size + first_manifest.len() as u64 + second.size + second_manifest.len() as u64
    );
    let (third, third_manifest) = fixture(b"third", 3, Some(second.hash()));
    accept_owned(&repo, &third, b"third", &third_manifest, OWNER);
    let (fourth, fourth_manifest) = fixture(b"fourth", 4, Some(third.hash()));
    repo.learn("test-room", &fourth, None, None).unwrap();
    assert!(repo.owner_bytes().is_empty());
    assert_eq!(repo.total_bytes(), third.size + third_manifest.len() as u64);
    let amount = fourth.size + repository::manifest_limit(fourth.size) as u64;
    assert_eq!(
        repo.reserve("test-room", &fourth, Some(OWNER), Some(amount))
            .err()
            .unwrap()
            .code,
        "quota"
    );
    let pending = repo
        .reserve(
            "test-room",
            &fourth,
            Some(OWNER),
            Some(amount + repo.total_bytes()),
        )
        .unwrap()
        .unwrap();
    repo.commit("test-room", &fourth, b"fourth", &fourth_manifest)
        .unwrap();
    drop(pending);
    assert_eq!(repo.owner_bytes()[OWNER], repo.total_bytes());
    drop(repo);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn escrow_vector_is_byte_exact() {
    use aes_gcm::{
        Aes256Gcm, KeyInit, Nonce,
        aead::{Aead, Payload},
    };
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    let v = vector();
    let mut master = [0; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(
        b"tc-escrow/v1\ntc-linkai\nTest-Room_42",
        b"tc-escrow/v1/salt",
        200000,
        &mut master,
    );
    assert_eq!(hex::encode(master), v["master_hex"]);
    let hkdf = |info: &[u8]| {
        let mut extract = <Hmac<Sha256> as Mac>::new_from_slice(&[0; 32]).unwrap();
        extract.update(&master);
        let prk = extract.finalize().into_bytes();
        let mut expand = <Hmac<Sha256> as Mac>::new_from_slice(&prk).unwrap();
        expand.update(info);
        expand.update(&[1]);
        expand.finalize().into_bytes().to_vec()
    };
    assert_eq!(hex::encode(&hkdf(b"tc-escrow/v1/slot")[..16]), v["slot"]);
    let enc = hkdf(b"tc-escrow/v1/enc");
    assert_eq!(hex::encode(&enc), v["encKey_hex"]);
    let seed = hkdf(b"tc-escrow/v1/write");
    assert_eq!(hex::encode(&seed), v["writeSeed_hex"]);
    let key = SigningKey::from_bytes(&seed.try_into().unwrap());
    assert_eq!(
        URL_SAFE_NO_PAD.encode(key.verifying_key().as_bytes()),
        v["writer_b64u"]
    );
    let iv = hex::decode(v["iv_hex"].as_str().unwrap()).unwrap();
    let mut blob = iv.clone();
    blob.extend(
        Aes256Gcm::new_from_slice(&enc)
            .unwrap()
            .encrypt(
                Nonce::from_slice(&iv),
                Payload {
                    msg: v["plaintext_utf8"].as_str().unwrap().as_bytes(),
                    aad: v["aad_utf8"].as_str().unwrap().as_bytes(),
                },
            )
            .unwrap(),
    );
    assert_eq!(hex::encode(&blob), v["blob_hex"]);
    let head: Head = serde_json::from_value(v["head_signed"].clone()).unwrap();
    assert_eq!(
        head.signing_payload(),
        v["signing_payload_utf8"].as_str().unwrap().as_bytes()
    );
    head.verify().unwrap();
    assert_eq!(
        URL_SAFE_NO_PAD.encode(key.sign(&head.signing_payload()).to_bytes()),
        head.sig
    );
    assert_eq!(head.hash(), v["head_hash_hex"]);
    validate_blob(&head, &blob).unwrap();
}

#[tokio::test]
async fn escrow_cas_tofu_idempotence_and_restart_serve_both_generations() {
    let dir = scratch();
    let cfg = EscrowConfig {
        enabled: true,
        rooms: vec!["test-room".into()],
        ..Default::default()
    };
    let service = Service::open(dir.clone(), cfg.clone()).unwrap();
    let blob = vec![3; CHUNK_SIZE + 17];
    let (first, first_manifest) = fixture(&blob, 9, None);
    accept(&service.repo, &first, &blob, &first_manifest);
    // Idempotence follows the real service PUT path and never pulls the blob again.
    let ack = service
        .put("test-room", "peer", first.clone(), "retry")
        .await
        .unwrap();
    assert_eq!(ack, first.ack("retry"));
    let mut other = first.clone();
    sign(&mut other, [8; 32]);
    assert_eq!(
        service
            .repo
            .reserve("test-room", &other, None, None)
            .err()
            .unwrap()
            .code,
        "writer_mismatch"
    );
    let (mut next, next_manifest) = fixture(b"second", 10, Some(first.hash()));
    next.parent = None;
    sign(&mut next, [7; 32]);
    let error = service
        .repo
        .reserve("test-room", &next, None, None)
        .err()
        .unwrap();
    assert_eq!(error.code, "conflict");
    assert_eq!(*error.head.unwrap(), first);
    next.parent = Some(first.hash());
    next.seq = 11;
    sign(&mut next, [7; 32]);
    assert_eq!(
        service
            .repo
            .reserve("test-room", &next, None, None)
            .err()
            .unwrap()
            .code,
        "conflict"
    );
    next.seq = 10;
    sign(&mut next, [7; 32]);
    accept(&service.repo, &next, b"second", &next_manifest);
    drop(service);
    let restarted = Arc::new(Service::open(dir.clone(), cfg.clone()).unwrap());
    assert_eq!(
        restarted.repo.head("test-room", &first.slot),
        Some(next.clone())
    );
    let provider = EscrowBlockProvider(Arc::downgrade(&restarted));
    let peer = NodeId("browser".into());
    restarted.register_block_provider();
    for (head, manifest, data) in [
        (&first, &first_manifest, blob.as_slice()),
        (&next, &next_manifest, b"second".as_slice()),
    ] {
        assert_eq!(
            provider
                .get_block("test-room", &peer, &head.cid)
                .await
                .unwrap(),
            *manifest
        );
        assert!(
            provider
                .get_block("other-room", &peer, &head.cid)
                .await
                .is_none()
        );
        let m: FileManifest = serde_cbor::from_slice(manifest).unwrap();
        for (cid, chunk) in m.chunks.iter().zip(data.chunks(CHUNK_SIZE)) {
            assert_eq!(
                provider.get_block("test-room", &peer, cid).await.unwrap(),
                chunk
            );
        }
    }
    assert_eq!(
        restarted
            .request(
                "test-room",
                "peer",
                json!({"v":1,"type":"escrow_get","id":"get","slot":next.slot})
            )
            .await
            .unwrap()["head"],
        json!(next)
    );
    let (third, third_manifest) = fixture(b"third", 11, Some(next.hash()));
    accept(&restarted.repo, &third, b"third", &third_manifest);
    assert!(restarted.repo.block("test-room", &first.cid).is_none());
    assert!(restarted.repo.block("test-room", &next.cid).is_some());
    drop(restarted);
    let restarted = Service::open(dir.clone(), cfg).unwrap();
    assert_eq!(restarted.repo.head("test-room", &first.slot), Some(third));
    drop(restarted);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn escrow_rejects_bad_signatures_size_hash_manifest_and_quota() {
    let dir = scratch();
    let repo = Repository::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (head, bytes) = fixture(b"blob", 1, None);
    let mut bad = head.clone();
    bad.at += 1;
    assert_eq!(
        repo.reserve("test-room", &bad, None, None)
            .err()
            .unwrap()
            .code,
        "bad_sig"
    );
    bad.sig = "!".repeat(86);
    assert_eq!(bad.verify().unwrap_err().code, "bad_sig");
    assert_eq!(
        validate_blob(&head, b"short").unwrap_err().code,
        "hash_mismatch"
    );
    assert_eq!(
        validate_blob(&head, b"xxxx").unwrap_err().code,
        "hash_mismatch"
    );
    assert_eq!(
        validate_manifest(&head, b"wrong manifest")
            .unwrap_err()
            .code,
        "hash_mismatch"
    );
    bad = head.clone();
    bad.size = 32 * 1024 * 1024 + 1;
    sign(&mut bad, [7; 32]);
    assert_eq!(
        repo.reserve("test-room", &bad, None, None)
            .err()
            .unwrap()
            .code,
        "too_large"
    );
    bad = head.clone();
    bad.parent = Some("a".repeat(64));
    sign(&mut bad, [7; 32]);
    assert_eq!(check_cas(&bad, None).unwrap_err().code, "conflict");
    let reservation = repo
        .reserve("test-room", &head, None, None)
        .unwrap()
        .unwrap();
    assert_eq!(
        repo.commit("test-room", &head, b"xxxx", &bytes)
            .unwrap_err()
            .code,
        "hash_mismatch"
    );
    assert!(repo.head("test-room", &head.slot).is_none());
    drop(reservation);
    let low = Repository::open(
        dir.clone(),
        EscrowConfig {
            max_total_bytes: 1,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        low.reserve("test-room", &head, None, None)
            .err()
            .unwrap()
            .code,
        "quota"
    );
    let one = Repository::open(
        dir.clone(),
        EscrowConfig {
            max_slots_per_room: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let reservation = one
        .reserve("test-room", &head, None, None)
        .unwrap()
        .unwrap();
    let mut second = head.clone();
    second.slot = "b".repeat(32);
    sign(&mut second, [7; 32]);
    assert_eq!(
        one.reserve("test-room", &second, None, None)
            .err()
            .unwrap()
            .code,
        "quota"
    );
    drop(reservation);
    drop(one);
    drop(low);
    drop(repo);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn escrow_config_validates_and_schedules_auto_restart() {
    let cfg = crate::config::Config::default();
    assert!(!cfg.escrow.enabled);
    assert_eq!(cfg.escrow.max_blob_bytes, 32 * 1024 * 1024);
    let cfg = crate::config::set_by_path(&cfg, "escrow.rooms", json!(["app/room:1"])).unwrap();
    assert_eq!(cfg.escrow.rooms, vec!["app/room:1"]);
    for path in [
        "escrow.enabled",
        "escrow.rooms",
        "escrow.max_blob_bytes",
        "escrow.max_total_bytes",
        "escrow.max_slots_per_room",
    ] {
        assert_eq!(crate::config::applies_when(path), "auto restart");
    }
    for value in [json!([""]), json!(["bad room"]), json!(["a", "a"])] {
        assert!(crate::config::set_by_path(&cfg, "escrow.rooms", value).is_err());
    }
    assert!(crate::config::set_by_path(&cfg, "escrow.max_blob_bytes", json!(0)).is_err());
    assert!(crate::config::set_by_path(&cfg, "escrow.max_slots_per_room", json!(0)).is_err());
}

#[test]
fn escrow_cli_commands_parse() {
    use crate::cli::{Cli, Command, EscrowAction, EscrowRoomsAction};
    use clap::Parser;
    assert!(matches!(
        Cli::try_parse_from(["mistl", "escrow", "status"])
            .unwrap()
            .command,
        Some(Command::Escrow {
            action: EscrowAction::Status
        })
    ));
    assert!(matches!(
        Cli::try_parse_from(["mistl", "escrow", "rooms", "list"])
            .unwrap()
            .command,
        Some(Command::Escrow {
            action: EscrowAction::Rooms {
                action: EscrowRoomsAction::List
            }
        })
    ));
    assert!(
        matches!(Cli::try_parse_from(["mistl","escrow","rooms","add","app/room"]).unwrap().command,
        Some(Command::Escrow { action: EscrowAction::Rooms { action: EscrowRoomsAction::Add { room } } }) if room == "app/room")
    );
    assert!(
        matches!(Cli::try_parse_from(["mistl","escrow","rooms","remove","app/room"]).unwrap().command,
        Some(Command::Escrow { action: EscrowAction::Rooms { action: EscrowRoomsAction::Remove { room } } }) if room == "app/room")
    );
}

#[tokio::test]
async fn escrow_get_shape_unknown_fields_and_busy_are_bounded() {
    let dir = scratch();
    let service = Service::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (head, _) = fixture(b"blob", 1, None);
    let reply = service
        .request(
            "test-room",
            "peer",
            json!({"v":1,"type":"escrow_get","slot":head.slot,"id":"get","future":true}),
        )
        .await
        .unwrap();
    assert!(reply["head"].is_null());
    assert_eq!(reply["type"], "escrow_head");
    for msg in [
        json!({"v":1,"type":"escrow_get","slot":"invalid","id":"get"}),
        json!({"v":1,"type":"escrow_put","head":{},"id":"get"}),
        json!({"v":1,"type":"escrow_get","slot":head.slot,"id":"a".repeat(65)}),
    ] {
        assert_eq!(
            service.request("test-room", "peer", msg).await.unwrap()["code"],
            "bad_request"
        );
    }
    assert!(
        service
            .request("test-room", "peer", json!({"v":1,"type":"future_type"}))
            .await
            .is_none()
    );
    assert!(
        service
            .request("test-room", "peer", json!({"v":2,"type":"escrow_hello"}))
            .await
            .is_none()
    );
    let mut future = serde_json::to_value(&head).unwrap();
    future["future"] = json!(true);
    let known: Head = serde_json::from_value(future).unwrap();
    known.verify().unwrap();
    assert_eq!(known.hash(), head.hash());
    service
        .pulling
        .lock()
        .unwrap()
        .extend(["p1", "p2", "p3", "p4"].map(String::from));
    assert_eq!(
        service
            .put("test-room", "p5", head, "put")
            .await
            .unwrap_err()
            .code,
        "busy"
    );
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn escrow_failed_publication_preserves_state_and_restart_cleans_orphans() {
    let dir = scratch();
    let (head, manifest) = fixture(b"checkpoint", 1, None);
    let repo = Repository::open(dir.clone(), EscrowConfig::default()).unwrap();
    let reservation = repo
        .reserve("test-room", &head, None, None)
        .unwrap()
        .unwrap();
    let key = digest(format!("test-room\n{}", head.slot).as_bytes());
    let blocker = dir.join("heads").join(format!("{key}.json"));
    std::fs::create_dir(&blocker).unwrap();
    assert_eq!(
        repo.commit("test-room", &head, b"checkpoint", &manifest)
            .unwrap_err()
            .code,
        "fetch_failed"
    );
    assert!(repo.head("test-room", &head.slot).is_none());
    assert_eq!(
        repo.reserve("test-room", &head, None, None)
            .err()
            .unwrap()
            .code,
        "quota"
    );
    drop(reservation);
    drop(repo);
    std::fs::remove_dir(blocker).unwrap();
    let restarted = Repository::open(dir.clone(), EscrowConfig::default()).unwrap();
    assert_eq!(std::fs::read_dir(dir.join("blobs")).unwrap().count(), 0);
    accept(&restarted, &head, b"checkpoint", &manifest);
    drop(restarted);
    // Signed metadata must not silently reset TOFU when durable bytes are corrupt.
    let generation = std::fs::read_dir(dir.join("blobs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::write(generation.join("blob.bin"), b"corrupted").unwrap();
    assert!(Repository::open(dir.clone(), EscrowConfig::default()).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn accepted_head_retry_must_ack_when_pull_capacity_is_full() {
    let dir = scratch();
    let service = Service::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (head, manifest) = fixture(b"checkpoint", 1, None);
    accept(&service.repo, &head, b"checkpoint", &manifest);
    service
        .pulling
        .lock()
        .unwrap()
        .extend(["p1", "p2", "p3", "p4"].map(String::from));
    let reply = service
        .put("test-room", "original-peer", head.clone(), "retry")
        .await;
    assert_eq!(reply.unwrap(), head.ack("retry"));
    // The per-peer limit must not reject an identical head either.
    assert_eq!(
        service
            .put("test-room", "p1", head.clone(), "retry")
            .await
            .unwrap(),
        head.ack("retry")
    );
    assert_eq!(service.pulling.lock().unwrap().len(), 4);
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn escrow_cheap_put_rejections_precede_pull_admission() {
    let dir = scratch();
    let service = Service::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (head, manifest) = fixture(b"checkpoint", 1, None);
    accept(&service.repo, &head, b"checkpoint", &manifest);
    service
        .pulling
        .lock()
        .unwrap()
        .extend(["p1", "p2", "p3", "p4"].map(String::from));
    let mut conflict = head.clone();
    conflict.seq += 1;
    sign(&mut conflict, [7; 32]);
    let mut wrong_writer = head.clone();
    sign(&mut wrong_writer, [8; 32]);
    let mut bad_sig = head.clone();
    bad_sig.at += 1;
    for (candidate, code) in [
        (conflict, "conflict"),
        (wrong_writer, "writer_mismatch"),
        (bad_sig, "bad_sig"),
    ] {
        let error = service
            .put("test-room", "p1", candidate, "reject")
            .await
            .unwrap_err();
        assert_eq!(error.code, code);
        if code == "conflict" {
            assert_eq!(*error.head.unwrap(), head);
        }
    }
    // A valid next head still requires capacity, and a failed admission releases its reservation.
    let (next, _) = fixture(b"next", 2, Some(head.hash()));
    assert_eq!(
        service
            .put("test-room", "p5", next.clone(), "busy")
            .await
            .unwrap_err()
            .code,
        "busy"
    );
    let reservation = service
        .repo
        .reserve("test-room", &next, None, None)
        .unwrap()
        .unwrap();
    drop(reservation);
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn escrow_provider_enforces_configuration_and_room_cid_membership() {
    let dir = scratch();
    let cfg = EscrowConfig {
        rooms: vec!["test-room".into(), "empty-room".into()],
        ..Default::default()
    };
    let service = Arc::new(Service::open(dir.clone(), cfg).unwrap());
    let (head, manifest) = fixture(b"checkpoint", 1, None);
    accept(&service.repo, &head, b"checkpoint", &manifest);
    let reservation = service
        .repo
        .reserve("unconfigured", &head, None, None)
        .unwrap()
        .unwrap();
    service
        .repo
        .commit("unconfigured", &head, b"checkpoint", &manifest)
        .unwrap();
    drop(reservation);
    let provider = EscrowBlockProvider(Arc::downgrade(&service));
    let peer = NodeId("browser".into());
    assert!(provider.has_block("test-room", &peer, &head.cid).await);
    for room in ["unconfigured", "empty-room", "unknown-room"] {
        assert!(provider.get_block(room, &peer, &head.cid).await.is_none());
        assert!(!provider.has_block(room, &peer, &head.cid).await);
    }
    assert!(
        provider
            .get_block("test-room", &peer, "missing")
            .await
            .is_none()
    );
    service.register_block_provider();
    service.register_block_provider();
    assert!(service.block_provider.lock().unwrap().is_some());
    let weak = Arc::downgrade(&service);
    drop(service);
    assert!(
        weak.upgrade().is_none(),
        "registration must not keep the service alive"
    );
    assert!(
        provider
            .get_block("test-room", &peer, &head.cid)
            .await
            .is_none()
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn escrow_provider_concurrently_returns_twelve_distinct_blocks() {
    let dir = scratch();
    let service = Arc::new(
        Service::open(
            dir.clone(),
            EscrowConfig {
                rooms: vec!["test-room".into()],
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let mut expected = Vec::new();
    for i in 0..12 {
        let blob = vec![i as u8; 1024];
        let (mut head, manifest) = fixture(&blob, 1, None);
        head.slot = format!("{i:032x}");
        sign(&mut head, [7; 32]);
        accept(&service.repo, &head, &blob, &manifest);
        expected.push((head.cid, manifest));
    }
    let provider = Arc::new(EscrowBlockProvider(Arc::downgrade(&service)));
    let lookups: Vec<_> = expected
        .into_iter()
        .map(|(cid, manifest)| {
            let provider = provider.clone();
            tokio::spawn(async move {
                assert_eq!(
                    provider
                        .get_block("test-room", &NodeId("browser".into()), &cid)
                        .await
                        .unwrap(),
                    manifest
                );
            })
        })
        .collect();
    for lookup in lookups {
        lookup.await.unwrap();
    }
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

// Substitute only the public fetch API boundary, keeping the real PUT validation,
// admission, quota reservation and durable commit path under test.
fn fetch_blocks(service: &mut Service, head: &Head, manifest: &[u8], blob: &[u8]) {
    let mut blocks: HashMap<_, _> = blob
        .chunks(CHUNK_SIZE)
        .map(|chunk| (compute_cid(chunk, MULTICODEC_RAW), chunk.to_vec()))
        .collect();
    blocks.insert(head.cid.clone(), manifest.to_vec());
    service.transfers.fetch = Arc::new(move |_, cid, _| {
        let data = blocks.get(&cid).cloned();
        Box::pin(
            async move { data.ok_or_else(|| mistlib::MistError::Network("missing block".into())) },
        )
    });
}

#[tokio::test]
async fn escrow_put_fetches_only_sender_in_room_with_manifest_and_chunk_caps() {
    let dir = scratch();
    let mut service = Service::open(dir.clone(), EscrowConfig::default()).unwrap();
    let blob: Vec<_> = (0..CHUNK_SIZE + 17).map(|n| (n % 251) as u8).collect();
    let (head, manifest) = fixture(&blob, 1, None);
    fetch_blocks(&mut service, &head, &manifest, &blob);
    let fetch = service.transfers.fetch.clone();
    let calls = Arc::new(StdMutex::new(Vec::new()));
    service.transfers.fetch = Arc::new({
        let calls = calls.clone();
        move |room, cid, opts| {
            assert_eq!(room, "test-room");
            assert_eq!(opts.peer, Some(NodeId("put-sender".into())));
            assert_eq!(opts.timeout, Duration::from_secs(30));
            calls.lock().unwrap().push((cid.clone(), opts.max_bytes));
            fetch(room, cid, opts)
        }
    });
    assert_eq!(
        service
            .put("test-room", "put-sender", head.clone(), "put")
            .await
            .unwrap(),
        head.ack("put")
    );
    let chunks: FileManifest = serde_cbor::from_slice(&manifest).unwrap();
    assert_eq!(
        service.repo.owner_bytes(),
        HashMap::from([(
            "unverified:put-sender".into(),
            head.size + manifest.len() as u64
        )])
    );
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            (head.cid.clone(), repository::manifest_limit(head.size)),
            (chunks.chunks[0].clone(), CHUNK_SIZE),
            (chunks.chunks[1].clone(), 17),
        ]
    );
    assert_eq!(
        service.repo.block("test-room", &head.cid).unwrap(),
        manifest
    );
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn escrow_put_real_fetch_api_without_room_session_is_fetch_failure() {
    let dir = scratch();
    let service = Service::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (head, _) = fixture(b"checkpoint", 1, None);
    assert_eq!(
        service
            .put(
                "no-active-escrow-test-session",
                "sender",
                head.clone(),
                "put"
            )
            .await
            .unwrap_err()
            .code,
        "fetch_failed"
    );
    assert!(
        service
            .repo
            .head("no-active-escrow-test-session", &head.slot)
            .is_none()
    );
    assert!(service.pulling.lock().unwrap().is_empty());
    let mut bad_cid = head.clone();
    // This passes the existing filename-safe CID shape check but has an invalid
    // CID envelope. The real API rejects it before session lookup.
    bad_cid.cid = "babc".into();
    sign(&mut bad_cid, [7; 32]);
    assert_eq!(
        service
            .put("no-active-escrow-test-session", "sender", bad_cid, "put")
            .await
            .unwrap_err()
            .code,
        "hash_mismatch"
    );
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn escrow_put_fetch_api_errors_preserve_classification_and_release_reservations() {
    let dir = scratch();
    let mut service = Service::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (head, manifest) = fixture(b"checkpoint", 1, None);
    for (message, code) in [
        ("Block CID/hash mismatch", "hash_mismatch"),
        (
            "Block exceeds receive byte limit (observed 100 bytes)",
            "hash_mismatch",
        ),
        ("Block fetch timeout", "fetch_failed"),
        ("Block fetch room session closed", "fetch_failed"),
        ("Block fetch registration closed", "fetch_failed"),
        ("send failed", "fetch_failed"),
    ] {
        service.transfers.fetch = Arc::new(move |_, _, _| {
            Box::pin(async move { Err(mistlib::MistError::Network(message.into())) })
        });
        assert_eq!(
            service
                .put("test-room", "sender", head.clone(), "put")
                .await
                .unwrap_err()
                .code,
            code
        );
        assert!(service.repo.head("test-room", &head.slot).is_none());
        assert!(service.pulling.lock().unwrap().is_empty());
    }
    fetch_blocks(&mut service, &head, &manifest, b"checkpoint");
    assert_eq!(
        service
            .put("test-room", "sender", head.clone(), "retry")
            .await
            .unwrap(),
        head.ack("retry")
    );
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn escrow_put_validates_fetched_manifest_chunks_lengths_and_blob_hash() {
    let dir = scratch();
    let mut service = Service::open(dir.clone(), EscrowConfig::default()).unwrap();
    let blob = b"checkpoint";
    let (head, manifest) = fixture(blob, 1, None);
    // These successful API returns exercise escrow's own validation as well as
    // the CID and byte limits normally enforced by mistlib before returning.
    for (mut bad_head, bad_manifest, bad_chunk, code) in [
        (
            head.clone(),
            vec![0; repository::manifest_limit(head.size) + 1],
            blob.to_vec(),
            "hash_mismatch",
        ),
        (
            head.clone(),
            b"wrong manifest".to_vec(),
            blob.to_vec(),
            "hash_mismatch",
        ),
        (
            head.clone(),
            manifest.clone(),
            b"short".to_vec(),
            "hash_mismatch",
        ),
        (
            head.clone(),
            manifest.clone(),
            vec![0; blob.len()],
            "hash_mismatch",
        ),
        (
            head.clone(),
            manifest.clone(),
            vec![0; blob.len() + 1],
            "hash_mismatch",
        ),
    ] {
        sign(&mut bad_head, [7; 32]);
        let root = bad_head.cid.clone();
        service.transfers.fetch = Arc::new(move |_, cid, _| {
            let bytes = if cid == root {
                bad_manifest.clone()
            } else {
                bad_chunk.clone()
            };
            Box::pin(async move { Ok(bytes) })
        });
        assert_eq!(
            service
                .put("test-room", "sender", bad_head, "put")
                .await
                .unwrap_err()
                .code,
            code
        );
        assert!(service.repo.head("test-room", &head.slot).is_none());
    }
    for (bytes, code) in [
        (vec![0xff], "fetch_failed"),
        (
            serde_cbor::to_vec(&FileManifest {
                name: "wrong-name".into(),
                size: head.size,
                chunks: vec![compute_cid(blob, MULTICODEC_RAW)],
            })
            .unwrap(),
            "hash_mismatch",
        ),
    ] {
        let mut bad_head = head.clone();
        bad_head.cid = compute_cid(&bytes, MULTICODEC_DAG_CBOR);
        sign(&mut bad_head, [7; 32]);
        fetch_blocks(&mut service, &bad_head, &bytes, blob);
        assert_eq!(
            service
                .put("test-room", "sender", bad_head, "put")
                .await
                .unwrap_err()
                .code,
            code
        );
    }
    let mut bad_hash = head.clone();
    bad_hash.sha256 = "00".repeat(32);
    sign(&mut bad_hash, [7; 32]);
    fetch_blocks(&mut service, &bad_hash, &manifest, blob);
    assert_eq!(
        service
            .put("test-room", "sender", bad_hash, "put")
            .await
            .unwrap_err()
            .code,
        "hash_mismatch"
    );
    fetch_blocks(&mut service, &head, &manifest, blob);
    assert!(
        service
            .put("test-room", "sender", head, "retry")
            .await
            .is_ok()
    );
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn escrow_put_timeout_bounds_whole_pull_across_multiple_blocks() {
    let dir = scratch();
    let mut service = Service::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (head, manifest) = fixture(b"checkpoint", 1, None);
    fetch_blocks(&mut service, &head, &manifest, b"checkpoint");
    let fetch = service.transfers.fetch.clone();
    service.transfers.fetch = Arc::new(move |room, cid, opts| {
        let result = fetch(room, cid, opts);
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(16)).await;
            result.await
        })
    });
    let started = tokio::time::Instant::now();
    assert_eq!(
        service
            .put("test-room", "sender", head.clone(), "put")
            .await
            .unwrap_err()
            .code,
        "fetch_failed"
    );
    assert_eq!(started.elapsed(), Duration::from_secs(30));
    assert!(service.repo.head("test-room", &head.slot).is_none());
    fetch_blocks(&mut service, &head, &manifest, b"checkpoint");
    assert!(
        service
            .put("test-room", "sender", head, "retry")
            .await
            .is_ok()
    );
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn escrow_restart_removes_head_and_retained_generation_temp_files() {
    let dir = scratch();
    let repo = Repository::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (first, manifest) = fixture(b"first", 1, None);
    accept(&repo, &first, b"first", &manifest);
    let (second, second_manifest) = fixture(b"second", 2, Some(first.hash()));
    accept(&repo, &second, b"second", &second_manifest);
    drop(repo);
    let key = digest(format!("test-room\n{}", first.slot).as_bytes());
    let head_temp = dir
        .join("heads")
        .join(format!("{key}.0123456789abcdef.tmp"));
    std::fs::write(&head_temp, b"torn head").unwrap();
    let mut temps = vec![head_temp];
    for entry in std::fs::read_dir(dir.join("blobs")).unwrap() {
        let generation = entry.unwrap().path();
        for stem in ["blob", "manifest"] {
            let path = generation.join(format!("{stem}.0123456789abcdef.tmp"));
            std::fs::write(&path, b"torn bytes").unwrap();
            temps.push(path);
        }
        std::fs::write(generation.join("unrelated.tmp"), b"keep").unwrap();
    }
    let orphan = dir.join("blobs").join("a".repeat(64));
    std::fs::create_dir(&orphan).unwrap();
    std::fs::write(orphan.join("blob.0123456789abcdef.tmp"), b"torn orphan").unwrap();
    let unknown = dir.join("heads").join("unrelated.0123456789abcdef.tmp");
    std::fs::write(&unknown, b"keep").unwrap();
    let restarted = Repository::open(dir.clone(), EscrowConfig::default()).unwrap();
    assert!(temps.iter().all(|path| !path.exists()));
    assert!(!orphan.exists());
    assert!(unknown.exists());
    assert_eq!(
        restarted.head("test-room", &first.slot),
        Some(second.clone())
    );
    assert_eq!(restarted.block("test-room", &first.cid).unwrap(), manifest);
    assert_eq!(
        restarted.block("test-room", &second.cid).unwrap(),
        second_manifest
    );
    drop(restarted);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn inflight_commit_must_stop_after_durable_write_failure() {
    let dir = scratch();
    let repo = Repository::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (a, am) = fixture(b"a", 1, None);
    let (mut b, bm) = fixture(b"b", 1, None);
    b.slot = "b".repeat(32);
    sign(&mut b, [7; 32]);
    let ra = repo.reserve("test-room", &a, None, None).unwrap().unwrap();
    let rb = repo.reserve("test-room", &b, None, None).unwrap().unwrap();
    let k = digest(format!("test-room\n{}", a.slot).as_bytes());
    let blocker = dir.join("heads").join(format!("{k}.json"));
    std::fs::create_dir(&blocker).unwrap();
    assert!(repo.commit("test-room", &a, b"a", &am).is_err());
    std::fs::remove_dir(&blocker).unwrap();
    let result = repo.commit("test-room", &b, b"b", &bm);
    drop(rb);
    drop(ra);
    drop(repo);
    std::fs::remove_dir_all(dir).unwrap();
    assert!(
        result.is_err(),
        "a reserved PUT committed after writes were disabled"
    );
}

#[test]
fn escrow_failed_sync_after_publish_preserves_disk_generations_until_restart() {
    let dir = scratch();
    let repo = Repository::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (first, fm) = fixture(b"first", 1, None);
    accept(&repo, &first, b"first", &fm);
    let (next, nm) = fixture(b"next", 2, Some(first.hash()));
    let (mut other, om) = fixture(b"other", 1, None);
    other.slot = "b".repeat(32);
    sign(&mut other, [7; 32]);
    let rn = repo
        .reserve("test-room", &next, None, None)
        .unwrap()
        .unwrap();
    let ro = repo
        .reserve("test-room", &other, None, None)
        .unwrap()
        .unwrap();
    repo.inject_post_publish_failure();
    assert_eq!(
        repo.commit("test-room", &next, b"next", &nm)
            .unwrap_err()
            .code,
        "fetch_failed"
    );
    // The disk head was replaced, but the in-memory index still names the old head.
    assert_eq!(repo.head("test-room", &first.slot), Some(first.clone()));
    let k = digest(format!("test-room\n{}", next.slot).as_bytes());
    let disk: Value = serde_json::from_slice(
        &std::fs::read(dir.join("heads").join(format!("{k}.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(disk["current"], json!(next));
    let generations = || {
        std::fs::read_dir(dir.join("blobs"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect::<std::collections::HashSet<_>>()
    };
    let retained = generations();
    assert_eq!(retained.len(), 2);
    assert_eq!(
        repo.commit("test-room", &other, b"other", &om)
            .unwrap_err()
            .code,
        "quota"
    );
    assert_eq!(
        generations(),
        retained,
        "stale memory must never drive generation deletion"
    );
    drop(ro);
    drop(rn);
    drop(repo);
    let restarted = Repository::open(dir.clone(), EscrowConfig::default()).unwrap();
    assert_eq!(restarted.head("test-room", &first.slot), Some(next.clone()));
    assert_eq!(restarted.block("test-room", &next.cid).unwrap(), nm);
    assert_eq!(restarted.block("test-room", &first.cid).unwrap(), fm);
    accept(&restarted, &other, b"other", &om);
    drop(restarted);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn escrow_previous_head_retry_acks_without_rolling_back_current() {
    let dir = scratch();
    let service = Service::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (first, fm) = fixture(b"first", 1, None);
    accept(&service.repo, &first, b"first", &fm);
    let (next, nm) = fixture(b"next", 2, Some(first.hash()));
    accept(&service.repo, &next, b"next", &nm);
    service
        .pulling
        .lock()
        .unwrap()
        .extend(["p1", "p2", "p3", "p4"].map(String::from));
    assert_eq!(
        service
            .put("test-room", "p1", first.clone(), "retry-backup")
            .await
            .unwrap(),
        first.ack("retry-backup")
    );
    assert_eq!(
        service.repo.head("test-room", &first.slot),
        Some(next.clone())
    );
    let (third, tm) = fixture(b"third", 3, Some(next.hash()));
    accept(&service.repo, &third, b"third", &tm);
    assert_eq!(
        service
            .put("test-room", "p1", first, "too-old")
            .await
            .unwrap_err()
            .code,
        "conflict"
    );
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn escrow_json_admission_bounds_waiters_across_rooms_and_reclaims_capacity() {
    use admission::{MAX_PEER_REQUESTS, MAX_PUT_REQUESTS, MAX_REPLY_REQUESTS};
    let admission = Arc::new(Admission::default());
    let mut puts = Vec::new();
    for _ in 0..MAX_PEER_REQUESTS {
        puts.push(admission.acquire("attacker", Class::Put).unwrap());
    }
    assert!(admission.acquire("attacker", Class::Put).is_none());
    for i in puts.len()..MAX_PUT_REQUESTS {
        puts.push(admission.acquire(&format!("peer-{i}"), Class::Put).unwrap());
    }
    assert!(admission.acquire("another", Class::Put).is_none());
    // Every PUT permit may be parked on a lock without using the reply reserve.
    let replies: Vec<_> = (0..MAX_REPLY_REQUESTS)
        .map(|i| {
            admission
                .acquire(&format!("reader-{i}"), Class::Reply)
                .unwrap()
        })
        .collect();
    assert!(admission.acquire("over-reply-cap", Class::Reply).is_none());
    drop(replies);
    drop(puts);
    let recovered: Vec<_> = (0..MAX_PUT_REQUESTS)
        .map(|i| admission.acquire(&format!("new-{i}"), Class::Put).unwrap())
        .collect();
    drop(recovered);
    assert!(admission.acquire("attacker", Class::Put).is_some());
}

#[tokio::test(start_paused = true)]
async fn escrow_slot_wait_flood_keeps_get_hello_and_retry_responsive() {
    let dir = scratch();
    let mut service = Service::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (saved, sm) = fixture(b"saved", 1, None);
    accept(&service.repo, &saved, b"saved", &sm);
    let (mut blocked, _) = fixture(b"not supplied", 1, None);
    for i in 0u64.. {
        blocked.slot = format!("{i:032x}");
        if sha2_byte("test-room", &blocked.slot) != sha2_byte("test-room", &saved.slot) {
            break;
        }
    }
    sign(&mut blocked, [7; 32]);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    service.send_reply = Arc::new(move |room, from, bytes| {
        let tx = tx.clone();
        Box::pin(async move {
            tx.send((room, from, serde_json::from_slice::<Value>(&bytes).unwrap()))
                .unwrap();
            Ok(())
        })
    });
    let service = Arc::new(service);
    let rt = tokio::runtime::Handle::current();
    let slot = service.slots[usize::from(sha2_byte("test-room", &blocked.slot))]
        .lock()
        .await;
    for i in 0..32 {
        service.enqueue_request(
            &rt,
            "test-room",
            "attacker",
            json!({"v":1,"type":"escrow_put","id":format!("blocked-{i}"),"head":blocked}),
        );
    }
    assert!(
        service
            .requests
            .acquire("unverified:attacker", Class::Put)
            .is_none()
    );
    // The transport peer limit applies even if the next request uses another room.
    service.enqueue_request(
        &rt,
        "other-room",
        "attacker",
        json!({"v":1,"type":"escrow_put","id":"other-room","head":blocked}),
    );
    service.enqueue_request(
        &rt,
        "test-room",
        "reader",
        json!({"v":1,"type":"escrow_get","id":"read","slot":saved.slot}),
    );
    service.enqueue_request(
        &rt,
        "test-room",
        "joiner",
        json!({"v":1,"type":"escrow_hello"}),
    );
    service.enqueue_request(
        &rt,
        "test-room",
        "retry-peer",
        json!({"v":1,"type":"escrow_put","id":"retry","head":saved}),
    );
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    let mut replies = Vec::new();
    while let Ok(reply) = rx.try_recv() {
        replies.push(reply);
    }
    assert!(
        replies
            .iter()
            .any(|(_, peer, msg)| peer == "reader" && msg["head"] == json!(saved))
    );
    assert!(
        replies
            .iter()
            .any(|(_, peer, msg)| peer == "joiner" && msg["type"] == "escrow_provider")
    );
    assert!(
        replies
            .iter()
            .any(|(_, peer, msg)| peer == "retry-peer" && *msg == saved.ack("retry"))
    );
    // Fill every remaining PUT permit; GET and HELLO still use their own reserve.
    let held: Vec<_> = (2..admission::MAX_PUT_REQUESTS)
        .map(|i| {
            service
                .requests
                .acquire(&format!("holder-{i}"), Class::Put)
                .unwrap()
        })
        .collect();
    service.enqueue_request(
        &rt,
        "test-room",
        "reader",
        json!({"v":1,"type":"escrow_get","id":"full-read","slot":saved.slot}),
    );
    service.enqueue_request(
        &rt,
        "test-room",
        "joiner",
        json!({"v":1,"type":"escrow_hello"}),
    );
    service.enqueue_request(
        &rt,
        "test-room",
        "busy-peer",
        json!({"v":1,"type":"escrow_put","id":"full-put","head":saved}),
    );
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    let mut replies = Vec::new();
    while let Ok(reply) = rx.try_recv() {
        replies.push(reply);
    }
    assert!(replies.iter().any(|(_, peer, msg)| peer == "reader"
        && msg["id"] == "full-read"
        && msg["type"] == "escrow_head"));
    assert!(
        replies
            .iter()
            .any(|(_, peer, msg)| peer == "joiner" && msg["type"] == "escrow_provider")
    );
    assert!(
        replies
            .iter()
            .any(|(_, peer, msg)| peer == "busy-peer" && msg["code"] == "busy")
    );
    tokio::time::advance(SLOT_WAIT + Duration::from_millis(1)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    let mut expired = std::collections::HashSet::new();
    while let Ok((_, peer, msg)) = rx.try_recv() {
        if peer == "attacker" && msg["code"] == "busy" {
            expired.insert(msg["id"].as_str().unwrap().to_string());
        }
    }
    assert!(expired.contains("blocked-0") && expired.contains("blocked-1"));
    assert!(
        service
            .requests
            .acquire("unverified:attacker", Class::Put)
            .is_some()
    );
    drop(held);
    drop(slot);
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn escrow_cid_matching_malformed_manifest_is_fetch_failure_without_disabling_writes() {
    let dir = scratch();
    let repo = Repository::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (head, _) = fixture(b"blob", 1, None);
    let mut bad = head.clone();
    let malformed = [0xff]; // CBOR break outside an indefinite container.
    bad.cid = compute_cid(&malformed, MULTICODEC_DAG_CBOR);
    sign(&mut bad, [7; 32]);
    let reservation = repo
        .reserve("test-room", &bad, None, None)
        .unwrap()
        .unwrap();
    assert_eq!(
        validate_manifest(&bad, &malformed).unwrap_err().code,
        "fetch_failed"
    );
    assert_eq!(
        repo.commit("test-room", &bad, b"blob", &malformed)
            .unwrap_err()
            .code,
        "fetch_failed"
    );
    drop(reservation);
    assert!(
        repo.reserve("test-room", &head, None, None)
            .unwrap()
            .is_some()
    );
    drop(repo);
    std::fs::remove_dir_all(dir).unwrap();
}

fn delete_request(head: &Head, seed: [u8; 32]) -> protocol::Delete {
    let mut request = protocol::Delete {
        slot: head.slot.clone(),
        seq: head.seq,
        head: head.hash(),
        sig: String::new(),
    };
    request.sig = URL_SAFE_NO_PAD.encode(
        SigningKey::from_bytes(&seed)
            .sign(&request.signing_payload())
            .to_bytes(),
    );
    request
}

#[test]
fn escrow_delete_vector_is_byte_exact() {
    let v: Value = serde_json::from_str(include_str!("fixtures/delete-vector.json")).unwrap();
    let request: protocol::Delete = serde_json::from_value(v["request"].clone()).unwrap();
    request.validate().unwrap();
    assert_eq!(
        request.signing_payload(),
        v["signing_payload_utf8"].as_str().unwrap().as_bytes()
    );
    assert_eq!(request.head, vector()["head_hash_hex"]);
    let seed: [u8; 32] = hex::decode(v["writeSeed_hex"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    let key = SigningKey::from_bytes(&seed);
    assert_eq!(
        URL_SAFE_NO_PAD.encode(key.verifying_key().as_bytes()),
        v["writer_b64u"]
    );
    assert_eq!(
        URL_SAFE_NO_PAD.encode(key.sign(&request.signing_payload()).to_bytes()),
        request.sig
    );
    request.verify(v["writer_b64u"].as_str().unwrap()).unwrap();
}

#[tokio::test]
async fn escrow_delete_checks_writer_cas_idempotence_and_releases_quota() {
    let dir = scratch();
    let cfg = EscrowConfig {
        max_slots_per_room: 1,
        max_total_bytes: 4096,
        ..Default::default()
    };
    let service = Service::open(dir.clone(), cfg.clone()).unwrap();
    assert_eq!(service.provider()["features"], json!(["delete", "notify"]));
    let (first, bytes) = fixture(b"checkpoint", 1, None);
    accept(&service.repo, &first, b"checkpoint", &bytes);
    let (current, bytes) = fixture(b"next", 2, Some(first.hash()));
    accept(&service.repo, &current, b"next", &bytes);
    let wrong = delete_request(&current, [8; 32]);
    assert_eq!(
        service.repo.delete("test-room", &wrong).unwrap_err().code,
        "bad_signature"
    );
    for stale in [
        delete_request(&first, [7; 32]),
        protocol::Delete {
            seq: 1,
            ..delete_request(&current, [7; 32])
        },
        protocol::Delete {
            head: "0".repeat(64),
            ..delete_request(&current, [7; 32])
        },
    ] {
        let error = service.repo.delete("test-room", &stale).unwrap_err();
        assert_eq!(error.code, "conflict");
        assert_eq!(*error.head.unwrap(), current);
    }
    let mut replacement = first.clone();
    replacement.slot = "b".repeat(32);
    sign(&mut replacement, [8; 32]);
    assert_eq!(
        service
            .repo
            .reserve("test-room", &replacement, None, None)
            .err()
            .unwrap()
            .code,
        "quota"
    );
    let request = delete_request(&current, [7; 32]);
    let wire = json!({"v":1,"type":"escrow_delete","id":"del","slot":request.slot,"seq":request.seq,"head":request.head,"sig":request.sig});
    assert_eq!(
        service
            .request("test-room", "peer", wire.clone())
            .await
            .unwrap(),
        request.reply("del")
    );
    assert_eq!(
        service.request("test-room", "peer", wire).await.unwrap(),
        request.reply("del")
    );
    assert!(service.repo.head("test-room", &current.slot).is_none());
    assert_eq!(service.repo.total_bytes(), 0);
    assert_eq!(service.repo.status("test-room"), (0, 0));
    assert!(service.repo.block("test-room", &first.cid).is_none());
    assert!(service.repo.block("test-room", &current.cid).is_none());
    assert_eq!(std::fs::read_dir(dir.join("heads")).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(dir.join("blobs")).unwrap().count(), 0);
    let mut recreated = first.clone();
    sign(&mut recreated, [8; 32]);
    let (_, bytes) = fixture(b"checkpoint", 1, None);
    accept(&service.repo, &recreated, b"checkpoint", &bytes);
    drop(service);
    let repo = Repository::open(dir.clone(), cfg).unwrap();
    assert_eq!(repo.head("test-room", &recreated.slot), Some(recreated));
    drop(repo);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn escrow_delete_crash_after_head_removal_reconciles_orphans() {
    let dir = scratch();
    let cfg = EscrowConfig::default();
    let repo = Repository::open(dir.clone(), cfg.clone()).unwrap();
    let (head, bytes) = fixture(b"checkpoint", 1, None);
    accept(&repo, &head, b"checkpoint", &bytes);
    let request = delete_request(&head, [7; 32]);
    repo.inject_post_publish_failure();
    assert_eq!(
        repo.delete("test-room", &request).unwrap_err().code,
        "fetch_failed"
    );
    assert_eq!(std::fs::read_dir(dir.join("heads")).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(dir.join("blobs")).unwrap().count(), 1);
    assert_eq!(
        repo.delete("test-room", &request).unwrap_err().code,
        "quota"
    );
    let (next, _) = fixture(b"next", 2, Some(head.hash()));
    assert_eq!(
        repo.reserve("test-room", &next, None, None)
            .err()
            .unwrap()
            .code,
        "quota"
    );
    drop(repo);
    let repo = Repository::open(dir.clone(), cfg).unwrap();
    assert!(repo.head("test-room", &head.slot).is_none());
    assert!(repo.block("test-room", &head.cid).is_none());
    assert_eq!(repo.total_bytes(), 0);
    assert_eq!(std::fs::read_dir(dir.join("blobs")).unwrap().count(), 0);
    repo.delete("test-room", &request).unwrap();
    accept(&repo, &head, b"checkpoint", &bytes);
    drop(repo);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn escrow_delete_preserves_shared_cid_blocks_and_other_rooms() {
    let dir = scratch();
    let repo = Repository::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (first, bytes) = fixture(b"same blob", 1, None);
    accept(&repo, &first, b"same blob", &bytes);
    let mut second = first.clone();
    second.slot = "b".repeat(32);
    sign(&mut second, [7; 32]);
    accept(&repo, &second, b"same blob", &bytes);
    let reserve = repo
        .reserve("other-room", &first, None, None)
        .unwrap()
        .unwrap();
    repo.commit("other-room", &first, b"same blob", &bytes)
        .unwrap();
    drop(reserve);
    repo.delete("test-room", &delete_request(&first, [7; 32]))
        .unwrap();
    assert_eq!(repo.block("test-room", &first.cid).unwrap(), bytes);
    assert_eq!(repo.block("other-room", &first.cid).unwrap(), bytes);
    assert!(repo.head("other-room", &first.slot).is_some());
    assert_eq!(repo.status("test-room").0, 1);
    drop(repo);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn escrow_delete_uses_put_admission_and_slot_lock() {
    let dir = scratch();
    let mut service = Service::open(dir.clone(), EscrowConfig::default()).unwrap();
    let (head, manifest) = fixture(b"checkpoint", 1, None);
    accept(&service.repo, &head, b"checkpoint", &manifest);
    let request = delete_request(&head, [7; 32]);
    let msg = json!({"v":1,"type":"escrow_delete","id":"delete","slot":request.slot,"seq":request.seq,"head":request.head,"sig":request.sig});
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    service.send_reply = Arc::new(move |_, _, bytes| {
        let tx = tx.clone();
        Box::pin(async move {
            tx.send(serde_json::from_slice::<Value>(&bytes).unwrap())
                .unwrap();
            Ok(())
        })
    });
    let service = Arc::new(service);
    let held: Vec<_> = (0..admission::MAX_PUT_REQUESTS)
        .map(|i| {
            service
                .requests
                .acquire(&format!("holder-{i}"), Class::Put)
                .unwrap()
        })
        .collect();
    let rt = tokio::runtime::Handle::current();
    service.enqueue_request(&rt, "test-room", "peer", msg.clone());
    assert_eq!(rx.recv().await.unwrap()["code"], "busy");
    assert!(service.repo.head("test-room", &head.slot).is_some());
    drop(held);
    let stripe = usize::from(sha2_byte("test-room", &head.slot));
    let slot = service.slots[stripe].lock().await;
    service.enqueue_request(&rt, "test-room", "peer", msg.clone());
    tokio::task::yield_now().await;
    assert!(rx.try_recv().is_err());
    // A mutation parked behind a PUT stripe cannot consume the read reserve.
    service.enqueue_request(
        &rt,
        "test-room",
        "reader",
        json!({"v":1,"type":"escrow_get","id":"get","slot":head.slot}),
    );
    assert_eq!(rx.recv().await.unwrap()["head"], json!(head));
    tokio::time::advance(SLOT_WAIT + Duration::from_millis(1)).await;
    assert_eq!(rx.recv().await.unwrap()["code"], "busy");
    drop(slot);
    service.enqueue_request(&rt, "test-room", "peer", msg);
    assert_eq!(rx.recv().await.unwrap()["type"], "escrow_deleted");
    assert!(service.repo.head("test-room", &head.slot).is_none());
    drop(service);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn escrow_delete_failure_must_not_ack_a_lost_put() {
    for retry_previous in [false, true] {
        let dir = scratch();
        let cfg = EscrowConfig::default();
        let service = Service::open(dir.clone(), cfg.clone()).unwrap();
        let (head, manifest) = fixture(b"saved checkpoint", 1, None);
        accept(&service.repo, &head, b"saved checkpoint", &manifest);
        let current = if retry_previous {
            let (next, manifest) = fixture(b"next checkpoint", 2, Some(head.hash()));
            accept(&service.repo, &next, b"next checkpoint", &manifest);
            next
        } else {
            head.clone()
        };
        service.repo.inject_post_publish_failure();
        let deletion = service
            .repo
            .delete("test-room", &delete_request(&current, [7; 32]));
        assert_eq!(deletion.unwrap_err().code, "fetch_failed");
        assert_eq!(std::fs::read_dir(dir.join("heads")).unwrap().count(), 0);
        let retry = service
            .request(
                "test-room",
                "peer",
                json!({
                    "v": 1, "type": "escrow_put", "id": "retry", "head": head
                }),
            )
            .await
            .unwrap();
        drop(service);
        let restarted = Service::open(dir.clone(), cfg).unwrap();
        let persisted = restarted.repo.head("test-room", &head.slot);
        assert_eq!(restarted.repo.total_bytes(), 0);
        drop(restarted);
        std::fs::remove_dir_all(dir).unwrap();
        assert!(
            retry["type"] != "escrow_ack" || persisted == Some(head),
            "PUT was ACKed after failed DELETE, but restart lost it: reply={retry}, persisted={persisted:?}"
        );
        assert_eq!(retry["type"], "escrow_error");
        assert_eq!(retry["code"], "quota");
    }
}

#[test]
fn escrow_unconfigured_replication_directory_fails_before_touching_legacy_data() {
    let root = scratch();
    let retained = root.join("replication").join(digest(b"retained-room"));
    std::fs::create_dir_all(&retained).unwrap();
    let marker = retained.join("raft.json");
    std::fs::write(&marker, b"retained durable consensus state").unwrap();
    let error = Service::open(root.clone(), EscrowConfig::default())
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains("retained replicated room is unconfigured")
    );
    assert_eq!(
        std::fs::read(&marker).unwrap(),
        b"retained durable consensus state"
    );
    assert!(!root.join("heads").exists());
    let cfg = EscrowConfig {
        rooms: vec!["other-room".into()],
        replication: vec![crate::config::EscrowReplication {
            room: "other-room".into(),
            voters: vec!["0123456789abcdef".into()],
            learners: vec![],
            migration_seed: None,
        }],
        ..Default::default()
    };
    assert!(Service::open(root.clone(), cfg).is_err());
    assert_eq!(
        std::fs::read(&marker).unwrap(),
        b"retained durable consensus state"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn escrow_replication_quota_partition_refuses_oversized_existing_standalone_data() {
    let root = scratch();
    let cfg = EscrowConfig::default();
    let repo = Repository::open(root.clone(), cfg.clone()).unwrap();
    let blob = vec![7; 4096];
    let (head, manifest) = fixture(&blob, 1, None);
    accept(&repo, &head, &blob, &manifest);
    let retained = repo.total_bytes();
    drop(repo);
    let heads = std::fs::read_dir(root.join("heads"))
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect::<Vec<_>>();
    let partitioned = EscrowConfig {
        rooms: vec!["fresh-room".into()],
        replication: vec![crate::config::EscrowReplication {
            room: "fresh-room".into(),
            voters: vec!["0123456789abcdef".into()],
            learners: vec![],
            migration_seed: None,
        }],
        max_total_bytes: retained,
        ..cfg.clone()
    };
    let error = Service::open(root.clone(), partitioned).err().unwrap();
    assert!(
        error
            .to_string()
            .contains("existing data exceeds replication quota partition")
    );
    for (path, bytes) in &heads {
        assert_eq!(std::fs::read(path).unwrap(), *bytes);
    }
    let recovered = Repository::open(root.clone(), cfg).unwrap();
    assert_eq!(recovered.head("test-room", &head.slot), Some(head.clone()));
    assert_eq!(recovered.block("test-room", &head.cid), Some(manifest));
    assert_eq!(recovered.total_bytes(), retained);
    drop(recovered);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn escrow_default_mode_preserves_existing_room_current_previous_and_original_bytes() {
    let root = scratch();
    let cfg = EscrowConfig {
        enabled: true,
        rooms: vec!["test-room".into()],
        ..Default::default()
    };
    let repo = Repository::open(root.clone(), cfg.clone()).unwrap();
    let (first, first_manifest) = fixture(b"legacy first", 1, None);
    let (next, next_manifest) = fixture(b"legacy second", 2, Some(first.hash()));
    accept(&repo, &first, b"legacy first", &first_manifest);
    accept(&repo, &next, b"legacy second", &next_manifest);
    let retained = repo.total_bytes();
    drop(repo);
    let records = std::fs::read_dir(root.join("heads"))
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect::<Vec<_>>();
    let service = Service::open(root.clone(), cfg).unwrap();
    assert!(service.cfg.replication.is_empty());
    assert_eq!(
        service.repo.head("test-room", &next.slot),
        Some(next.clone())
    );
    assert_eq!(service.repo.total_bytes(), retained);
    assert_eq!(
        service.repo.block("test-room", &first.cid),
        Some(first_manifest)
    );
    assert_eq!(
        service.repo.block("test-room", &next.cid),
        Some(next_manifest)
    );
    assert_eq!(service.provider()["features"], json!(["delete", "notify"]));
    for (path, bytes) in &records {
        assert_eq!(std::fs::read(path).unwrap(), *bytes);
    }
    drop(service);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn migration_export_and_retirement_are_room_scoped_and_preserve_other_data() {
    let root = scratch();
    let repo = Repository::open(root.clone(), EscrowConfig::default()).unwrap();
    let (first, first_manifest) = fixture(b"first encrypted", 1, None);
    let (latest, latest_manifest) = fixture(b"latest encrypted", 2, Some(first.hash()));
    accept(&repo, &first, b"first encrypted", &first_manifest);
    accept(&repo, &latest, b"latest encrypted", &latest_manifest);
    let (other, other_manifest) = fixture(b"other room", 1, None);
    let reservation = repo
        .reserve("other-room", &other, None, None)
        .unwrap()
        .unwrap();
    repo.commit("other-room", &other, b"other room", &other_manifest)
        .unwrap();
    drop(reservation);
    assert_eq!(repo.room_heads("test-room"), vec![latest.clone()]);
    assert_eq!(
        repo.generation_bytes("test-room", &latest).unwrap(),
        Some((b"latest encrypted".to_vec(), latest_manifest))
    );
    assert_eq!(
        repo.generation_bytes("test-room", &first).unwrap(),
        Some((b"first encrypted".to_vec(), first_manifest))
    );
    assert!(
        repo.generation_bytes("other-room", &latest)
            .unwrap()
            .is_none()
    );
    repo.retire_room("test-room").unwrap();
    assert!(repo.room_heads("test-room").is_empty());
    assert!(repo.block("test-room", &latest.cid).is_none());
    assert_eq!(repo.head("other-room", &other.slot), Some(other.clone()));
    drop(repo);
    let repo = Repository::open(root.clone(), EscrowConfig::default()).unwrap();
    assert!(repo.room_heads("test-room").is_empty());
    assert_eq!(
        repo.generation_bytes("other-room", &other).unwrap(),
        Some((b"other room".to_vec(), other_manifest))
    );
    drop(repo);
    std::fs::remove_dir_all(root).unwrap();
}
