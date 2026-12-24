use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signer, SigningKey};
use mist_auth::{Result, canonical, did, grant, state};
use serde_json::{Value, json};

fn dummy_key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn string<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("missing string {key}"))
}

fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key]
        .as_array()
        .unwrap_or_else(|| panic!("missing array {key}"))
}

fn strings<'a>(value: &'a Value, key: &str) -> Vec<&'a str> {
    array(value, key)
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect()
}

fn seed(value: &Value) -> u8 {
    value["dummySeedByte"].as_u64().unwrap().try_into().unwrap()
}

fn keys(file: &Value) -> Vec<&str> {
    let keys = file["keys"].as_object().unwrap();
    assert!(!keys.is_empty());
    keys.values()
        .map(|entry| {
            let did = string(entry, "did");
            assert_eq!(
                did::from_key(&dummy_key(seed(entry)).verifying_key()).unwrap(),
                did
            );
            did
        })
        .collect()
}

fn check(file: &Value, mut run: impl FnMut(&Value) -> Value) {
    let cases = array(file, "cases");
    assert!(!cases.is_empty());
    let mut differences = Vec::new();
    for case in cases {
        let got = run(case);
        if got != case["expected"] {
            differences.push(format!(
                "{}\n  actual   {got}\n  expected {}",
                string(case, "id"),
                case["expected"]
            ));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

fn verdict(result: Result<Value>) -> Value {
    match result {
        Ok(mut value) => {
            value["accepted"] = json!(true);
            value
        }
        Err(reason) => json!({"accepted": false, "reason": reason}),
    }
}

fn indexed(result: std::result::Result<Value, (&str, usize)>) -> Value {
    match result {
        Ok(value) => verdict(Ok(value)),
        Err((reason, index)) => json!({"accepted": false, "reason": reason, "index": index}),
    }
}

#[test]
fn canonical_json() {
    let file = serde_json::from_str(include_str!("vectors/canonical-json.json")).unwrap();
    check(&file, |case| {
        assert!(case.get("kind").is_none());
        let bytes = match case.get("inputHex") {
            Some(input) => hex::decode(input.as_str().unwrap()).unwrap(),
            None => string(case, "input").as_bytes().to_vec(),
        };
        verdict(
            canonical::parse(&bytes)
                .and_then(|value| canonical::serialize(&value))
                .map(|output| json!({"canonical": output})),
        )
    });
}

fn signing_key(file: &Value, issuer: &str) -> SigningKey {
    let key = file["keys"]
        .as_object()
        .unwrap()
        .values()
        .find(|key| key["did"] == issuer)
        .unwrap();
    dummy_key(seed(key))
}

fn grant_signing(file: &Value) {
    let example = &file["signing"];
    let input = &example["input"];
    let issuer = string(input, "iss");
    let key = signing_key(file, issuer);
    assert!(input["par"].is_null());
    let issued = grant::issue(
        grant::IssueParams {
            id: string(input, "id"),
            issuer,
            audience: string(input, "aud"),
            relationship: grant::Relationship::Device,
            purpose: string(input, "use").parse().unwrap(),
            actions: &strings(input, "act"),
            resource: string(input, "res"),
            nbf: input["nbf"].as_i64().unwrap(),
            exp: input["exp"].as_i64().unwrap(),
            parent: None,
            verifiers: None,
            limit: None,
        },
        |message| {
            assert_eq!(message, string(example, "signingString").as_bytes());
            let sig = key.sign(message).to_bytes();
            assert_eq!(URL_SAFE_NO_PAD.encode(sig), string(example, "signature"));
            sig.to_vec()
        },
    )
    .unwrap();
    assert_eq!(issued.as_json(), input);
    assert_eq!(
        issued.signing_string().unwrap(),
        string(example, "signingString")
    );
}

fn state_signing(file: &Value) {
    let example = &file["signing"];
    let input = &example["input"];
    let issued = state::State::parse(canonical::serialize(input).unwrap().as_bytes()).unwrap();
    let previous = array(file, "cases")
        .iter()
        .filter(|case| case["kind"] == "merge")
        .flat_map(|case| strings(&case["input"], "records"))
        .filter_map(|record| state::State::parse(record.as_bytes()).ok())
        .find(|record| Some(record.digest()) == issued.previous_digest())
        .expect("signing example predecessor");
    let key = signing_key(file, issued.root());
    let reproduced = state::issue(
        Some(&previous),
        state::StateChanges {
            root: issued.root(),
            next: issued.next(),
            predecessor: issued.predecessor(),
            devices: issued.devices(),
            revocations: issued.revocations(),
        },
        issued.timestamp(),
        |message| {
            assert_eq!(message, string(example, "signingString").as_bytes());
            let sig = key.sign(message).to_bytes();
            assert_eq!(URL_SAFE_NO_PAD.encode(sig), string(example, "signature"));
            sig.to_vec()
        },
    )
    .unwrap();
    assert_eq!(
        reproduced.to_json().unwrap(),
        canonical::serialize(input).unwrap()
    );
    assert_eq!(
        reproduced.signing_string().unwrap(),
        string(example, "signingString")
    );
    assert_eq!(reproduced.digest(), string(example, "digest"));
}

#[test]
fn auth_grants() {
    let file = serde_json::from_str(include_str!("vectors/auth-grant-v1.json")).unwrap();
    let known_roots = keys(&file);
    grant_signing(&file);
    check(&file, |case| {
        assert!(case.get("kind").is_none());
        let context = &case["context"];
        let mut store = state::StateStore::default();
        for record in strings(context, "states") {
            store
                .ingest(
                    record.as_bytes(),
                    &known_roots,
                    context["now"].as_i64().unwrap(),
                )
                .unwrap();
        }
        let context = grant::Context {
            at: context["at"].as_i64().unwrap(),
            time_proven: context["timeProven"].as_bool().unwrap(),
            holder: string(context, "holder"),
            verifier: string(context, "verifier"),
            purpose: string(context, "use"),
            action: string(context, "act"),
            resource: string(context, "res"),
            trusted_roots: &strings(context, "trustedRoots"),
        };
        verdict(
            grant::verify(string(case, "input").as_bytes(), &context, &store)
                .map(|identity| json!({"identity": identity})),
        )
    });
}

fn merge(input: &Value, records: &[&str]) -> Value {
    let mut store = state::StateStore::default();
    let roots = strings(input, "knownRoots");
    let now = input["now"].as_i64().unwrap();
    indexed((|| {
        let mut outcomes = Vec::new();
        for (i, record) in records.iter().enumerate() {
            let ingested = store
                .ingest(record.as_bytes(), &roots, now)
                .map_err(|reason| (reason, i))?;
            outcomes.push(json!({"outcome": ingested.outcome, "digest": ingested.digest}));
        }
        let stores: serde_json::Map<_, _> = store
            .roots()
            .map(|(did, root)| {
                let latest = root.latest().unwrap();
                let successors = store
                    .successors(did)
                    .map(|(did, _)| did)
                    .collect::<Vec<_>>();
                let devices = root
                    .revoked_devices()
                    .iter()
                    .map(|(did, at)| json!({"did": did, "at": at}))
                    .collect::<Vec<_>>();
                let grants = root
                    .revoked_grants()
                    .iter()
                    .map(|(id, at)| json!({"id": id, "at": at}))
                    .collect::<Vec<_>>();
                (
                    did.to_owned(),
                    json!({
                        "latestSeq": latest.sequence(),
                        "latestDigest": latest.digest(),
                        "conflict": root.conflict_evidence().is_some(),
                        "successors": successors,
                        "retiredAt": store.retired_at(did),
                        "revokedDevices": devices,
                        "revokedGrants": grants,
                    }),
                )
            })
            .collect();
        Ok(json!({"outcomes": outcomes, "stores": stores}))
    })())
}

fn permutations<T>(items: &mut [T], index: usize, visit: &mut impl FnMut(&[T])) {
    if index == items.len() {
        visit(items);
        return;
    }
    for swap in index..items.len() {
        items.swap(index, swap);
        permutations(items, index + 1, visit);
        items.swap(index, swap);
    }
}

fn order_independent(got: &Value) -> Value {
    let mut stores = got["stores"].clone();
    for root in stores.as_object_mut().unwrap().values_mut() {
        let root = root.as_object_mut().unwrap();
        root.remove("latestSeq");
        root.remove("latestDigest");
    }
    stores
}

#[test]
fn auth_states() {
    let file = serde_json::from_str(include_str!("vectors/auth-state-v1.json")).unwrap();
    keys(&file);
    assert!(file["signing"]["digest"].is_string());
    state_signing(&file);
    let mut permutation_count = 0;
    check(&file, |case| {
        let input = &case["input"];
        match string(case, "kind") {
            "merge" => {
                let mut records = strings(input, "records");
                let actual = merge(input, &records);
                if case.get("anyOrder").is_some_and(|v| v.as_bool().unwrap()) {
                    assert_eq!(actual["accepted"], true, "{}", case["id"]);
                    let baseline = order_independent(&actual);
                    permutations(&mut records, 0, &mut |order| {
                        let got = merge(input, order);
                        assert_eq!(got["accepted"], true, "{}", case["id"]);
                        assert_eq!(order_independent(&got), baseline, "{}", case["id"]);
                        permutation_count += 1;
                    });
                }
                actual
            }
            "mistsign-revocation" => verdict((|| {
                let record = state::State::parse(string(input, "record").as_bytes())?;
                let key = dummy_key(seed(input));
                let (signing_string, document) = state::revocation_document(&record, |message| {
                    key.sign(message).to_bytes().to_vec()
                })?;
                Ok(json!({"signingString": signing_string, "document": document}))
            })()),
            kind => panic!("unknown state case kind {kind}"),
        }
    });
    assert!(permutation_count > 0);
}
