use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};

use super::set::{self, CodeSet, Previous};
use super::wire::parse;
use super::*;
use crate::config::EscrowConfig;
use crate::escrow::mesh::Mesh;
use crate::escrow::vault::{Keys, Master, auto_room, generate_code};

const DAY: i64 = 86_400_000;
const T: i64 = 1_800_000_000_000;

/// Cases of the protocol repository (`docs/data-contracts/test-vectors/`).
fn vectors(kind: &str) -> Vec<Value> {
    let doc: Value = serde_json::from_str(include_str!("fixtures/auth-vault-v1.json")).unwrap();
    let cases: Vec<_> = doc["cases"].as_array().unwrap().to_vec();
    let known = ["parse", "hello", "remove", "codes"];
    assert!(
        cases
            .iter()
            .all(|c| known.contains(&c["kind"].as_str().unwrap()))
    );
    cases.into_iter().filter(|c| c["kind"] == kind).collect()
}

fn message(case: &Value) -> Vec<u8> {
    let mut bytes = case["input"]["message"]
        .as_str()
        .unwrap()
        .as_bytes()
        .to_vec();
    if let Some(size) = case["input"]["padTo"].as_u64() {
        bytes.resize(size as usize, b' ');
    }
    bytes
}

fn type_of(body: &Body) -> Value {
    serde_json::to_value(body).unwrap()["type"].clone()
}

#[test]
fn message_vectors() {
    let cases = vectors("parse");
    assert_eq!(cases.len(), 52);
    for case in cases {
        let bytes = message(&case);
        match parse(&bytes) {
            Ok(body) => {
                assert_eq!(case["expected"]["accepted"], true, "{}", case["id"]);
                assert_eq!(case["expected"]["type"], type_of(&body), "{}", case["id"]);
                assert!(parse(&body.encode()).unwrap() == body);
            }
            Err(reason) => assert_eq!(case["expected"]["reason"], reason, "{}", case["id"]),
        }
    }
}

#[test]
fn hello_vectors() {
    let cases = vectors("hello");
    assert_eq!(cases.len(), 20);
    for case in cases {
        let (input, expected) = (&case["input"], &case["expected"]);
        let old: Option<CodeSet> = serde_json::from_value(input["set"].clone()).unwrap();
        let result = match parse(&message(&case)) {
            Ok(Body::Hello { at, code }) => set::hello(
                old.as_ref(),
                input["clean"].as_bool().unwrap(),
                input["now"].as_i64().unwrap(),
                || input["newCode"].as_str().unwrap().to_owned(),
                at,
                code.as_deref(),
            ),
            Ok(_) => Err("schema"),
            Err(reason) => Err(reason),
        };
        match result {
            Ok(out) => {
                assert_eq!(expected["accepted"], true, "{}", case["id"]);
                assert_eq!(expected["reply"], out.reply, "{}", case["id"]);
                let set = json!(out.set.or(old));
                assert_eq!(expected["set"], set, "{}", case["id"]);
            }
            Err(reason) => assert_eq!(expected["reason"], reason, "{}", case["id"]),
        }
    }
}

#[test]
fn removal_vectors() {
    let cases = vectors("remove");
    assert_eq!(cases.len(), 5);
    for case in cases {
        let input = &case["input"];
        let old: Option<CodeSet> = serde_json::from_value(input["set"].clone()).unwrap();
        let set = old.map(|set| {
            let code = input["newCode"].as_str().unwrap().to_owned();
            set.after_removal(input["now"].as_i64().unwrap(), code)
        });
        assert_eq!(case["expected"]["set"], json!(set), "{}", case["id"]);
    }
}

