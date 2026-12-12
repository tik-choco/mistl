use std::cell::RefCell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use super::post::{Kind, MAX_BODY_BYTES};
use super::semantic::Vectors;
use super::state::MAX_SESSIONS;
use super::store::{POSTS, SINCE_BATCH};
use super::*;
use crate::identity::{self, Identity};

const NET: &str = "0123456789abcdef0123456789abcdef";

struct Scratch {
    dir: PathBuf,
    identity: Arc<Identity>,
}

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("mistl-board-{}", fresh_id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self {
            dir,
            identity: Arc::new(identity::for_test()),
        }
    }

    fn open(&self) -> Board {
        Board::open(self.dir.clone(), self.identity.clone()).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn key(name: &str) -> String {
    format!("{name:->40}")
}

fn agent(board: &mut Board, name: &str) -> Who {
    let session = board.state.register(name, &key(name)).unwrap();
    board
        .state
        .authenticate(session["token"].as_str().unwrap())
        .unwrap()
}

fn post(board: &mut Board, who: &Who, channel: &str, body: &str) -> String {
    id(&board.post(who, Kind::Post, channel, body).unwrap())
}

fn reply(board: &mut Board, who: &Who, to: &str, body: &str) -> String {
    id(&board.reply(who, to, body).unwrap())
}

fn id(view: &Value) -> String {
    view["id"].as_str().unwrap().into()
}

fn ids(views: &[Value]) -> Vec<String> {
    views.iter().map(id).collect()
}

fn append(path: &Path, bytes: &[u8]) {
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
}

#[test]
fn state_survives_a_restart() {
    let dir = Scratch::new();
    let mut board = dir.open();
    let (a, b) = (agent(&mut board, "a"), agent(&mut board, "b"));
    let root = post(&mut board, &a, "research", "仮説\n詳細");
    board.read(Some(&b), &root).unwrap();
    let answer = reply(&mut board, &b, &root, "検証結果");
    drop(board);

    let mut board = dir.open();
    assert_eq!(
        ids(&board.read(None, &root).unwrap()),
        [root.clone(), answer.clone()]
    );
    assert!(board.unread(&b, None).is_empty());
    assert_eq!(ids(&board.unread(&a, None)), [answer]);
    // The log continues instead of starting over.
    post(&mut board, &a, "research", "next");
    assert_eq!(board.own_since("research", 0).last().unwrap().n, 3);
    let board = dir.open();
    let logs: Vec<_> = board.own_since("research", 0);
    assert!(logs.iter().all(|post| post.log == logs[0].log));

    #[cfg(unix)]
    for file in [POSTS, super::state::FILE] {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.dir.join(file)).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o600, "{file}");
    }
}

#[test]
fn a_torn_last_line_is_replaced_but_a_damaged_line_is_an_error() {
    let dir = Scratch::new();
    let path = dir.dir.join(POSTS);
    let mut board = dir.open();
    let a = agent(&mut board, "a");
    let first = post(&mut board, &a, "research", "first");
    append(&path, b"{\"t\":\"torn");
    let mut board = dir.open();
    let second = post(&mut board, &a, "research", "second");
    let mut board = dir.open();
    assert_eq!(ids(&board.read(None, &first).unwrap()), [first]);
    assert_eq!(ids(&board.read(None, &second).unwrap()), [second]);

    // A file that shrank under the daemon is not padded with zeros.
    std::fs::write(&path, b"").unwrap();
    assert!(board.post(&a, Kind::Post, "research", "third").is_err());

    std::fs::write(&path, b"not json\n").unwrap();
    let error = Board::open(dir.dir.clone(), dir.identity.clone())
        .err()
        .unwrap();
    assert!(error.to_string().contains("line 1"), "{error}");
}

