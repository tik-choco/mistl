use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use crate::agentnet::agreement::{self, Outcome, Record, Role};
use crate::agentnet::journal::Journal;
use crate::agentnet::task::{Offer, digest};

use super::*;

pub(in crate::agentnet) struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("mistl-agentnet-records-{}", wire::fresh_id()));
        crate::statefile::create_private_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture() -> (Record, Identity, Offer) {
    let caller = identity::for_test();
    let provider = identity::for_test();
    let offer = offer_from(caller.did(), NOW);
    let signed_offer =
        wire::build(&caller, Op::Offer, GLOBAL, provider.did(), NOW, &offer).unwrap();
    let signed_accept = wire::build(
        &provider,
        Op::Accept,
        GLOBAL,
        caller.did(),
        NOW,
        &json!({ "task": offer.task, "terms_digest": offer.terms_digest() }),
    )
    .unwrap();
    let record = Record::new(
        Role::Caller,
        &offer.task,
        &offer.terms,
        wire::decode_local(&signed_offer),
        wire::decode_local(&signed_accept),
    );
    (record, provider, offer)
}

#[test]
fn verify_agreement_file_checks_wires_and_signed_terms() {
    let dir = Scratch::new();
    let path = dir.0.join("agreement.json");
    let (original, provider, offer) = fixture();
    let verify = |record: &Record| {
        fs::write(&path, serde_json::to_vec_pretty(record).unwrap()).unwrap();
        agreement::verify_file(&path)
    };
    let verified = verify(&original).unwrap();
    assert_eq!(verified["signatures_verified"], true);
    assert_eq!(verified["terms_verified"], true);

    let mut tampered = original.clone();
    tampered.offer["body"]["input"] = json!("different");
    assert!(
        verify(&tampered)
            .unwrap_err()
            .to_string()
            .contains("offer envelope signature")
    );
    let mut tampered = original.clone();
    tampered.accept["body"]["terms_digest"] = json!("different");
    assert!(
        verify(&tampered)
            .unwrap_err()
            .to_string()
            .contains("accept envelope signature")
    );
    crate::wiresign::sign_wire_from(&mut tampered.accept, &provider, "from").unwrap();
    assert!(
        verify(&tampered)
            .unwrap_err()
            .to_string()
            .contains("terms digest")
    );
    let mut tampered = original.clone();
    tampered.terms.max_tool_calls = offer.terms.max_tool_calls + 1;
    assert!(
        verify(&tampered)
            .unwrap_err()
            .to_string()
            .contains("display terms")
    );
}

#[test]
fn journal_rotates_on_entry_count_keeps_latest_and_recovers_a_torn_tail() {
    let dir = Scratch::new();
    let (mut first, _, _) = fixture();
    let accepted = first.clone();
    let (second, _, _) = fixture();
    let (third, _, _) = fixture();
    let journal = Journal::with_limits(dir.0.clone(), 2, 16_384).unwrap();
    journal.append(&first).unwrap();
    journal.append(&second).unwrap();
    let terminal = json!({"op":"cancel"});
    first.finish(Outcome::cancelled("cancelled", Some(&terminal)));
    journal.append(&first).unwrap();
    let records = journal.recent(Some(GLOBAL), 10).unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].task, accepted.task);
    assert_eq!(
        records[0].outcome.as_ref().unwrap().envelope_digest,
        Some(digest(&terminal))
    );
    assert_eq!(records[1].task, second.task);
    journal.append(&third).unwrap();
    let (fourth, _, _) = fixture();
    journal.append(&fourth).unwrap();
    drop(journal);
    let current = dir.0.join("agentnet-agreements.jsonl");
    let previous = dir.0.join("agentnet-agreements.previous.jsonl");
    OpenOptions::new()
        .append(true)
        .open(&current)
        .unwrap()
        .write_all(b"{\"torn")
        .unwrap();
    let journal = Journal::with_limits(dir.0.clone(), 2, 16_384).unwrap();
    let records = journal.recent(None, 10).unwrap();
    assert_eq!(
        records.iter().map(|r| &r.task).collect::<Vec<_>>(),
        [&fourth.task, &third.task, &first.task]
    );
    assert!(journal.recent(Some("unknown"), 1).unwrap().is_empty());
    assert!(fs::read(&current).unwrap().ends_with(b"\n"));
    #[cfg(unix)]
    for file in [current, previous] {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn journal_rotates_on_byte_count() {
    let dir = Scratch::new();
    let (first, _, _) = fixture();
    let (second, _, _) = fixture();
    let max_bytes = 16 + serde_json::to_vec(&first).unwrap().len();
    let journal = Journal::with_limits(dir.0.clone(), 10, max_bytes).unwrap();
    journal.append(&first).unwrap();
    journal.append(&second).unwrap();
    for file in [
        "agentnet-agreements.jsonl",
        "agentnet-agreements.previous.jsonl",
    ] {
        assert!(fs::metadata(dir.0.join(file)).unwrap().len() as usize <= max_bytes);
    }
    let records = journal.recent(None, 2).unwrap();
    assert_eq!(records[0].task, second.task);
    assert_eq!(records[1].task, first.task);
}
