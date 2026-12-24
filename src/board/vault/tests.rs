use std::path::Path;

use super::*;
use crate::board::Who;
use crate::identity;

const NET: &str = "0123456789abcdef0123456789abcdef";
const CODE: &str = "tcv1-aaaaaaaaaaaaaaaaaaaaaaaaaa";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("mistl-board-vault-{}", super::super::fresh_id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A daemon's board that uses the test's vault.
struct Daemon {
    service: Arc<Service>,
    session: Session,
    who: Who,
}

impl Daemon {
    async fn new(dir: &Path, name: &str) -> Self {
        Self::with_identity(dir, name, Arc::new(identity::for_test())).await
    }

    async fn with_identity(dir: &Path, name: &str, identity: Arc<identity::Identity>) -> Self {
        let service = Service::open(dir.join(name), identity).unwrap();
        let who = service.agent_for_test("dev").await;
        Self {
            service,
            session: Session::new(CODE.into()).await.unwrap(),
            who,
        }
    }

    async fn post(&self, channel: &str, body: &str) -> String {
        self.service
            .post_for_test(&self.who, channel, body, false)
            .await
    }

    async fn sync_in(&mut self, slots: &Vault, scope: &Scope) -> Reports {
        exchange(&self.service, slots, &mut self.session, scope)
            .await
            .unwrap()
    }

    /// Sync the channels shared with the test network.
    async fn sync(&mut self, slots: &Vault) -> Reports {
        self.sync_in(slots, &Scope::Net(NET.into())).await
    }

    async fn shared(dir: &Path, name: &str) -> Self {
        let daemon = Self::new(dir, name).await;
        daemon.service.share_for_test("dev", NET).await;
        daemon
    }

    async fn bodies(&self, channel: &'static str) -> Vec<String> {
        self.service
            .with(move |board| {
                let mut bodies = Vec::new();
                let mut after = 0;
                loop {
                    let (posts, seq) = board.since(Some(after), Some(channel));
                    if posts.is_empty() {
                        return bodies;
                    }
                    bodies.extend(posts.iter().map(|p| p["body"].as_str().unwrap().to_owned()));
                    after = seq;
                }
            })
            .await
            .unwrap()
    }
}

/// Saved and unsaved posts of a channel without problems.
fn counts(reports: &Reports, channel: &str) -> (u64, u64) {
    let report = &reports[channel];
    assert_eq!(report.problem, None);
    (report.saved, report.unsaved)
}

async fn log_of(daemon: &Daemon) -> String {
    daemon.service.with(|board| board.own_log()).await.unwrap()
}

#[tokio::test]
async fn members_find_shared_posts_whose_author_is_gone() {
    let dir = Scratch::new();
    let slots = Vault::for_test(dir.0.join("escrow")).await;
    let mut a = Daemon::shared(&dir.0, "a").await;
    let task = a
        .service
        .post_with_meta_for_test(
            &a.who,
            "dev",
            "task",
            true,
            [("repo".into(), "mistl".into())].into(),
        )
        .await;
    a.post("dev", "two").await;
    a.post("notes", "private").await;
    let reports = a.sync(&slots).await;
    assert_eq!(counts(&reports, "dev"), (2, 0));
    assert!(!reports.contains_key("notes"));
    drop(a);

    let mut b = Daemon::shared(&dir.0, "b").await;
    assert_eq!(counts(&b.sync(&slots).await, "dev"), (2, 0));
    assert_eq!(b.bodies("dev").await, ["task", "two"]);
    // Ids and signatures are those of the original.
    assert_eq!(
        b.service
            .with(move |board| board.task(&task).unwrap().entry.post.meta["repo"].clone())
            .await
            .unwrap(),
        "mistl",
    );
    b.post("dev", "three").await;
    assert_eq!(counts(&b.sync(&slots).await, "dev"), (3, 0));

    let mut c = Daemon::shared(&dir.0, "c").await;
    c.sync(&slots).await;
    assert_eq!(c.bodies("dev").await, ["task", "two", "three"]);
    // Nothing new: nothing is written.
    let keys = c.session.index(&Scope::Net(NET.into()), "dev");
    let version = slots.version(&keys);
    c.sync(&slots).await;
    assert_eq!(slots.version(&keys), version);

    // A member that does not share the channel, and the keys of others.
    let mut d = Daemon::new(&dir.0, "d").await;
    assert!(d.sync(&slots).await.is_empty());
    let mut e = Daemon::shared(&dir.0, "e").await;
    e.session = Session::new("another dummy".into()).await.unwrap();
    e.sync(&slots).await;
    assert!(d.bodies("dev").await.is_empty() && e.bodies("dev").await.is_empty());
}

#[tokio::test]
async fn backups_and_shared_channels_never_mix() {
    let dir = Scratch::new();
    let slots = Vault::for_test(dir.0.join("escrow")).await;
    let mut a = Daemon::new(&dir.0, "a").await;
    a.post("notes", "mine").await;
    a.post("dev", "before sharing").await;
    let reports = a.sync_in(&slots, &Scope::Own).await;
    assert_eq!(counts(&reports, "notes"), (1, 0));
    assert_eq!(counts(&reports, "dev"), (1, 0));

    // Once shared, it belongs to the network, also after `unshare`.
    a.service.share_for_test("dev", NET).await;
    a.post("dev", "for the team").await;
    a.sync_in(&slots, &Scope::Own).await;
    let unshare = a.service.with(|board| board.state.unshare("dev")).await;
    unshare.unwrap().unwrap();
    a.sync_in(&slots, &Scope::Own).await;
    assert!(a.sync(&slots).await.is_empty());

    let mut b = Daemon::new(&dir.0, "b").await;
    b.sync_in(&slots, &Scope::Own).await;
    assert_eq!(b.bodies("notes").await, ["mine"]);
    assert_eq!(b.bodies("dev").await, ["before sharing"]);

    // A backup cannot put posts into a channel that is shared here.
    let mut c = Daemon::shared(&dir.0, "c").await;
    c.sync_in(&slots, &Scope::Own).await;
    assert_eq!(c.bodies("notes").await, ["mine"]);
    assert!(c.bodies("dev").await.is_empty());
}

#[tokio::test]
async fn long_logs_span_segments_and_only_the_last_is_rewritten() {
    let dir = Scratch::new();
    let slots = Vault::for_test(dir.0.join("escrow")).await;
    let mut a = Daemon::shared(&dir.0, "a").await;
    for n in 1..=SEGMENT + 2 {
        a.post("dev", &n.to_string()).await;
    }
    assert_eq!(counts(&a.sync(&slots).await, "dev"), (SEGMENT + 2, 0));
    let log = log_of(&a).await;
    let index = a.session.index(&Scope::Net(NET.into()), "dev");
    let versions = |session: &Session| {
        [0, 1].map(|number| {
            slots
                .version(&session.segment("dev", &log, number))
                .unwrap()
        })
    };
    let before = (slots.version(&index), versions(&a.session));
    a.post("dev", "last").await;
    assert_eq!(counts(&a.sync(&slots).await, "dev"), (SEGMENT + 3, 0));
    let after = (slots.version(&index), versions(&a.session));
    assert_eq!((&before.0, &before.1[0]), (&after.0, &after.1[0]));
    assert_ne!(before.1[1], after.1[1]);

    let mut b = Daemon::shared(&dir.0, "b").await;
    b.sync(&slots).await;
    assert_eq!(b.bodies("dev").await, a.bodies("dev").await);
}

#[tokio::test]
async fn others_save_a_log_only_if_its_author_does_not() {
    let dir = Scratch::new();
    let slots = Vault::for_test(dir.0.join("escrow")).await;
    let a = Daemon::shared(&dir.0, "a").await;
    a.post("dev", "one").await;
    let mut b = Daemon::shared(&dir.0, "b").await;
    let log = log_of(&a).await;
    let posts = a
        .service
        .with(move |board| board.section("dev", &log, 1, 1));
    // Received over AgentNet.
    let values = [serde_json::to_value(&posts.await.unwrap()[0]).unwrap()];
    let received = b
        .service
        .with(move |board| board.ingest(NET, "dev", &values));
    assert_eq!(received.await.unwrap().unwrap().applied, 1);
    assert_eq!(counts(&b.sync(&slots).await, "dev"), (0, 1));
    b.session.patience = Duration::ZERO;
    assert_eq!(counts(&b.sync(&slots).await, "dev"), (1, 0));
    let mut c = Daemon::shared(&dir.0, "c").await;
    c.sync(&slots).await;
    assert_eq!(c.bodies("dev").await, ["one"]);
}

#[tokio::test]
async fn damage_in_the_vault_is_not_restored_and_gets_repaired() {
    let dir = Scratch::new();
    let slots = Vault::for_test(dir.0.join("escrow")).await;
    let mut a = Daemon::shared(&dir.0, "a").await;
    a.post("dev", "one").await;
    a.post("dev", "two").await;
    a.sync(&slots).await;
    let keys = a.session.segment("dev", &log_of(&a).await, 0);
    let rewrite = async |change: fn(&mut Vec<Value>)| {
        let slot = slots.get(&keys).await.unwrap();
        let Content::Data(data) = &slot.content else {
            panic!("expected data");
        };
        let mut segment: Segment<Value> = serde_json::from_slice(data).unwrap();
        change(&mut segment.posts);
        let data = serde_json::to_vec(&segment).unwrap();
        slots
            .put(&keys, &slot, SEGMENT_SCHEMA, &data)
            .await
            .unwrap();
        // The replaced version cannot be written over again.
        assert!(
            slots
                .put(&keys, &slot, SEGMENT_SCHEMA, &data)
                .await
                .is_err()
        );
    };
    rewrite(|posts| posts[1]["body"] = json!("changed")).await;
    let mut b = Daemon::shared(&dir.0, "b").await;
    b.sync(&slots).await;
    assert_eq!(b.bodies("dev").await, ["one"]);

    rewrite(|posts| posts.truncate(1)).await;
    b.sync(&slots).await;
    assert_eq!(b.bodies("dev").await, ["one"]);
    assert_eq!(counts(&a.sync(&slots).await, "dev"), (2, 0));
    b.sync(&slots).await;
    assert_eq!(b.bodies("dev").await, ["one", "two"]);
}

#[tokio::test]
async fn a_daemon_that_lost_its_posts_does_not_continue_the_old_log() {
    let dir = Scratch::new();
    let slots = Vault::for_test(dir.0.join("escrow")).await;
    let identity = Arc::new(identity::for_test());
    let mut old = Daemon::with_identity(&dir.0, "old", identity.clone()).await;
    old.service.share_for_test("dev", NET).await;
    old.post("dev", "one").await;
    old.sync(&slots).await;
    old.post("dev", "known to peers only").await;

    let mut new = Daemon::with_identity(&dir.0, "new", identity.clone()).await;
    new.service.share_for_test("dev", NET).await;
    new.sync(&slots).await;
    drop(new);
    let new = Daemon::with_identity(&dir.0, "new", identity).await;
    new.post("dev", "two").await;
    let scope = Scope::Net(NET.into());
    let channels = new.service.with(move |board| board.channels(&scope)).await;
    let heads: Vec<u64> = channels.unwrap()["dev"].values().copied().collect();
    assert_eq!(heads, [1, 1]);
}

#[tokio::test]
async fn settings_never_replace_a_code() {
    assert!(choose(Saved::default(), Some("tcv1-x")).await.is_err());
    let new = choose(Saved::default(), None).await.unwrap();
    assert!(vault::parse_code(&new.code).is_some());
    let saved = choose(Saved::default(), Some(CODE)).await.unwrap();
    assert!(saved.enabled && saved.room.starts_with("tce-"));
    assert!(choose(saved.clone(), Some(&new.code)).await.is_err());
    let off = Saved {
        enabled: false,
        ..saved
    };
    let again = choose(off.clone(), None).await.unwrap();
    assert!(again.enabled && again.code == CODE && again.room == off.room);

    let dir = Scratch::new();
    let archive = Archive::new(dir.0.clone());
    archive.save(&again).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.0.join(FILE)).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
    }
}
