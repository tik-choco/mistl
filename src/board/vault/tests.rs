use std::path::Path;

use super::*;
use crate::board::Who;
use crate::identity;

const NET: &str = "0123456789abcdef0123456789abcdef";
const OTHER_NET: &str = "fedcba9876543210fedcba9876543210";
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

    async fn sync(&mut self, slots: &Vault) -> Report {
        exchange(&self.service, slots, &mut self.session, &mut true, false)
            .await
            .unwrap()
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

    async fn net(&self, channel: &'static str) -> Option<(String, bool)> {
        self.service
            .with(move |board| {
                let share = board.state.shares().get(channel)?;
                Some((share.net.clone(), share.active))
            })
            .await
            .unwrap()
    }
}

fn counts(report: &Report) -> (u64, u64, u64, usize) {
    assert_eq!(report.problem, None);
    (
        report.saved,
        report.unsaved,
        report.unavailable,
        report.restored,
    )
}

#[tokio::test]
async fn a_new_daemon_restores_the_board_and_both_keep_adding() {
    let dir = Scratch::new();
    let slots = Vault::for_test(dir.0.join("escrow")).await;
    let mut a = Daemon::new(&dir.0, "a").await;
    let task = a.service.post_for_test(&a.who, "dev", "task", true).await;
    a.post("notes", "one").await;
    a.post("dev", "two").await;
    assert_eq!(counts(&a.sync(&slots).await), (3, 0, 0, 0));

    let mut b = Daemon::new(&dir.0, "b").await;
    b.post("dev", "three").await;
    assert_eq!(counts(&b.sync(&slots).await), (4, 0, 0, 3));
    assert_eq!(b.bodies("notes").await, ["one"]);
    // Ids and signatures are those of the original.
    let found = b.service.with(move |board| board.task(&task).is_ok()).await;
    assert!(found.unwrap());

    a.post("dev", "four").await;
    assert_eq!(counts(&a.sync(&slots).await), (5, 0, 0, 1));
    assert_eq!(counts(&b.sync(&slots).await), (5, 0, 0, 1));
    let mut bodies = (a.bodies("dev").await, b.bodies("dev").await);
    bodies.0.sort();
    bodies.1.sort();
    assert_eq!(bodies.0, ["four", "task", "three", "two"]);
    assert_eq!(bodies.0, bodies.1);

    // Nothing new: nothing is written.
    let version = slots.version(&a.session.master.main());
    assert_eq!(counts(&a.sync(&slots).await), (5, 0, 0, 0));
    assert_eq!(slots.version(&a.session.master.main()), version);

    // Another code sees nothing of it.
    let mut other = Daemon::new(&dir.0, "other").await;
    other.session = Session::new("tcv1-bbbbbbbbbbbbbbbbbbbbbbbbba".into())
        .await
        .unwrap();
    assert_eq!(counts(&other.sync(&slots).await), (0, 0, 0, 0));
}

#[tokio::test]
async fn long_logs_span_segments_and_only_the_last_is_rewritten() {
    let dir = Scratch::new();
    let slots = Vault::for_test(dir.0.join("escrow")).await;
    let mut a = Daemon::new(&dir.0, "a").await;
    for n in 1..=SEGMENT + 2 {
        a.post("dev", &n.to_string()).await;
    }
    assert_eq!(counts(&a.sync(&slots).await), (SEGMENT + 2, 0, 0, 0));
    let holding = a.service.with(|board| board.holding("dev")).await.unwrap();
    let log = holding.heads.keys().next().unwrap().clone();
    let versions = |session: &Session| {
        [0, 1].map(|number| {
            slots
                .version(&session.segment("dev", &log, number))
                .unwrap()
        })
    };
    let before = versions(&a.session);
    a.post("dev", "last").await;
    assert_eq!(a.sync(&slots).await.saved, SEGMENT + 3);
    let after = versions(&a.session);
    assert_eq!(before[0], after[0]);
    assert_ne!(before[1], after[1]);

    let mut b = Daemon::new(&dir.0, "b").await;
    assert_eq!(b.sync(&slots).await.restored as u64, SEGMENT + 3);
    assert_eq!(b.bodies("dev").await, a.bodies("dev").await);
}

#[tokio::test]
async fn a_shorter_copy_in_the_vault_is_repaired_and_never_replaces_a_longer_one() {
    let dir = Scratch::new();
    let slots = Vault::for_test(dir.0.join("escrow")).await;
    let mut a = Daemon::new(&dir.0, "a").await;
    a.post("dev", "one").await;
    a.sync(&slots).await;
    let mut b = Daemon::new(&dir.0, "b").await;
    b.sync(&slots).await;
    a.post("dev", "two").await;
    a.sync(&slots).await;
    let holding = a.service.with(|board| board.holding("dev")).await.unwrap();
    let log = holding.heads.keys().next().unwrap().clone();
    let keys = a.session.segment("dev", &log, 0);
    let version = slots.version(&keys);

    // `b` holds less than the segment and must leave it alone.
    save_log(&b.service, &slots, &mut b.session, "dev", &log, 1, 1)
        .await
        .unwrap();
    assert_eq!(slots.version(&keys), version);

    // A daemon that missed a write put back an older state.
    let slot = slots.get(&keys).await.unwrap();
    let one = b
        .service
        .with({
            let log = log.clone();
            move |board| board.section("dev", &log, 1, 1)
        })
        .await
        .unwrap();
    let data = serde_json::to_vec(&Segment { posts: one }).unwrap();
    slots
        .put(&keys, &slot, SEGMENT_SCHEMA, &data)
        .await
        .unwrap();
    // The stale view cannot be written again.
    assert!(
        slots
            .put(&keys, &slot, SEGMENT_SCHEMA, &data)
            .await
            .is_err()
    );
    assert_eq!(counts(&b.sync(&slots).await), (1, 0, 1, 0));
    assert_eq!(counts(&a.sync(&slots).await), (2, 0, 0, 0));
    assert_eq!(counts(&b.sync(&slots).await), (2, 0, 0, 1));
}