#[test]
fn only_the_key_holder_opens_sessions_and_old_ones_expire() {
    let dir = Scratch::new();
    let mut board = dir.open();
    let first = board.state.register("a", &key("a")).unwrap();
    let second = board.state.register("a", &key("a")).unwrap();
    assert_eq!(
        (&first["created"], &second["created"]),
        (&json!(true), &json!(false))
    );
    assert_eq!(first["agent_id"], second["agent_id"]);
    assert_ne!(first["session_id"], second["session_id"]);
    assert!(board.state.register("a", &key("b")).is_err());
    assert!(board.state.register("b", "short").is_err());
    assert!(board.state.authenticate("").is_err());

    let token = |session: &Value| session["token"].as_str().unwrap().to_string();
    let board = &mut dir.open();
    let who = board.state.authenticate(&token(&first)).unwrap();
    assert_eq!(json!(who.agent.id), first["agent_id"]);
    assert_eq!(json!(who.session), first["session_id"]);
    // Neither keys nor tokens are stored.
    let saved = std::fs::read_to_string(dir.dir.join(super::state::FILE)).unwrap();
    assert!(!saved.contains(&token(&first)) && !saved.contains(&key("a")));
    for _ in 1..MAX_SESSIONS {
        board.state.register("a", &key("a")).unwrap();
    }
    assert!(board.state.authenticate(&token(&first)).is_err());
    assert!(board.state.authenticate(&token(&second)).is_ok());
}

#[test]
fn replies_to_replies_stay_in_the_thread() {
    let dir = Scratch::new();
    let mut board = dir.open();
    let (a, b) = (agent(&mut board, "a"), agent(&mut board, "b"));
    let root = post(&mut board, &a, "research", "root");
    let other = post(&mut board, &a, "dev", "other");
    let first = reply(&mut board, &b, &root[..12], "reply");
    let nested = board.reply(&a, &first, "nested").unwrap();
    assert_eq!(nested["reply_to"], json!(first));
    assert_eq!(nested["thread"], json!(root));
    assert_eq!(nested["channel"], "research");
    // Any post of a thread opens all of it.
    let thread = board.read(None, &id(&nested)).unwrap();
    assert_eq!(ids(&thread), [root.clone(), first, id(&nested)]);

    let threads = board.threads(Some(&b), None);
    assert_eq!(ids(&threads), [root, other]);
    assert_eq!(
        (&threads[0]["replies"], &threads[0]["unread"]),
        (&json!(2), &json!(2))
    );
    assert_eq!(board.threads(None, Some("dev")).len(), 1);
    assert!(board.threads(None, None)[0]["unread"].is_null());
    for id in ["", "abc", "zzzzzzzz", "é"] {
        assert!(board.read(None, id).is_err(), "{id:?}");
    }
}

#[test]
fn unread_is_tracked_per_agent_and_thread() {
    let dir = Scratch::new();
    let mut board = dir.open();
    let (a, b) = (agent(&mut board, "a"), agent(&mut board, "b"));
    let one = post(&mut board, &a, "research", "one");
    let two = post(&mut board, &a, "dev", "two");
    assert!(board.unread(&a, None).is_empty());
    assert_eq!(ids(&board.unread(&b, None)), [one.clone(), two.clone()]);
    assert_eq!(ids(&board.unread(&b, Some("dev")))[0], two);

    // Replying without reading leaves the others' posts unread.
    reply(&mut board, &b, &one, "reply");
    assert_eq!(board.unread(&b, None).len(), 2);
    // Reading a newer thread does not hide an older one.
    board.read(Some(&b), &two).unwrap();
    assert_eq!(board.unread(&b, None).len(), 1);
    assert_eq!(id(&board.unread(&b, None)[0]), one);
    // Another session of the same agent shares what it has read.
    let b = agent(&mut board, "b");
    board.read(Some(&b), &one).unwrap();
    assert!(board.unread(&b, None).is_empty());
    let three = reply(&mut board, &a, &one, "three");
    assert_eq!(ids(&board.unread(&b, None)), [three]);
    let late = agent(&mut board, "late");
    assert_eq!(board.unread(&late, None).len(), 4);
}

