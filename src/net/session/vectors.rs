//! The shared vectors of the session specification, run against [`Links`].
//! `fixtures/auth-session-v1.json` is a copy from the protocol repository
//! (`docs/data-contracts/test-vectors/`).

use anyhow::Context;
use serde_json::{Value, json};

use super::links::*;
use super::*;
use crate::identity::identity_from_seed;

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}"))
}

fn byte(value: &Value, key: &str) -> u8 {
    value[key].as_u64().unwrap().try_into().unwrap()
}

fn sid(input: &Value) -> Sid {
    hex::decode(text(input, "sidHex"))
        .unwrap()
        .try_into()
        .unwrap()
}

/// The names the vectors use for our errors.
fn reason(error: &anyhow::Error) -> &'static str {
    let error = error.to_string();
    for (start, reason) in [
        ("handshake frame limit", "size"),
        ("binding limit", "size"),
        ("invalid frame", "frame"),
        ("empty handshake", "frame"),
        ("truncated handshake", "frame"),
        ("truncated message", "frame"),
        ("unknown purpose", "purpose"),
        ("repeated session id", "repeated-sid"),
        ("handshake message refused", "handshake"),
        ("no such handshake", "no-handshake"),
        ("message does not decrypt", "decrypt"),
        ("invalid binding shape", "binding-shape"),
        ("invalid binding DID", "did"),
        ("invalid binding signature", "binding-signature"),
        ("the peer's DID does not belong", "node-id"),
        ("replayed message", "replay"),
        ("unknown message form", "part"),
        ("truncated part", "part"),
        ("invalid part", "part"),
        ("inconsistent part", "part"),
        ("invalid prologue field", "field"),
    ] {
        if error.starts_with(start) {
            return reason;
        }
    }
    panic!("no vector reason for {error:?}")
}

fn refused(error: anyhow::Error) -> Value {
    json!({"accepted": false, "reason": reason(&error)})
}

fn prologue_case(input: &Value) -> Value {
    let result = Purpose::from_id(text(input, "purpose").as_bytes())
        .context("unknown purpose")
        .and_then(|purpose| {
            let (initiator, responder) = (text(input, "initiator"), text(input, "responder"));
            prologue(
                text(input, "room"),
                initiator,
                responder,
                purpose,
                &sid(input),
            )
        });
    match result {
        Ok(bytes) => json!({"accepted": true, "prologueHex": hex::encode(bytes)}),
        Err(error) => refused(error),
    }
}

fn preferred_case(input: &Value) -> Value {
    let start = Instant::now();
    let at = |value: &Value| start + Duration::from_millis(value.as_u64().unwrap());
    let sessions: Vec<_> = input["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| Candidate {
            initiated: s["initiated"].as_bool().unwrap(),
            established: at(&s["establishedMs"]),
            sends: s["sends"].as_bool().unwrap(),
        })
        .collect();
    match choose(
        &sessions,
        text(input, "self"),
        text(input, "peer"),
        at(&input["nowMs"]),
    ) {
        Some(index) => json!({"accepted": true, "index": index}),
        None => json!({"accepted": false, "reason": "no-session"}),
    }
}

/// Feeds the frames to one side whose keys are all known.
fn session_case(input: &Value) -> Value {
    let identity = Arc::new(identity_from_seed([byte(input, "dummySeedByte"); 32]));
    let mut links = Links::with_noise_keys(
        identity,
        text(input, "self"),
        [byte(input, "dummyStaticByte"); 32],
        [byte(input, "dummyEphemeralByte"); 32],
    );
    let (room, peer, now) = (text(input, "room"), text(input, "peer"), Instant::now());
    let mut out = json!({});
    if text(input, "receiver") == "initiator" {
        let key = LinkKey {
            room: room.into(),
            peer: peer.into(),
            purpose: Purpose::from_id(text(input, "purpose").as_bytes()).unwrap(),
        };
        let init = links.initiate_with(&key, sid(input), now).unwrap().unwrap();
        out["init"] = json!(hex::encode(init));
    }
    let (mut clean, mut established) = (true, false);
    let results: Vec<Value> = input["incoming"]
        .as_array()
        .unwrap()
        .iter()
        .map(|frame| {
            let frame = hex::decode(frame.as_str().unwrap()).unwrap();
            let received = match links.try_receive(room, peer, &frame, now) {
                Ok(received) => received,
                Err(error) => {
                    clean = false;
                    return json!({"outcome": "dropped", "reason": reason(&error)});
                }
            };
            assert!(received.replies.len() <= 1);
            let reply = received.replies.first().map(hex::encode);
            if received.changed {
                established = true;
                let (did, hash) = links.newest_session(room, peer).unwrap();
                let mut result = json!({
                    "outcome": "established",
                    "peerDid": did,
                    "handshakeHash": hex::encode(hash),
                });
                if let Some(reply) = reply {
                    result["frameHex"] = json!(reply);
                }
                return result;
            }
            match (received.message, reply) {
                (Some((_, _, data)), None) => {
                    json!({"outcome": "message", "dataHex": hex::encode(data)})
                }
                (None, Some(reply)) if received.replies[0][4] == RESET => {
                    clean = false;
                    json!({"outcome": "reset", "frameHex": reply})
                }
                (None, Some(reply)) => json!({"outcome": "reply", "frameHex": reply}),
                (None, None) => json!({"outcome": "partial"}),
                (Some(_), Some(_)) => panic!("a message and a reply"),
            }
        })
        .collect();
    out["accepted"] = json!(clean && established);
    out["results"] = json!(results);
    out
}

#[test]
fn shared_vectors() {
    let file: Value = serde_json::from_str(include_str!("fixtures/auth-session-v1.json")).unwrap();
    let cases = file["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let mut differences = Vec::new();
    for case in cases {
        let input = &case["input"];
        let got = match text(case, "kind") {
            "prologue" => prologue_case(input),
            "preferred" => preferred_case(input),
            "session" => session_case(input),
            kind => panic!("unknown case kind {kind}"),
        };
        if got != case["expected"] {
            differences.push(format!(
                "{}\n  got      {got}\n  expected {}",
                text(case, "id"),
                case["expected"]
            ));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}