#[tokio::test]
async fn channels_stay_with_their_network() {
    let dir = Scratch::new();
    let slots = Vault::for_test(dir.0.join("escrow")).await;
    let mut a = Daemon::new(&dir.0, "a").await;
    a.post("team", "from a").await;
    a.sync(&slots).await;
    a.service.share_for_test("team", NET).await;
    assert_eq!(a.sync(&slots).await.conflicts, [""; 0]);

    // Restored, but not shared until the operator says so.
    let mut b = Daemon::new(&dir.0, "b").await;
    b.sync(&slots).await;
    assert_eq!(b.bodies("team").await, ["from a"]);
    assert_eq!(b.net("team").await, Some((NET.into(), false)));

    // A private channel that only has the same name.
    let mut c = Daemon::new(&dir.0, "c").await;
    c.post("team", "private").await;
    let report = c.sync(&slots).await;
    assert_eq!(report.conflicts, ["team"]);
    assert_eq!((report.saved, report.unsaved, report.restored), (0, 1, 0));
    assert_eq!(c.net("team").await, None);
    a.sync(&slots).await;
    assert_eq!(a.bodies("team").await, ["from a"]);

    let mut d = Daemon::new(&dir.0, "d").await;
    d.service.share_for_test("team", OTHER_NET).await;
    assert_eq!(d.sync(&slots).await.conflicts, ["team"]);
    assert!(d.bodies("team").await.is_empty());

    // Sharing it with the same network is the operator's consent.
    c.service.share_for_test("team", NET).await;
    assert_eq!(counts(&c.sync(&slots).await), (2, 0, 0, 1));
}

#[tokio::test]
async fn altered_posts_are_not_restored() {
    let dir = Scratch::new();
    let slots = Vault::for_test(dir.0.join("escrow")).await;
    let mut a = Daemon::new(&dir.0, "a").await;
    a.post("dev", "one").await;
    a.post("dev", "two").await;
    a.sync(&slots).await;
    let holding = a.service.with(|board| board.holding("dev")).await.unwrap();
    let log = holding.heads.keys().next().unwrap().clone();
    let keys = a.session.segment("dev", &log, 0);
    let slot = slots.get(&keys).await.unwrap();
    let Content::Data(data) = &slot.content else {
        panic!("expected data");
    };
    let mut segment: Segment<Value> = serde_json::from_slice(data).unwrap();
    segment.posts[1]["body"] = json!("changed");
    let data = serde_json::to_vec(&segment).unwrap();
    slots
        .put(&keys, &slot, SEGMENT_SCHEMA, &data)
        .await
        .unwrap();
    let mut b = Daemon::new(&dir.0, "b").await;
    let report = b.sync(&slots).await;
    assert_eq!((report.restored, report.unavailable), (1, 1));
    assert_eq!(b.bodies("dev").await, ["one"]);
}

#[tokio::test]
async fn a_daemon_that_lost_its_posts_does_not_continue_the_old_log() {
    let dir = Scratch::new();
    let slots = Vault::for_test(dir.0.join("escrow")).await;
    let identity = Arc::new(identity::for_test());
    let mut old = Daemon::with_identity(&dir.0, "old", identity.clone()).await;
    old.post("dev", "one").await;
    old.sync(&slots).await;
    old.post("dev", "known to peers only").await;

    let mut new = Daemon::with_identity(&dir.0, "new", identity.clone()).await;
    assert_eq!(new.sync(&slots).await.restored, 1);
    drop(new);
    let new = Daemon::with_identity(&dir.0, "new", identity).await;
    new.post("dev", "two").await;
    let holding = new.service.with(|board| board.holding("dev")).await;
    let heads: Vec<u64> = holding.unwrap().heads.into_values().collect();
    assert_eq!(heads, [1, 1]);
}

#[tokio::test]
async fn an_existing_vault_is_not_started_over_without_other_providers() {
    let dir = Scratch::new();
    let slots = Vault::for_test(dir.0.join("escrow")).await;
    let a = &mut Daemon::new(&dir.0, "a").await;
    a.post("dev", "one").await;
    let mut established = false;
    let report = exchange(&a.service, &slots, &mut a.session, &mut established, false)
        .await
        .unwrap();
    assert!(report.problem.unwrap().contains("--rebuild"));
    assert_eq!((report.saved, report.unsaved, established), (0, 1, false));
    assert!(slots.version(&a.session.master.main()).is_none());
}

#[tokio::test]
async fn settings_never_replace_a_code() {
    let on = |saved: Saved, code: Option<&str>, new: bool| {
        let args = Args {
            code: code.map(str::to_owned),
            new,
            ..Default::default()
        };
        async move { choose(saved, &args).await }
    };
    assert!(on(Saved::default(), None, false).await.is_err());
    assert!(on(Saved::default(), Some("tcv1-x"), false).await.is_err());
    let saved = on(Saved::default(), Some(CODE), false).await.unwrap();
    assert!(saved.enabled && !saved.established && saved.room.starts_with("tce-"));
    assert!(on(saved.clone(), None, true).await.is_err());
    let off = Saved {
        enabled: false,
        established: true,
        ..saved
    };
    let again = on(off.clone(), None, false).await.unwrap();
    assert!(again.enabled && again.established && again.code == CODE && again.room == off.room);
    assert!(on(Saved::default(), None, true).await.unwrap().established);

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