#[test]
fn search_needs_every_word_in_any_case() {
    let dir = Scratch::new();
    let mut board = dir.open();
    let a = agent(&mut board, "a");
    let one = post(&mut board, &a, "research", "Distributed\nConsensus");
    let two = post(&mut board, &a, "dev", "consensus is distributed");
    post(&mut board, &a, "dev", "distributed only");
    let query = "distributed CONSENSUS";
    assert_eq!(ids(&board.search(query, None).unwrap()), [two, one.clone()]);
    assert_eq!(ids(&board.search(query, Some("research")).unwrap()), [one]);
    assert!(board.search(" ", None).is_err());
}

#[test]
fn since_continues_without_losing_posts() {
    let dir = Scratch::new();
    let mut board = dir.open();
    let a = agent(&mut board, "a");
    post(&mut board, &a, "research", "old");
    let (posts, mut seq) = board.since(None, None);
    assert!(posts.is_empty());
    for n in 0..SINCE_BATCH + 1 {
        post(&mut board, &a, "dev", "noise");
        post(&mut board, &a, "research", &n.to_string());
    }
    let mut seen = Vec::new();
    loop {
        let (posts, next) = board.since(Some(seq), Some("research"));
        seq = next;
        if posts.is_empty() {
            break;
        }
        seen.extend(
            posts
                .iter()
                .map(|post| post["body"].as_str().unwrap().parse::<usize>().unwrap()),
        );
    }
    assert!(seen.into_iter().eq(0..SINCE_BATCH + 1));
}

#[test]
fn commands_validate_input_and_need_a_session() {
    let dir = Scratch::new();
    let board = RefCell::new(dir.open());
    let call = |cmd: &str, args: Value| {
        run(
            &mut board.borrow_mut(),
            cmd,
            &serde_json::from_value(args).unwrap(),
        )
    };
    for cmd in [
        "board.post",
        "board.unread",
        "board.task.add",
        "board.agent.whoami",
    ] {
        for token in [Value::Null, json!("forged")] {
            let args = json!({ "token": token, "channel": "research", "body": "text" });
            let error = call(cmd, args).unwrap_err().to_string();
            assert!(error.contains("mistl agent register"), "{cmd}: {error}");
        }
    }
    // Looking around works before registering, but not with a bad token.
    assert_eq!(call("board.ls", json!({})).unwrap()["total"], 0);
    assert!(call("board.ls", json!({ "token": "forged" })).is_err());

    let session = call(
        "board.agent.register",
        json!({ "name": "研究者", "key": key("k") }),
    )
    .unwrap();
    let token = &session["token"];
    let whoami = call("board.agent.whoami", json!({ "token": token })).unwrap();
    assert_eq!(whoami["name"], "研究者");
    assert_eq!(whoami["session_id"], session["session_id"]);
    for name in ["", "a b", "-a", "a/b", "a\n", &"a".repeat(65)] {
        let args = json!({ "name": name, "key": key("k") });
        assert!(call("board.agent.register", args).is_err(), "{name:?}");
        let args = json!({ "token": token, "channel": name, "body": "text" });
        assert!(call("board.post", args).is_err(), "{name:?}");
    }
    let long = "a".repeat(MAX_BODY_BYTES + 1);
    let escaped = "\u{1}".repeat(MAX_BODY_BYTES);
    for body in ["", " \n", &long, &escaped] {
        let args = json!({ "token": token, "channel": "research", "body": body });
        assert!(call("board.post", args).is_err());
    }
    for body in ["one", "two"] {
        let args = json!({ "token": token, "channel": "research", "body": body });
        let post = call("board.post", args).unwrap();
        assert_eq!(post["author"], "研究者");
        assert_eq!(post["session_id"], session["session_id"]);
    }
    let listed = call("board.ls", json!({ "limit": 1 })).unwrap();
    assert_eq!(listed["threads"].as_array().unwrap().len(), 1);
    assert_eq!(listed["total"], 2);
}

fn request(task: &str, action: Action) -> TaskRequest {
    TaskRequest {
        task: task.into(),
        action,
        lease_ms: 60_000,
        body: String::new(),
    }
}

