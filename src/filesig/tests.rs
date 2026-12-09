use super::*;
use base64::engine::general_purpose::STANDARD;

fn vectors() -> Value {
    serde_json::from_str(include_str!("fixtures/vectors.json")).unwrap()
}

fn data(file: &Value) -> Vec<u8> {
    STANDARD
        .decode(file["dataBase64"].as_str().unwrap())
        .unwrap()
}

fn time_ms(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap()
}

/// The vectors hold no signing keys, so this rebuilds each document for the
/// vector's signer and checks it byte for byte with the vector's signature
/// added; Ed25519 is deterministic, so the same key yields the same bytes.
#[test]
fn signs_the_shared_vectors_byte_for_byte() {
    let mut checked = 0;
    for case in vectors()["signature"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let input = &case["input"];
        let expected = &case["expected"];
        let text = expected["signature"].as_str().unwrap();
        let published: Value = serde_json::from_str(text).unwrap();
        let bytes = data(&input["file"]);
        let (size, sha256) = hash_reader(&mut bytes.as_slice()).unwrap();
        let mut doc = unsigned_document(
            published["fromId"].as_str().unwrap(),
            input["file"]["name"].as_str().unwrap(),
            size,
            &sha256,
            input["comment"].as_str(),
            time_ms(input["signedAtMs"].as_i64().unwrap()),
        )
        .unwrap();
        assert_eq!(
            stable_stringify(&doc),
            expected["payload"].as_str().unwrap(),
            "{id}"
        );
        doc["signature"] = published["signature"].clone();
        assert!(crate::wiresign::verify_wire(&doc).unwrap(), "{id}");
        assert_eq!(pretty(&doc), text, "{id}");
        assert_eq!(
            hex::encode(Sha256::digest(stable_stringify(&doc).as_bytes())),
            expected["timestampDigestHex"].as_str().unwrap(),
            "{id}"
        );
        checked += 1;
    }
    assert_eq!(checked, 3);
}

/// Error codes for the vector cases, from mistsign's `vectors.test.ts`.
const EXPECTED_CODES: &[(&str, &str)] = &[
    ("expect-mismatch", "expect-mismatch"),
    ("tampered-file", "file-mismatch"),
    ("larger-file", "file-mismatch"),
    ("smaller-file", "file-mismatch"),
    ("tampered-signature", "signature-mismatch"),
    ("malformed-signature", "signature-mismatch"),
    ("padded-signature", "signature-mismatch"),
    ("key-mismatch", "signature-mismatch"),
    ("malformed-json", "invalid-json"),
    ("fraction", "invalid-json"),
    ("exponent", "invalid-json"),
    ("unsafe-integer", "invalid-json"),
    ("hidden-fraction", "invalid-json"),
    ("surrogate", "invalid-json"),
    ("invalid-utf8", "invalid-json"),
    ("unknown-field-tampered", "signature-mismatch"),
    ("unknown-field-removed", "signature-mismatch"),
    ("expired-root", "expect-mismatch"),
    ("over-400-days", "expect-mismatch"),
    ("leaf-mismatch", "expect-mismatch"),
    ("root-equals-leaf", "expect-mismatch"),
    ("iat-skew-outside", "expect-mismatch"),
    ("delegation-removed", "signature-mismatch"),
    ("future-outside", "future-signed-at"),
];

