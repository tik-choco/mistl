use super::{
    channel::{self, Cipher, Handshake, Role},
    credentials::{self, NamespaceGrant, Ticket},
    wire,
};
use ed25519_dalek::{Signer, SigningKey};
use rand::rngs::OsRng;
use serde_json::json;
use std::{collections::HashSet, sync::Arc};

fn did(key: &SigningKey) -> String {
    let mut bytes = vec![0xed, 1];
    bytes.extend_from_slice(key.verifying_key().as_bytes());
    format!("did:key:z{}", bs58::encode(bytes).into_string())
}
fn static_key() -> [u8; 32] {
    rand::random()
}
fn exchange(
    mut a: Handshake,
    mut b: Handshake,
    pair: bool,
) -> (Cipher, Cipher, [u8; 32], [u8; 32]) {
    b.read(&a.write().unwrap()).unwrap();
    a.read(&b.write().unwrap()).unwrap();
    if pair {
        b.read(&a.write().unwrap()).unwrap();
    }
    let (a_key, b_key) = (
        SigningKey::generate(&mut OsRng),
        SigningKey::generate(&mut OsRng),
    );
    let (mut a, mut b) = (a.finish().unwrap(), b.finish().unwrap());
    b.accept(
        &a.local(&did(&a_key), |m| a_key.sign(m).to_bytes().to_vec())
            .unwrap(),
        Some(&did(&a_key)),
    )
    .unwrap();
    a.accept(
        &b.local(&did(&b_key), |m| b_key.sign(m).to_bytes().to_vec())
            .unwrap(),
        Some(&did(&b_key)),
    )
    .unwrap();
    let (a, _, a_remote) = a.finish().unwrap();
    let (b, _, b_remote) = b.finish().unwrap();
    (a, b, a_remote, b_remote)
}
fn pair() -> (Cipher, Cipher, [u8; 32], [u8; 32], [u8; 32], [u8; 32]) {
    let a = static_key();
    let b = static_key();
    let p = channel::prologue("room", "provider", "gateway").unwrap();
    let psk = channel::psk("7K3M-9QX2-H4TB-8NVR-C5WD-1PZE-6A").unwrap();
    let (ac, bc, ar, br) = exchange(
        Handshake::pair(Role::Initiator, &p, &a, &psk).unwrap(),
        Handshake::pair(Role::Responder, &p, &b, &psk).unwrap(),
        true,
    );
    (ac, bc, a, b, ar, br)
}

#[test]
fn pair_and_reconnect() {
    let (mut ac, mut bc, a, b, ar, br) = pair();
    assert_eq!(bc.open(&ac.seal(b"pairing").unwrap()).unwrap(), b"pairing");
    let p = channel::prologue("permanent", "new-provider", "gateway").unwrap();
    // IK: only the initiator (provider) pins the gateway key; the gateway
    // learns the provider key from the handshake and checks it against a ticket.
    let _ = br;
    let (mut ac, mut bc, _, learned) = exchange(
        Handshake::reconnect(Role::Initiator, &p, &a, Some(&ar)).unwrap(),
        Handshake::reconnect(Role::Responder, &p, &b, None).unwrap(),
        false,
    );
    let _ = learned;
    assert!(Handshake::reconnect(Role::Responder, &p, &b, Some(&ar)).is_err());
    assert_eq!(
        ac.open(&bc.seal(b"reconnect").unwrap()).unwrap(),
        b"reconnect"
    );
    let mut message = ac.seal(b"authenticated").unwrap();
    message[0] ^= 1;
    assert!(bc.open(&message).is_err());
    assert!(bc.is_closed());
    assert!(bc.seal(b"closed").is_err());
}

#[test]
fn wrong_psk_and_wrong_turn_are_terminal() {
    let p = channel::prologue("room", "provider", "gateway").unwrap();
    let mut a = Handshake::pair(Role::Initiator, &p, &static_key(), &[1; 32]).unwrap();
    let mut b = Handshake::pair(Role::Responder, &p, &static_key(), &[2; 32]).unwrap();
    b.read(&a.write().unwrap()).unwrap();
    a.read(&b.write().unwrap()).unwrap();
    assert!(b.read(&a.write().unwrap()).is_err());
    assert!(b.write().is_err());
    let mut b = Handshake::pair(Role::Responder, &p, &static_key(), &[2; 32]).unwrap();
    assert!(b.write().is_err());
    assert!(b.read(&[0; 32]).is_err());
    assert!(channel::normalize_code("short").is_err());
    assert!(channel::prologue("", "provider", "gateway").is_err());
}