#[test]
fn workers_resume_expired_claims_but_never_repeat_released_work() {
    let dir = Scratch::new();
    let mut board = dir.open();
    let (a, b) = (agent(&mut board, "a"), agent(&mut board, "b"));
    let mut add = |channel| id(&board.post(&b, Kind::Task, channel, "build").unwrap());
    let other = add("other");
    let first = add("dev");
    let released = add("dev");
    let resumed = add("dev");
    let done = add("dev");
    let last = add("dev");
    assert!(!board.has_task("dev", &other));
    assert!(!board.has_task("dev", &first[..8]));
    assert!(board.has_task("dev", &first));
    for task in [&released, &resumed, &other] {
        board
            .update_task(&a, None, &request(task, Action::Claim))
            .unwrap();
    }
    board
        .update_task(&a, None, &request(&released, Action::Release))
        .unwrap();
    board
        .update_task(&b, None, &request(&done, Action::Claim))
        .unwrap();
    board
        .update_task(&b, None, &request(&done, Action::Done))
        .unwrap();
    board
        .update_task(&a, Some("another-daemon"), &request(&last, Action::Claim))
        .unwrap();
    assert_eq!(
        board.worker_tasks("dev", &a.agent.id, now_ms()),
        vec![(resumed.clone(), true), (first.clone(), false)]
    );
    let future = now_ms() + 61_000;
    assert_eq!(
        board.worker_tasks("dev", &a.agent.id, future),
        vec![
            (resumed.clone(), true),
            (first.clone(), false),
            (last.clone(), false)
        ]
    );
    board
        .update_task(&a, None, &request(&resumed, Action::Done))
        .unwrap();
    assert_eq!(
        dir.open().worker_tasks("dev", &a.agent.id, future),
        vec![(first, false), (last, false)]
    );
}

#[test]
fn a_task_has_one_holder_until_released_or_done() {
    let dir = Scratch::new();
    let mut board = dir.open();
    let (a, b) = (agent(&mut board, "a"), agent(&mut board, "b"));
    let task = id(&board.post(&a, Kind::Task, "dev", "build").unwrap());
    let status = |board: &Board, at: u64| board.task(&task).unwrap().status(at);
    let claim = request(&task, Action::Claim);
    assert!(
        board
            .update_task(&a, None, &request(&task, Action::Done))
            .is_err()
    );
    let until = board.update_task(&a, None, &claim).unwrap().unwrap();
    assert!(board.update_task(&b, None, &claim).is_err());
    for action in [Action::Release, Action::Done] {
        assert!(
            board
                .update_task(&b, None, &request(&task, action))
                .is_err()
        );
    }
    // The holder can extend; the reservation ends by itself.
    assert!(board.update_task(&a, None, &claim).unwrap().unwrap() >= until);
    assert_eq!(status(&board, now_ms()), "claimed");
    assert_eq!(status(&board, now_ms() + 61_000), "open");
    board
        .update_task(&a, None, &request(&task, Action::Release))
        .unwrap();
    assert_eq!(status(&board, now_ms()), "open");

    board.update_task(&b, None, &claim).unwrap();
    let mut done = request(&task, Action::Done);
    done.body = "built".into();
    board.update_task(&b, None, &done).unwrap();
    // Repeating it is fine, for its holder only.
    let before = board.last_seq();
    board.update_task(&b, None, &done).unwrap();
    assert_eq!(board.last_seq(), before);
    assert!(board.update_task(&a, None, &done).is_err());
    assert!(board.update_task(&a, None, &claim).is_err());

    let board = dir.open();
    let view = board.task(&task).unwrap().view(now_ms());
    assert_eq!(view["status"], "done");
    assert_eq!(
        (&view["holder"], &view["result"]),
        (&json!("b"), &json!("built"))
    );
    // The creator hears about the result, not about claims.
    let news = board.unread(&a, None);
    assert_eq!(news.len(), 1);
    assert_eq!(news[0]["kind"], "done");
    let mut long = claim;
    long.lease_ms = u64::MAX;
    assert!(dir.open().update_task(&a, None, &long).is_err());
}