#[test]
fn verifies_the_shared_vectors() {
    let cases = vectors()["verify"].as_array().unwrap().clone();
    assert!(cases.len() >= 36, "{}", cases.len());
    for case in &cases {
        let id = case["id"].as_str().unwrap();
        let input = &case["input"];
        let signature = match input.get("signatureBase64") {
            Some(b64) => STANDARD.decode(b64.as_str().unwrap()).unwrap(),
            None => input["signature"].as_str().unwrap().as_bytes().to_vec(),
        };
        let content = data(&input["file"]);
        let opts = VerifyOptions {
            expect: input["expect"].as_str().map(str::to_string),
        };
        let outcome = verify(
            &signature,
            &mut content.as_slice(),
            input["file"]["name"].as_str().unwrap(),
            &opts,
            input["nowMs"].as_i64().unwrap(),
        );
        let expected = &case["expected"];
        assert_eq!(outcome.status(), expected["status"], "{id}");
        assert_eq!(
            outcome.exit_code() as i64,
            expected["exitCode"].as_i64().unwrap(),
            "{id}"
        );
        match &outcome {
            Outcome::Valid { result, .. } | Outcome::Invalid { result } => {
                // tc-sign's vectors carry its Japanese messages; compare codes
                // through the same table as mistsign's vectors.test.ts.
                let mut machine = result.clone();
                let mut go = expected["result"].clone();
                let errors = machine.as_object_mut().unwrap().remove("errors").unwrap();
                let go_errors = go.as_object_mut().unwrap().remove("errors").unwrap();
                assert_eq!(machine, go, "{id}");
                assert_eq!(
                    errors.as_array().unwrap().len(),
                    go_errors.as_array().unwrap().len(),
                    "{id}"
                );
                let code = EXPECTED_CODES
                    .iter()
                    .find(|(case, _)| *case == id)
                    .map(|(_, c)| *c);
                assert_eq!(errors, json!(code.map_or(vec![], |c| vec![c])), "{id}");
            }
            Outcome::Error { diagnostic } => {
                assert_eq!(*diagnostic, expected["diagnostic"], "{id}")
            }
        }
    }
}

#[test]
fn checks_the_shared_delegation_vectors() {
    for case in vectors()["delegation"].as_array().unwrap() {
        let input = &case["input"];
        let at = input["nowMs"].as_i64().unwrap() as i128 * NS_PER_MS;
        let leaf = input["expectedLeaf"].as_str().unwrap_or("");
        assert_eq!(
            verify_delegation_at(&input["delegation"], at, leaf),
            case["expected"]["valid"].as_bool().unwrap(),
            "{}",
            case["id"]
        );
    }
}

#[test]
fn round_trip_and_tampering() {
    let identity = crate::identity::for_test();
    let content = b"quarterly numbers".to_vec();
    let (size, sha256) = hash_reader(&mut content.as_slice()).unwrap();
    let now = Utc::now();
    let doc = sign_document(&identity, "q.txt", size, &sha256, Some("ok"), now).unwrap();
    let text = pretty(&doc);
    let check = |sig: &[u8], body: &[u8], expect: Option<&str>| {
        verify(
            sig,
            &mut &body[..],
            "q.txt",
            &VerifyOptions {
                expect: expect.map(str::to_string),
            },
            now.timestamp_millis(),
        )
    };

    let ok = check(text.as_bytes(), &content, Some(identity.did()));
    assert_eq!(ok.status(), "verified");
    assert!(render(&ok).contains("signature: valid"));
    assert_eq!(
        check(text.as_bytes(), &content, None).status(),
        "signer-unconfirmed"
    );

    let other = crate::identity::for_test();
    let wrong = check(text.as_bytes(), &content, Some(other.did()));
    assert_eq!(wrong.exit_code(), 2);
    assert!(render(&wrong).contains("expect-mismatch"));

    let tampered = check(text.as_bytes(), b"quarterly numbers!", None);
    assert_eq!(tampered.exit_code(), 2);

    let edited = text.replace("\"ok\"", "\"OK\"");
    assert_eq!(check(edited.as_bytes(), &content, None).exit_code(), 2);
    assert_eq!(
        check(&vec![b' '; MAX_SIGNATURE_SIZE + 1], &content, None).exit_code(),
        1
    );
}

#[test]
fn signs_only_well_formed_file_descriptions() {
    let identity = crate::identity::for_test();
    let digest = "a".repeat(64);
    let now = Utc::now();
    assert!(sign_document(&identity, "dir/a.txt", 1, &digest, None, now).is_err());
    assert!(sign_document(&identity, "", 1, &digest, None, now).is_err());
    assert!(sign_document(&identity, "a.txt", 1, &"A".repeat(64), None, now).is_err());
    assert!(sign_document(&identity, "a.txt", 1 << 53, &digest, None, now).is_err());
    assert!(sign_document(&identity, "a.txt", 1, &digest, None, now).is_ok());
}