#[test]
fn framing_and_conflicting_replay() {
    let (mut a, mut b, ..) = pair();
    let sid = wire::id();
    let message =
        json!({"jsonrpc":"2.0","id":1,"method":"ping","params":{"text":"あ💡".repeat(5000)}});
    let frames = wire::split(&mut a, &sid, &message).unwrap();
    assert!(frames.len() > 2);
    let mut reader = wire::Reassembler::new(Arc::default());
    let mut actual = None;
    for raw in &frames {
        actual = reader
            .accept(&mut b, &sid, wire::parse(raw).unwrap())
            .unwrap();
    }
    assert_eq!(actual, Some(message));
    assert_eq!(
        reader
            .accept(&mut b, &sid, wire::parse(&frames[0]).unwrap())
            .unwrap(),
        None
    );
    let mut forged = wire::parse(&frames[0]).unwrap();
    forged["data"] = json!("AA");
    assert!(reader.accept(&mut b, &sid, forged).is_err());
    assert!(b.is_closed());
}

#[test]
fn strict_json_and_canonical_fixture() {
    for bad in [
        br#"{"a":1,"\u0061":2}"#.as_slice(),
        br#"{"a":"\ud800"}"#,
        br#"{"a":1e999}"#,
    ] {
        assert!(wire::parse(bad).is_err());
    }
    assert_eq!(
        wire::canonical(&json!({"z":[true,null,1e-7],"a":"é","n":1e21})).unwrap(),
        "{\"a\":\"é\",\"n\":1e+21,\"z\":[true,null,1e-7]}".as_bytes()
    );
    assert_eq!(
        wire::canonical(&json!({"🦊":1,"\u{e000}":2,"b":3})).unwrap(),
        "{\"b\":3,\"🦊\":1,\"\u{e000}\":2}".as_bytes()
    );
}

#[test]
fn signed_ticket_and_epoch_expiry() {
    let issuer = SigningKey::generate(&mut OsRng);
    let peer = SigningKey::generate(&mut OsRng);
    let iss = did(&issuer);
    let aud = did(&peer);
    let revoked = HashSet::new();
    let mut ctx = credentials::Context {
        issuer: &iss,
        audience: &aud,
        origin: "https://notes.example",
        instance: "test",
        epoch: 3,
        now: 42,
        revoked: &revoked,
        noise_key: None,
    };
    let provider_key = [7u8; 32];
    let mut ticket = Ticket::issue(&ctx, 100, &provider_key, |m| {
        issuer.sign(m).to_bytes().to_vec()
    })
    .unwrap();
    ticket.verify(&ctx).unwrap();
    // The reconnect handshake key must match the key pinned in the ticket.
    ctx.noise_key = Some(&provider_key);
    ticket.verify(&ctx).unwrap();
    let other_key = [8u8; 32];
    ctx.noise_key = Some(&other_key);
    assert!(ticket.verify(&ctx).is_err());
    ctx.noise_key = None;
    // The key is covered by the issuer signature.
    let mut swapped = ticket.clone();
    swapped.nk =
        base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, other_key);
    assert!(swapped.verify(&ctx).is_err());
    let digest =
        credentials::catalog_digest(&[json!({"name":"test","inputSchema":{"type":"object"}})])
            .unwrap();
    let permissions = crate::mcp::transport::Grant {
        read: true,
        write: false,
        destructive: false,
    };
    let grant = NamespaceGrant::issue(&ticket, "notes", &digest, permissions, &ctx, |m| {
        issuer.sign(m).to_bytes().to_vec()
    })
    .unwrap();
    assert_eq!(
        grant.verify(&ticket, "notes", &digest, &ctx).unwrap(),
        permissions
    );
    assert!(grant.verify(&ticket, "other", &digest, &ctx).is_err());
    assert!(
        grant
            .verify(&ticket, "notes", &"0".repeat(64), &ctx)
            .is_err()
    );
    ctx.epoch = 4;
    assert!(ticket.verify(&ctx).is_err());
    assert!(grant.verify(&ticket, "notes", &digest, &ctx).is_err());
    ctx.epoch = 3;
    ctx.now = 100;
    assert!(ticket.verify(&ctx).is_err());
    ctx.now = 42;
    ticket.origin = "https://other.example".into();
    assert!(ticket.verify(&ctx).is_err());
    ctx.origin = "https://other.example";
    assert!(ticket.verify(&ctx).is_err());
    assert!(!credentials::origin_valid("https://notes.example/"));
}