/// A core whose file survives in memory, and whose saves can be made to fail.
struct Lab {
    dir: std::path::PathBuf,
    saved: Arc<Mutex<File>>,
    broken: Arc<AtomicBool>,
    core: Core,
    standing: Standing,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Lab {
    fn new(devices: &[&str]) -> Self {
        let dir = std::env::temp_dir().join(format!("mistl-codes-{:016x}", rand::random::<u64>()));
        let saved = Arc::new(Mutex::new(File::new("root")));
        let broken = Arc::new(AtomicBool::new(false));
        let core = Self::load(&dir, &saved, &broken);
        let standing = Standing {
            devices: devices.iter().map(ToString::to_string).collect(),
            revoked: String::new(),
            clean: true,
        };
        Self {
            dir,
            saved,
            broken,
            core,
            standing,
        }
    }

    fn load(dir: &std::path::Path, saved: &Arc<Mutex<File>>, broken: &Arc<AtomicBool>) -> Core {
        let service = Service::open(dir.join("escrow"), EscrowConfig::default()).unwrap();
        let service = Arc::new(service);
        let me = Arc::new(crate::identity::for_test());
        let mut mesh = Mesh::new(&service, me);
        Arc::get_mut(&mut mesh).unwrap().settle_for_test();
        *service.mesh.lock().unwrap() = Some(mesh);
        let (file, target, broken) = (lock(saved).clone(), saved.clone(), broken.clone());
        let save = move |file: &File| {
            anyhow::ensure!(!broken.load(Ordering::SeqCst), "disk full");
            // Through the bytes, as on a disk.
            *lock(&target) = File::parse(&to_bytes(file)?)?;
            Ok(())
        };
        Core::new(file, service, Box::new(save))
    }

    fn restart(&mut self) {
        self.core = Self::load(&self.dir, &self.saved, &self.broken);
    }

    /// The room is open, and there was time to find other providers.
    fn open(&mut self, room: &str) {
        self.core.opened(room).unwrap();
        let mesh = self.core.service().mesh.lock().unwrap().clone();
        mesh.unwrap().open_for_test(room);
    }

    fn receive(&mut self, did: &str, body: Body, now: i64) -> Result<Todo> {
        self.core.receive(did, body, &self.standing, now)
    }

    fn hello(&mut self, did: &str, at: Option<i64>, code: Option<&str>, now: i64) -> Todo {
        let code = code.map(str::to_owned);
        self.receive(did, Body::Hello { at, code }, now).unwrap()
    }

    /// `did` saved the current set and says so.
    fn confirm(&mut self, did: &str, now: i64) {
        let set = self.set();
        let todo = self.hello(did, Some(set.at), Some(&set.code), now);
        assert!(todo.replies.is_empty() && !todo.announce);
    }

    fn set(&self) -> CodeSet {
        self.core.set().unwrap().clone()
    }

    fn revoke(&mut self, did: &str) {
        self.standing.devices.retain(|known| known != did);
        self.standing.revoked.push_str(did);
        self.standing.clean = false;
    }

    fn tick(&mut self, now: i64) -> bool {
        self.core.tick(&self.standing, now).unwrap()
    }

    fn write(&self, code: &str, app: &str) -> Result<Keys> {
        write(self.core.service(), code, app)
    }

    fn check(&mut self, room: &str, slot: &str) -> Option<Option<String>> {
        let body = Body::Check {
            room: room.into(),
            slots: vec![slot.into()],
        };
        match self.receive("phone", body, T).unwrap().replies.pop()? {
            Body::Heads { heads, .. } => Some(heads[0].head.clone()),
            _ => panic!("unexpected answer"),
        }
    }
}

/// The next generation of the main slot of `app`.
pub(super) fn write(service: &Service, code: &str, app: &str) -> Result<Keys> {
    let keys = Master::derive(app, code).main();
    let room = auto_room(code);
    let repo = &service.repo;
    let old = repo.head(&room, &keys.slot);
    let (head, blob, manifest) = keys.seal(old.as_ref(), "test/1", b"data")?;
    let failed = |e: crate::escrow::protocol::Error| anyhow::anyhow!(e.code);
    let _reserved = repo.reserve(&room, &head, None, None).map_err(failed)?;
    repo.commit(&room, &head, &blob, &manifest)
        .map_err(failed)?;
    Ok(keys)
}

fn sealed(set: &CodeSet) -> Vec<bool> {
    set.previous.iter().map(|p| p.sealed).collect()
}

#[test]
fn removing_a_device_replaces_the_code_and_seals_the_old_vault() {
    let mut lab = Lab::new(&["phone", "laptop"]);
    let todo = lab.hello("phone", None, None, T);
    assert!(todo.announce && todo.replies == [Body::codes(&lab.set())]);
    let first = lab.set();
    let room = auto_room(&first.code);
    lab.core.opened(&room).unwrap();
    let keys = lab.write(&first.code, "tc-note").unwrap();
    lab.confirm("phone", T + 1);

    lab.revoke("laptop");
    // Saving fails: nothing is handed out, but the old vault is closed already.
    lab.broken.store(true, Ordering::SeqCst);
    let hello = Body::Hello {
        at: None,
        code: None,
    };
    assert!(lab.receive("phone", hello, T + 2).is_err());
    assert!(lab.write(&first.code, "tc-note").is_err());
    // As after a crash at this point.
    lab.broken.store(false, Ordering::SeqCst);
    lab.restart();
    assert!(lab.write(&first.code, "tc-books").is_err());
    let todo = lab.hello("phone", Some(first.at), Some(&first.code), T + 3);
    let second = lab.set();
    assert!(todo.announce && todo.replies == [Body::codes(&second)]);
    assert!(second.code != first.code && second.at > first.at);
    assert_eq!(second.previous.len(), 1);
    assert!(second.previous[0].code == first.code && second.previous[0].sealed);
    assert!(!lab.tick(T + 4), "replaced once");
    assert!(lab.core.rooms().contains(&room), "still readable");
    lab.write(&second.code, "tc-note").unwrap();

    let head = lab.core.service().repo.head(&room, &keys.slot).unwrap();
    assert_eq!(lab.check(&room, &keys.slot), Some(Some(head.hash())));
    let absent = "0".repeat(32);
    assert_eq!(
        lab.check(&room, &absent),
        None,
        "not open since the restart"
    );
    lab.open(&room);
    assert_eq!(lab.check(&room, &absent), Some(None));
    assert_eq!(
        lab.check(&format!("tce-{}", "0".repeat(24)), &keys.slot),
        None
    );
    // The new vault was never open here, so nothing is known to be missing.
    let current = auto_room(&second.code);
    assert_eq!(lab.check(&current, &"0".repeat(32)), None);
}

#[test]
fn a_vault_goes_30_days_after_every_device_left_it() {
    let mut lab = Lab::new(&["phone", "tablet", "laptop"]);
    lab.hello("phone", None, None, T);
    let first = lab.set();
    let room = auto_room(&first.code);
    lab.open(&room);
    let slot = lab.write(&first.code, "tc-note").unwrap().slot;
    lab.revoke("laptop");
    assert!(lab.tick(T + 1));
    let moved = |lab: &mut Lab, slot: &str| {
        let body = Body::Moved {
            room: room.clone(),
            slots: vec![slot.to_owned()],
        };
        lab.receive("phone", body, T + 2).unwrap();
    };
    lab.confirm("phone", T + 2);
    moved(&mut lab, &"0".repeat(32));
    lab.confirm("tablet", T + 2);
    assert!(!lab.tick(T + 40 * DAY), "a slot was not moved");
    moved(&mut lab, &slot);
    lab.standing.devices.push("late".into());
    assert!(!lab.tick(T + 80 * DAY), "a device does not know yet");
    lab.confirm("late", T + 80 * DAY);
    assert!(!lab.tick(T + 80 * DAY), "the 30 days start here");
    lab.restart();
    lab.open(&room);
    assert!(!lab.tick(T + 110 * DAY - 1));
    assert_eq!(lab.core.service().repo.status(&room).0, 1);
    assert!(lab.tick(T + 110 * DAY));
    assert!(lab.set().previous.is_empty());
    assert_eq!(lab.core.service().repo.status(&room).0, 0);
    assert!(!lab.core.rooms().contains(&room));
    assert!(lab.write(&first.code, "tc-note").is_err(), "stays closed");
}

#[test]
fn a_code_of_a_device_is_sealed_once_everybody_knows_it() {
    let mut lab = Lab::new(&["phone", "laptop"]);
    let own = generate_code();
    // The first code is taken over as it is.
    lab.hello("phone", None, Some(&own), T);
    assert!(lab.set().code == own);
    let other = generate_code();
    let todo = lab.hello("laptop", None, Some(&other), T + 1);
    assert!(todo.announce);
    assert_eq!(sealed(&lab.set()), [false]);
    lab.confirm("phone", T + 2);
    lab.confirm("laptop", T + 2);
    assert!(!lab.tick(T + 3), "its room was not open here yet");
    lab.core.opened(&auto_room(&other)).unwrap();
    lab.write(&other, "tc-note").unwrap();
    assert!(!lab.tick(T + 3), "no time to find other providers yet");
    lab.open(&auto_room(&other));
    assert!(lab.tick(T + 3));
    assert_eq!(sealed(&lab.set()), [true]);
    assert!(lab.write(&other, "tc-note").is_err());
    lab.write(&own, "tc-note").unwrap();
}

#[test]
fn a_root_from_a_backup_closes_the_vaults_it_knew() {
    let mut lab = Lab::new(&["phone"]);
    lab.hello("phone", None, None, T);
    let old = lab.set();
    let newer = generate_code();
    lab.hello("phone", Some(old.at + 10), Some(&newer), T + 1);
    let set = lab.set();
    assert!(set.at > old.at + 10 && set.code != newer && set.code != old.code);
    let expected = [(&newer, false), (&old.code, true)].map(|(code, sealed)| Previous {
        code: code.clone(),
        sealed,
    });
    assert!(set.previous == expected);
    assert!(lab.write(&old.code, "tc-note").is_err());
    lab.write(&newer, "tc-note").unwrap();
}

#[test]
fn hosted_rooms_are_limited_and_can_be_released() {
    let mut lab = Lab::new(&["phone", "laptop"]);
    let rooms = |from: usize, count: usize| Body::Host {
        rooms: (from..from + count)
            .map(|n| format!("tce-{n:024x}"))
            .collect(),
    };
    let accepted = |todo: Todo| todo.host.iter().filter(|(_, ok)| *ok).count();
    let todo = lab.receive("phone", rooms(0, 60), T).unwrap();
    assert_eq!(accepted(todo), 60);
    let todo = lab.receive("laptop", rooms(58, 10), T).unwrap();
    let states: Vec<_> = todo.host.iter().map(|(_, ok)| *ok).collect();
    assert_eq!(states, [[true; 6].as_slice(), &[false; 4]].concat());
    assert_eq!(lab.core.hosted().len(), 64);
    let shared = format!("tce-{:024x}", 58);
    assert_eq!(lab.core.hosted()[&shared].len(), 2);
    lab.restart();
    assert_eq!(lab.core.rooms().len(), 64);
    lab.core.release(&shared).unwrap();
    assert!(lab.core.release(&shared).is_err());
    let todo = lab.receive("laptop", rooms(70, 1), T).unwrap();
    assert_eq!(accepted(todo), 1);
}

#[test]
fn the_status_shows_no_code() {
    let mut lab = Lab::new(&["phone", "laptop"]);
    lab.hello("phone", None, None, T);
    lab.revoke("laptop");
    lab.tick(T + 1);
    lab.confirm("phone", T + 2);
    let status = lab.core.status();
    assert_eq!(status["received"][0]["current"], true);
    assert_eq!(status["previous"][0]["sealed"], true);
    assert!(!status.to_string().contains("tcv1-"));
}

#[test]
fn each_device_gets_60_messages_a_minute() {
    let mut rate = Rate::default();
    let taken = (0..100).filter(|n| rate.take("phone", T + n)).count();
    assert_eq!(taken, MAX_PER_MINUTE);
    assert!(rate.take("laptop", T + 100));
    assert!(rate.take("phone", T + 60_000));
    assert!(rate.take("phone", T - DAY), "the clock was set back");
}
