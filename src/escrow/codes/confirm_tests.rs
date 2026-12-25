//! Earlier vaults are only sealed and deleted once every provider confirmed the
//! newest heads. Two providers with made-up data, whose messages can be held back.

use std::collections::VecDeque;
use std::time::Duration;

use serde_json::json;

use super::tests::write;
use super::*;
use crate::config::EscrowConfig;
use crate::escrow::mesh::Mesh;
use crate::escrow::mesh::tests::{Queue, Sources, deliver_in, node_in, scratch};
use crate::escrow::vault::{auto_room, generate_code};

const DAY: i64 = 86_400_000;

/// A root whose only device brought in `code`, and another provider of its room.
struct Lab {
    queue: Queue,
    sources: Sources,
    dirs: [std::path::PathBuf; 2],
    saved: Arc<Mutex<File>>,
    core: Core,
    mesh: Arc<Mesh>,
    other: Arc<Service>,
    other_mesh: Arc<Mesh>,
    code: String,
    room: String,
    standing: Standing,
}

impl Drop for Lab {
    fn drop(&mut self) {
        for dir in &self.dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn core(saved: &Arc<Mutex<File>>, service: Arc<Service>) -> Core {
    let (file, target) = (lock(saved).clone(), saved.clone());
    let save = move |file: &File| {
        *lock(&target) = File::parse(&to_bytes(file)?)?;
        Ok(())
    };
    Core::new(file, service, Box::new(save))
}

impl Lab {
    fn new() -> Self {
        let (queue, sources) = (Queue::default(), Sources::default());
        let cfg = EscrowConfig::default;
        let (dir, service, mesh) = node_in(scratch(), &queue, cfg(), &sources, true);
        let (other_dir, other, other_mesh) = node_in(scratch(), &queue, cfg(), &sources, true);
        let saved = Arc::new(Mutex::new(File::new("root")));
        let code = generate_code();
        let room = auto_room(&code);
        other_mesh.open_for_test(&room);
        let mut lab = Self {
            core: core(&saved, service),
            dirs: [dir, other_dir],
            standing: Standing {
                devices: vec!["phone".into()],
                revoked: String::new(),
                clean: true,
            },
            queue,
            sources,
            saved,
            mesh,
            other,
            other_mesh,
            code,
            room,
        };
        lab.hello(None, None);
        let code = lab.code.clone();
        lab.hello(None, Some(&code));
        lab.open();
        lab.confirm();
        lab
    }

    fn open(&mut self) {
        self.core.opened(&self.room).unwrap();
        self.mesh.open_for_test(&self.room);
    }

    fn restart(&mut self) {
        let (dir, cfg) = (self.dirs[0].clone(), EscrowConfig::default());
        let (_, service, mesh) = node_in(dir, &self.queue, cfg, &self.sources, true);
        self.core = core(&self.saved, service);
        self.mesh = mesh;
        self.open();
    }

    fn receive(&mut self, body: Body) -> Todo {
        let todo = self.core.receive("phone", body, &self.standing, now());
        todo.unwrap()
    }

    fn hello(&mut self, at: Option<i64>, code: Option<&str>) {
        let code = code.map(str::to_owned);
        self.receive(Body::Hello { at, code });
    }

    /// The device has the current set.
    fn confirm(&mut self) {
        let set = self.core.set().unwrap().clone();
        self.hello(Some(set.at), Some(&set.code));
    }

    /// Both providers say hello. Returns the messages of the kinds in `hold`.
    async fn connect(&self, hold: &[&str]) -> VecDeque<(String, String, Vec<u8>)> {
        // Later than whatever a tick just started to wait for.
        tokio::time::sleep(Duration::from_millis(3)).await;
        let (a, b) = (&self.mesh, &self.other_mesh);
        a.hello(&self.room, Some(&b.node())).await;
        b.hello(&self.room, Some(&a.node())).await;
        deliver_in(&self.room, &self.queue, &[a, b], hold).await
    }

    async fn deliver(&self, late: VecDeque<(String, String, Vec<u8>)>) {
        self.queue.lock().unwrap().extend(late);
        let nodes = [&self.mesh, &self.other_mesh];
        deliver_in(&self.room, &self.queue, &nodes, &[]).await;
    }

    fn tick(&mut self, now: i64) {
        self.core.tick(&self.standing, now).unwrap();
    }

    /// Ticks now; whether the vault is sealed.
    fn sealed(&mut self) -> bool {
        self.tick(now());
        let sealed = self.core.set().unwrap().previous[0].sealed;
        let frozen = self.core.service().repo.frozen_heads(&self.room).is_some();
        assert_eq!(sealed, frozen);
        sealed
    }

    /// Removes a device that knew all codes, and lets the others follow.
    fn remove_device(&mut self) {
        self.standing.revoked.push_str("laptop");
        self.standing.clean = false;
        self.tick(now());
        assert!(write(self.core.service(), &self.code, "tc-books").is_err());
        self.confirm();
    }

    fn moved(&mut self, slot: &str) {
        let (room, slots) = (self.room.clone(), vec![slot.to_owned()]);
        self.receive(Body::Moved { room, slots });
    }

    /// Whether the vault is still there.
    fn kept(&self) -> bool {
        self.core.rooms().contains(&self.room)
    }

    /// The answer about a slot, if there was any.
    fn check(&mut self, slot: &str) -> Option<Option<String>> {
        let (room, slots) = (self.room.clone(), vec![slot.to_owned()]);
        match self.receive(Body::Check { room, slots }).replies.pop()? {
            Body::Heads { heads, .. } => Some(heads[0].head.clone()),
            _ => panic!("unexpected answer"),
        }
    }

    fn reason(&self) -> serde_json::Value {
        self.core.status()["previous"][0]["unconfirmed"].clone()
    }

    fn seq(&self, slot: &str) -> Option<u64> {
        let head = self.core.service().repo.head(&self.room, slot);
        head.map(|head| head.seq)
    }
}

#[tokio::test]
async fn a_late_head_delays_sealing_and_is_kept() {
    let mut lab = Lab::new();
    let slot = write(&lab.other, &lab.code, "tc-note").unwrap().slot;
    assert_eq!(lab.connect(&[]).await.len(), 0);
    assert_eq!(lab.seq(&slot), Some(1));
    write(&lab.other, &lab.code, "tc-note").unwrap();
    assert!(!lab.sealed(), "heard before the device had left only");
    let late = lab.connect(&["head"]).await;
    assert_eq!(late.len(), 1);
    assert!(!lab.sealed());
    assert_eq!(
        lab.reason(),
        "a provider has a version that is not known here"
    );
    lab.deliver(late).await;
    assert!(lab.sealed());
    assert_eq!(lab.seq(&slot), Some(2));
    assert!(write(lab.core.service(), &lab.code, "tc-note").is_err());
}

#[tokio::test]
async fn an_incomplete_list_delays_sealing_and_answers() {
    let mut lab = Lab::new();
    lab.connect(&[]).await;
    let slot = write(&lab.other, &lab.code, "tc-note").unwrap().slot;
    lab.sealed();
    let late = lab.connect(&["index"]).await;
    assert!(!lab.sealed());
    assert_eq!(lab.reason(), "the list of a provider is incomplete");
    assert_eq!(lab.check(&slot), None);
    lab.deliver(late).await;
    let head = lab.other.repo.head(&lab.room, &slot).unwrap().hash();
    assert_eq!(lab.check(&slot), Some(Some(head)));
    assert_eq!(lab.check(&"0".repeat(32)), Some(None));
    assert!(lab.sealed());
}

#[tokio::test]
async fn a_provider_that_left_delays_sealing_even_after_a_restart() {
    let mut lab = Lab::new();
    lab.connect(&[]).await;
    lab.sealed();
    lab.connect(&[]).await;
    lab.mesh.silence_for_test(&lab.room);
    // Written while nobody was connected.
    let slot = write(&lab.other, &lab.code, "tc-note").unwrap().slot;
    assert!(!lab.sealed());
    assert_eq!(lab.reason(), "a provider is not connected");
    assert_eq!(lab.check(&slot), None);

    lab.restart();
    assert!(!lab.sealed(), "met before the restart");
    assert_eq!(lab.reason(), "a provider is not connected");
    assert_eq!(lab.check(&slot), None);
    lab.connect(&[]).await;
    assert!(lab.sealed());
    assert_eq!(lab.seq(&slot), Some(1));
}

#[tokio::test]
async fn a_conflict_delays_sealing_until_the_next_write() {
    let mut lab = Lab::new();
    lab.connect(&[]).await;
    let slot = write(&lab.other, &lab.code, "tc-note").unwrap().slot;
    write(lab.core.service(), &lab.code, "tc-note").unwrap();
    lab.sealed();
    lab.connect(&[]).await;
    assert!(!lab.sealed());
    assert_eq!(lab.reason(), "providers have conflicting versions");
    // The conflict itself is only in memory; the lists still differ.
    lab.restart();
    lab.sealed();
    lab.connect(&["head"]).await;
    assert!(!lab.sealed());
    write(lab.core.service(), &lab.code, "tc-note").unwrap();
    lab.mesh.superseded(&lab.room, &slot);
    lab.connect(&[]).await;
    lab.connect(&[]).await;
    assert!(lab.sealed());
    assert_eq!(lab.seq(&slot), Some(2));
}

#[tokio::test]
async fn a_removal_closes_the_vault_at_once_and_unknown_slots_keep_it() {
    let mut lab = Lab::new();
    lab.connect(&[]).await;
    lab.tick(now());
    let slot = write(&lab.other, &lab.code, "tc-note").unwrap().slot;
    lab.mesh.silence_for_test(&lab.room);
    lab.remove_device();
    // Nothing is known here, so nothing is left to be moved.
    lab.tick(now());
    lab.tick(now() + 31 * DAY);
    lab.tick(now() + 62 * DAY);
    assert!(lab.kept());
    assert_eq!(lab.check(&slot), None);
    // Too late for the read-only vault, but no reason to forget it either.
    lab.restart();
    lab.tick(now());
    lab.connect(&[]).await;
    assert_eq!(lab.seq(&slot), None);
    lab.tick(now());
    lab.tick(now() + 31 * DAY);
    assert!(lab.kept());
    assert_eq!(lab.check(&slot), None);
    assert_eq!(lab.check(&"0".repeat(32)), Some(None));
}

#[tokio::test]
async fn a_vault_is_deleted_only_while_every_provider_confirms_it() {
    let mut lab = Lab::new();
    let slot = write(&lab.other, &lab.code, "tc-note").unwrap().slot;
    lab.connect(&[]).await;
    lab.remove_device();
    lab.moved(&slot);
    lab.tick(now());
    lab.mesh.silence_for_test(&lab.room);
    lab.tick(now());
    lab.tick(now() + 31 * DAY);
    assert_eq!(
        lab.core.status()["previous"][0]["unused_since"],
        json!(null)
    );
    lab.connect(&[]).await;
    let start = now();
    lab.tick(start);
    lab.tick(start + 30 * DAY - 1);
    assert!(lab.kept(), "the 30 days start with the confirmation");
    lab.mesh.silence_for_test(&lab.room);
    lab.tick(start + 31 * DAY);
    assert!(lab.kept(), "the provider is away at the end");
    // Somebody with the old code wrote to the other provider.
    write(&lab.other, &lab.code, "tc-note").unwrap();
    lab.connect(&[]).await;
    lab.tick(start + 31 * DAY);
    assert!(lab.kept(), "a newer version exists");
    assert_eq!(lab.seq(&slot), Some(1));
}

#[tokio::test]
async fn a_confirmed_vault_is_deleted_after_30_days() {
    let mut lab = Lab::new();
    let slot = write(&lab.other, &lab.code, "tc-note").unwrap().slot;
    lab.connect(&[]).await;
    lab.remove_device();
    lab.moved(&slot);
    lab.tick(now());
    lab.connect(&[]).await;
    let start = now();
    lab.tick(start);
    lab.tick(start + 30 * DAY);
    assert!(!lab.kept());
    assert_eq!(lab.seq(&slot), None);
}

#[tokio::test]
async fn files_without_providers_confirm_nothing() {
    let mut lab = Lab::new();
    let mut old: serde_json::Value =
        serde_json::from_slice(&to_bytes(&lock(&lab.saved)).unwrap()).unwrap();
    old.as_object_mut().unwrap().remove("providers").unwrap();
    *lock(&lab.saved) = File::parse(old.to_string().as_bytes()).unwrap();
    lab.restart();
    lab.sealed();
    lab.connect(&[]).await;
    assert!(!lab.sealed());
    assert_eq!(lab.reason(), "the providers of this room are not known");
    assert_eq!(lab.check(&"0".repeat(32)), None);
    lab.remove_device();
    lab.tick(now());
    lab.tick(now() + 31 * DAY);
    assert!(lab.kept());
}