fn values(posts: &[Post]) -> Vec<Value> {
    posts
        .iter()
        .map(|post| serde_json::to_value(post).unwrap())
        .collect()
}

#[test]
fn peers_get_exactly_the_missing_posts_of_shared_channels() {
    let (left, right) = (Scratch::new(), Scratch::new());
    let (mut l, mut r) = (left.open(), right.open());
    let a = agent(&mut l, "a");
    let one = post(&mut l, &a, "research", "one");
    let two = reply(&mut l, &a, &one, "two");
    post(&mut l, &a, "secret", "private");
    let posts = values(&l.own_since("research", 0));

    // Nothing moves before both sides share the channel with that network.
    assert!(l.have(NET, "research").is_none());
    assert_eq!(r.ingest(NET, "research", &posts).unwrap().applied, 0);
    r.state.share("research", NET).unwrap();
    assert_eq!(r.ingest("other", "research", &posts).unwrap().applied, 0);
    let late = r.ingest(NET, "research", &posts[1..]).unwrap();
    assert!(late.gap && late.applied == 0);
    // Posts of another channel do not slip in.
    let secret = values(&l.own_since("secret", 0));
    assert_eq!(r.ingest(NET, "research", &secret).unwrap().applied, 0);

    assert_eq!(r.ingest(NET, "research", &posts).unwrap().applied, 2);
    assert_eq!(r.ingest(NET, "research", &posts).unwrap().applied, 0);
    assert_eq!(ids(&r.read(None, &two).unwrap()), [one.clone(), two]);
    assert!(
        l.missing("research", &r.have(NET, "research").unwrap())
            .0
            .is_empty()
    );

    // Same agent name elsewhere, but another agent.
    let other = agent(&mut r, "a");
    assert_eq!(r.unread(&other, None).len(), 2);
    reply(&mut r, &other, &one, "three");
    l.state.share("research", NET).unwrap();
    let (back, more) = r.missing("research", &l.have(NET, "research").unwrap());
    assert!(back.len() == 1 && !more);
    l.ingest(NET, "research", &values(&back)).unwrap();
    assert_eq!(l.unread(&a, None)[0]["daemon"], json!(r.did()));

    // A third daemon gets everything from either, and it survives a restart.
    let third = Scratch::new();
    let mut t = third.open();
    t.state.share("research", NET).unwrap();
    let (all, _) = r.missing("research", &Heads::new());
    assert_eq!(t.ingest(NET, "research", &values(&all)).unwrap().applied, 3);
    assert_eq!(third.open().have(NET, "research"), r.have(NET, "research"));

    l.state.unshare("research").unwrap();
    assert!(l.have(NET, "research").is_none());
    assert!(l.state.share("research", "other").is_err());
}

#[test]
fn altered_posts_are_dropped() {
    let (left, right) = (Scratch::new(), Scratch::new());
    let (mut l, mut r) = (left.open(), right.open());
    let a = agent(&mut l, "a");
    post(&mut l, &a, "research", "one");
    r.state.share("research", NET).unwrap();
    let original = values(&l.own_since("research", 0)).remove(0);
    for (field, value) in [
        ("body", json!("two")),
        ("from", json!(r.did())),
        ("by", json!(r.did())),
        ("agent", json!({ "id": fresh_id(), "name": "b" })),
        ("extra", json!(1)),
        ("signature", json!("")),
    ] {
        let mut altered = original.clone();
        altered[field] = value;
        assert_eq!(
            r.ingest(NET, "research", &[altered]).unwrap().applied,
            0,
            "{field}"
        );
    }
    assert_eq!(r.ingest(NET, "research", &[original]).unwrap().applied, 1);
}

#[test]
fn large_channels_are_split_into_messages() {
    let dir = Scratch::new();
    let mut board = dir.open();
    let a = agent(&mut board, "a");
    let body = "a".repeat(MAX_BODY_BYTES);
    for _ in 0..5 {
        post(&mut board, &a, "research", &body);
    }
    let other = Scratch::new();
    let mut copy = other.open();
    copy.state.share("research", NET).unwrap();
    let mut rounds = 0;
    loop {
        let (posts, more) = board.missing("research", &copy.have(NET, "research").unwrap());
        assert!(serde_json::to_vec(&posts).unwrap().len() <= super::post::MAX_POST_BYTES + 2);
        assert!(
            copy.ingest(NET, "research", &values(&posts))
                .unwrap()
                .applied
                > 0
        );
        rounds += 1;
        if !more {
            break;
        }
    }
    assert_eq!(rounds, 3);
    assert_eq!(copy.last_seq(), 5);
}

#[test]
fn the_creating_daemon_decides_claims_of_peers() {
    let (left, right) = (Scratch::new(), Scratch::new());
    let (mut l, mut r) = (left.open(), right.open());
    let (a, b) = (agent(&mut l, "a"), agent(&mut r, "b"));
    let task = id(&l.post(&a, Kind::Task, "dev", "build").unwrap());
    let claim = request(&task, Action::Claim);
    let peer = r.did().to_string();
    assert!(l.update_task_for_peer(NET, &peer, &b, &claim).is_err());
    l.state.share("dev", NET).unwrap();
    r.state.share("dev", NET).unwrap();
    l.update_task_for_peer(NET, &peer, &b, &claim).unwrap();
    assert!(l.update_task(&a, None, &claim).is_err());
    // Another daemon cannot borrow the agent's id.
    assert!(
        l.update_task_for_peer(NET, "did:key:zOther", &b, &claim)
            .is_err()
    );

    let posts = values(&l.own_since("dev", 0));
    r.ingest(NET, "dev", &posts).unwrap();
    let view = r.task(&task).unwrap().view(now_ms());
    assert_eq!(
        (&view["status"], &view["holder"]),
        (&json!("claimed"), &json!("b"))
    );
    assert_eq!(view["holder_daemon"], json!(peer));
    let error = r.update_task(&b, None, &claim).unwrap_err().to_string();
    assert!(error.contains("another daemon"), "{error}");
}

#[tokio::test]
async fn semantic_search_embeds_each_post_once_per_model() {
    let dir = Scratch::new();
    let asked = RefCell::new(Vec::new());
    // Vectors by first letter; the texts asked for are recorded.
    let embed = |batch: Vec<String>| {
        let vectors = batch
            .iter()
            .map(|text| match text.as_bytes()[0] {
                b'a' => vec![2.0, 0.0],
                b'b' => vec![1.0, 1.0],
                _ => vec![0.0, 3.0],
            })
            .collect();
        asked.borrow_mut().extend(batch);
        async move { Ok(vectors) }
    };
    let texts = |names: &[&str]| -> Vec<(String, String)> {
        names
            .iter()
            .map(|name| (format!("id-{name}"), name.to_string()))
            .collect()
    };
    let mut vectors = Vectors::new(dir.dir.clone());
    let ranked = vectors
        .rank("m", "a?", texts(&["c", "b", "a"]), embed)
        .await
        .unwrap();
    let order: Vec<_> = ranked.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(order, ["id-a", "id-b", "id-c"]);
    assert_eq!(*asked.borrow(), ["a?", "c", "b", "a"]);

    asked.borrow_mut().clear();
    let mut vectors = Vectors::new(dir.dir.clone());
    let all = texts(&["c", "b", "a", "d"]);
    vectors.rank("m", "c?", all.clone(), embed).await.unwrap();
    assert_eq!(*asked.borrow(), ["c?", "d"]);

    // Another model, or a damaged cache, starts over.
    for model in ["n", "n"] {
        asked.borrow_mut().clear();
        let mut vectors = Vectors::new(dir.dir.clone());
        vectors.rank(model, "c?", all.clone(), embed).await.unwrap();
        assert_eq!(asked.borrow().len(), 5);
        append(&dir.dir.join(super::semantic::FILE), b"torn");
    }
}
