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
    id(&board
        .post(who, Kind::Post, channel, body, Meta::new())
        .unwrap())
}

fn reply(board: &mut Board, who: &Who, to: &str, body: &str) -> String {
    id(&board.reply(who, to, body, Meta::new()).unwrap())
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

const LEGACY_POST: &str = concat!(
    r#"{"t":"mistl-board-v1","from":"did:key:z6MkvDqGT54cXesYGvABpF1UapVNwjCqRcafi4Px6Thv5T3Z","#,
    r#""log":"00000000000000000000000000000000","n":1,"channel":"dev","kind":"post","#,
    r#""agent":{"id":"11111111111111111111111111111111","name":"fixture"},"session":"22222222222222222222222222222222","#,
    r#""body":"旧版\nfixture","created_ms":1234,"signature":"fCgCq0Afc72awDra2ob7iv0fgBFpAPgae4GA_WaDvkWKRtjaKf1A8qjJoAjy3aMYbBTDpsQSr3fl_iOp9O8KCA"}"#,
);

#[test]
fn posts_without_metadata_keep_the_legacy_bytes() {
    let identity = identity::identity_from_seed([7; 32]);
    let value: Value = serde_json::from_str(LEGACY_POST).unwrap();
    let post = Post::verify(&value).unwrap();
    assert!(post.meta.is_empty());
    assert_eq!(
        crate::wiresign::signing_payload(value.as_object().unwrap()),
        concat!(
            r#"{"agent":{"id":"11111111111111111111111111111111","name":"fixture"},"body":"旧版\nfixture","#,
            r#""channel":"dev","created_ms":1234,"from":"did:key:z6MkvDqGT54cXesYGvABpF1UapVNwjCqRcafi4Px6Thv5T3Z","#,
            r#""kind":"post","log":"00000000000000000000000000000000","n":1,"session":"22222222222222222222222222222222","t":"mistl-board-v1"}"#,
        )
    );
    let mut unsigned = post.clone();
    unsigned.signature.clear();
    let signed = unsigned.sign(&identity).unwrap();
    assert_eq!(signed.signature, post.signature);
    assert_eq!(signed.id().unwrap(), "88f37f819a49ddfae582cb3dbd2e8d39");
    let dir = Scratch::new();
    let mut board = dir.open();
    board.share("dev", NET, false).unwrap();
    assert_eq!(
        board
            .ingest(NET, "dev", &[serde_json::to_value(signed).unwrap()])
            .unwrap()
            .applied,
        1
    );
    assert_eq!(
        std::fs::read_to_string(dir.dir.join(POSTS)).unwrap(),
        format!("{LEGACY_POST}\n")
    );
}

#[test]
fn metadata_is_signed_and_bounded() {
    let identity = identity::identity_from_seed([7; 32]);
    let mut post: Post = serde_json::from_str(LEGACY_POST).unwrap();
    post.signature.clear();
    post.meta = (0..16)
        .map(|n| (format!("k-_.{n:028}"), "é".repeat(256)))
        .collect();
    let signed = post.clone().sign(&identity).unwrap();
    assert_ne!(signed.id().unwrap(), "88f37f819a49ddfae582cb3dbd2e8d39");
    let mut wire = serde_json::to_value(signed).unwrap();
    assert!(Post::verify(&wire).is_ok());
    wire["meta"][format!("k-_.{:028}", 0)] = json!("changed");
    assert_eq!(
        Post::verify(&wire).unwrap_err().to_string(),
        "invalid post signature"
    );

    let mut too_many = post.clone();
    too_many.meta.insert("extra".into(), "one".into());
    assert!(too_many.sign(&identity).is_err());
    for (key, value) in [
        ("", "ok"),
        ("a/b", "ok"),
        ("1a", "ok"),
        ("aB", "ok"),
        (&"a".repeat(33), "ok"),
        ("a", ""),
        ("a", &"é".repeat(257)),
        ("a", "control\u{85}character"),
    ] {
        let mut invalid = post.clone();
        invalid.meta = [(key.into(), value.into())].into();
        assert!(invalid.sign(&identity).is_err(), "{key:?} = {value:?}");
    }
    let mut event = post.clone();
    event.kind = Kind::Done;
    event.thread = Some("1".repeat(32));
    event.reply_to = event.thread.clone();
    assert!(event.sign(&identity).is_err());

    // The metadata counts toward the existing total size limit.
    post.body = "\u{1}".repeat(6000);
    assert!(
        post.clone()
            .sign(&identity)
            .unwrap_err()
            .to_string()
            .contains("JSON escaping")
    );
    post.meta.clear();
    assert!(post.sign(&identity).is_ok());
}

#[test]
fn listings_filter_metadata_and_expiration_before_the_limit() {
    let dir = Scratch::new();
    let board = RefCell::new(dir.open());
    let call = |cmd: &str, args: Value| {
        run(
            &mut board.borrow_mut(),
            cmd,
            &serde_json::from_value(args).unwrap(),
        )
        .unwrap()
    };
    let author = call(
        "board.agent.register",
        json!({ "name": "author", "key": key("a") }),
    );
    let reader = call(
        "board.agent.register",
        json!({ "name": "reader", "key": key("b") }),
    );
    let token = &author["token"];
    let add = |cmd, meta| {
        id(&call(
            cmd,
            json!({ "token": token, "channel": "dev", "body": "needle", "meta": meta }),
        ))
    };
    let criteria = json!({ "repo": "mistl", "commit": "v1" });
    let live = add(
        "board.post",
        json!({ "repo": "mistl", "commit": "v1", "expires": "9999-01-01T00:00:00+09:00" }),
    );
    let other = add("board.post", json!({ "repo": "mistl", "commit": "v2" }));
    let reply = id(&call(
        "board.reply",
        json!({
            "token": token, "id": other, "body": "needle", "meta": { "repo": "elsewhere", "commit": "v1" },
        }),
    ));
    let expired = add(
        "board.task.add",
        json!({ "repo": "mistl", "commit": "v1", "expires": "1969-01-01T00:00:00Z" }),
    );
    let answers = [("board.ls", "threads"), ("board.search", "posts")];
    for (cmd, list) in answers {
        let args = json!({ "query": "needle", "limit": 1, "meta": criteria });
        let found = call(cmd, args.clone());
        assert_eq!(found["total"], 1);
        assert_eq!(found[list][0]["id"], live);
        let mut all = args;
        all["all"] = json!(true);
        let found = call(cmd, all);
        assert_eq!(found["total"], 2);
        assert_eq!(found[list][0]["id"], expired);
    }

    let args: Args = serde_json::from_value(json!({ "meta": criteria })).unwrap();
    let texts = board.borrow().texts(None, &args.filter);
    assert_eq!(texts, [(live.clone(), "needle".into())]);
    let ranked = board.borrow().ranked(
        vec![(expired.clone(), 1.0), (live.clone(), 0.5)],
        None,
        &args.filter,
        1,
    );
    assert_eq!(ranked["total"], 1);
    assert_eq!(id(&ranked["posts"][0]), live);

    assert_eq!(
        ids(
            call("board.unread", json!({ "token": reader["token"] }))["posts"]
                .as_array()
                .unwrap()
        ),
        [live, other, reply],
    );
    assert_eq!(
        id(&call("board.read", json!({ "id": expired }))["posts"][0]),
        expired
    );
    assert_eq!(id(&call("board.task.ls", json!({}))["tasks"][0]), expired);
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
    assert!(
        board
            .post(&a, Kind::Post, "research", "third", Meta::new())
            .is_err()
    );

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
    let nested = board.reply(&a, &first, "nested", Meta::new()).unwrap();
    assert_eq!(nested["reply_to"], json!(first));
    assert_eq!(nested["thread"], json!(root));
    assert_eq!(nested["channel"], "research");
    // Any post of a thread opens all of it.
    let thread = board.read(None, &id(&nested)).unwrap();
    assert_eq!(ids(&thread), [root.clone(), first, id(&nested)]);

    let threads = board.threads(Some(&b), None, &Filter::default());
    assert_eq!(ids(&threads), [root, other]);
    assert_eq!(
        (&threads[0]["replies"], &threads[0]["unread"]),
        (&json!(2), &json!(2))
    );
    assert_eq!(
        board.threads(None, Some("dev"), &Filter::default()).len(),
        1
    );
    assert!(board.threads(None, None, &Filter::default())[0]["unread"].is_null());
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
    assert_eq!(
        ids(&board.search(query, None, &Filter::default()).unwrap()),
        [two, one.clone()]
    );
    assert_eq!(
        ids(&board
            .search(query, Some("research"), &Filter::default())
            .unwrap()),
        [one]
    );
    assert!(board.search(" ", None, &Filter::default()).is_err());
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
    let mut add = |channel| {
        id(&board
            .post(&b, Kind::Task, channel, "build", Meta::new())
            .unwrap())
    };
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
    let task = id(&board
        .post(&a, Kind::Task, "dev", "build", Meta::new())
        .unwrap());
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
    let view = board
        .task(&task)
        .unwrap()
        .view(now_ms(), &board.supersessions(None));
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
    r.state.share("research", NET, false).unwrap();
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
    l.state.share("research", NET, false).unwrap();
    let (back, more) = r.missing("research", &l.have(NET, "research").unwrap());
    assert!(back.len() == 1 && !more);
    l.ingest(NET, "research", &values(&back)).unwrap();
    assert_eq!(l.unread(&a, None)[0]["daemon"], json!(r.did()));

    // A third daemon gets everything from either, and it survives a restart.
    let third = Scratch::new();
    let mut t = third.open();
    t.state.share("research", NET, false).unwrap();
    let (all, _) = r.missing("research", &Heads::new());
    assert_eq!(t.ingest(NET, "research", &values(&all)).unwrap().applied, 3);
    assert_eq!(third.open().have(NET, "research"), r.have(NET, "research"));

    l.state.unshare("research").unwrap();
    assert!(l.have(NET, "research").is_none());
    assert!(l.state.share("research", "other", false).is_err());
}

#[test]
fn altered_posts_are_dropped() {
    let (left, right) = (Scratch::new(), Scratch::new());
    let (mut l, mut r) = (left.open(), right.open());
    let a = agent(&mut l, "a");
    post(&mut l, &a, "research", "one");
    r.state.share("research", NET, false).unwrap();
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
fn supersession_uses_the_signing_daemon_and_channel_regardless_of_arrival() {
    let (left, right) = (Scratch::new(), Scratch::new());
    let (mut l, mut r) = (left.open(), right.open());
    let (a, b) = (agent(&mut l, "a"), agent(&mut r, "b"));
    l.share("dev", NET, true).unwrap();
    r.share("dev", NET, true).unwrap();
    r.share("other", NET, true).unwrap();
    let original = id(&l
        .post(&a, Kind::Task, "dev", "needle old", Meta::new())
        .unwrap());
    let replaces = |id: &str| [("supersedes".into(), id.into())].into();
    let replacement = l
        .post(
            &a,
            Kind::Task,
            "dev",
            "needle new",
            replaces(&original[..12]),
        )
        .unwrap();
    assert_eq!(replacement["meta"]["supersedes"], original);
    let new = id(&replacement);
    assert_eq!(
        ids(&l.search("needle", None, &Filter::default()).unwrap()),
        std::slice::from_ref(&new)
    );
    assert_eq!(l.read(None, &original).unwrap()[0]["superseded_by"], new);
    assert_eq!(l.tasks(Some("dev")).len(), 2);

    let posts = l.own_since("dev", 0);
    // A replacement in a separate log may reach a peer before its target.
    let mut across_logs = posts[1].clone();
    across_logs.log = fresh_id();
    across_logs.n = 1;
    across_logs.signature.clear();
    let across_logs = across_logs.sign(&left.identity).unwrap();
    let replacement_id = across_logs.id().unwrap();
    assert_eq!(
        r.ingest(NET, "dev", &values(std::slice::from_ref(&across_logs)))
            .unwrap()
            .applied,
        1
    );
    assert_eq!(
        r.ingest(NET, "dev", &values(&posts[..1])).unwrap().applied,
        1
    );
    assert_eq!(
        r.read(None, &original).unwrap()[0]["superseded_by"],
        replacement_id
    );

    // Both restrictions apply locally even to an exact, known id.
    let cross_daemon = r
        .post(&b, Kind::Post, "dev", "local", replaces(&original))
        .unwrap_err();
    let cross_channel = l
        .post(&a, Kind::Post, "other", "local", replaces(&original))
        .unwrap_err();
    for error in [cross_daemon, cross_channel] {
        assert!(error.to_string().contains("signed by this daemon"));
    }
    assert!(
        l.reply(&a, &original, "local", replaces("1234dead"))
            .is_err()
    );

    let mut other_channel = across_logs;
    other_channel.channel = "other".into();
    other_channel.created_ms += 1;
    other_channel.signature.clear();
    let other_channel = other_channel.sign(&left.identity).unwrap();
    assert_eq!(
        r.ingest(NET, "other", &values(&[other_channel]))
            .unwrap()
            .applied,
        1
    );
    assert_eq!(
        r.read(None, &original).unwrap()[0]["superseded_by"],
        replacement_id
    );

    // The agent's daemon (by) cannot confer the signer's authority (from).
    let mut remote = posts[1].clone();
    remote.from = right.identity.did().into();
    remote.by = Some(left.identity.did().into());
    remote.n = 1;
    remote.created_ms += 1;
    remote.signature.clear();
    let remote = remote.sign(&right.identity).unwrap();
    assert_eq!(l.ingest(NET, "dev", &values(&[remote])).unwrap().applied, 1);
    assert_eq!(l.read(None, &original).unwrap()[0]["superseded_by"], new);
    assert_eq!(l.read(None, &new).unwrap()[0]["superseded_by"], Value::Null);

    let threads = r.threads(
        None,
        Some("dev"),
        &Filter {
            all: true,
            ..Default::default()
        },
    );
    assert_eq!(ids(&threads), [original.clone(), replacement_id.clone()]);
    assert_eq!(r.unread(&b, Some("dev"))[0]["id"], replacement_id);
    assert_eq!(r.unread(&b, Some("dev")).len(), 1);
    let reopened = &mut right.open();
    assert_eq!(
        reopened.read(None, &original).unwrap()[0]["superseded_by"],
        replacement_id
    );
}

#[test]
fn malformed_reserved_values_from_a_peer_do_not_leave_a_log_gap() {
    let (left, right) = (Scratch::new(), Scratch::new());
    let (mut l, mut r) = (left.open(), right.open());
    let a = agent(&mut l, "a");
    let original = post(&mut l, &a, "dev", "needle original");
    let invalid: Meta = [
        ("expires".into(), "2027-01-01T00:00:00".into()),
        ("supersedes".into(), original[..12].into()),
    ]
    .into();
    let error = l
        .post(&a, Kind::Post, "dev", "needle next", invalid.clone())
        .unwrap_err();
    assert!(error.to_string().contains("RFC 3339"));
    post(&mut l, &a, "dev", "needle next");
    post(&mut l, &a, "dev", "needle last");
    let mut posts = l.own_since("dev", 0);
    posts[1].meta = invalid;
    posts[2].meta.insert("supersedes".into(), "0".repeat(32));
    for post in &mut posts[1..] {
        post.signature.clear();
        *post = post.clone().sign(&left.identity).unwrap();
    }
    r.share("dev", NET, false).unwrap();
    let result = r.ingest(NET, "dev", &values(&posts)).unwrap();
    assert_eq!((result.applied, result.gap), (3, false));
    let found = r.search("needle", None, &Filter::default()).unwrap();
    assert_eq!(found.len(), 3);
    assert_eq!(
        found[1]["meta"],
        serde_json::to_value(&posts[1].meta).unwrap()
    );
    assert_eq!(found[2]["superseded_by"], Value::Null);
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
    copy.state.share("research", NET, false).unwrap();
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
    let task = id(&l.post(&a, Kind::Task, "dev", "build", Meta::new()).unwrap());
    let claim = request(&task, Action::Claim);
    let peer = r.did().to_string();
    assert!(l.update_task_for_peer(NET, &peer, &b, &claim).is_err());
    l.state.share("dev", NET, false).unwrap();
    r.state.share("dev", NET, false).unwrap();
    l.update_task_for_peer(NET, &peer, &b, &claim).unwrap();
    assert!(l.update_task(&a, None, &claim).is_err());
    // Another daemon cannot borrow the agent's id.
    assert!(
        l.update_task_for_peer(NET, "did:key:zOther", &b, &claim)
            .is_err()
    );

    let posts = values(&l.own_since("dev", 0));
    r.ingest(NET, "dev", &posts).unwrap();
    let view = r
        .task(&task)
        .unwrap()
        .view(now_ms(), &r.supersessions(None));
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

fn one_meta() -> Meta {
    [("repo".into(), "mistl".into())].into()
}

fn post_meta(board: &mut Board, who: &Who, channel: &str, body: &str) -> Result<String> {
    Ok(id(&board.post(
        who,
        Kind::Post,
        channel,
        body,
        one_meta(),
    )?))
}

fn all_ids(board: &Board) -> Vec<String> {
    ids(&board.since(Some(0), None).0)
}

#[test]
fn metadata_needs_consent_in_shared_channels() {
    let dir = Scratch::new();
    let mut board = dir.open();
    let a = agent(&mut board, "a");
    let first = post(&mut board, &a, "dev", "one");
    board.share("dev", NET, false).unwrap();
    let before = board.last_seq();
    let refused = [
        post_meta(&mut board, &a, "dev", "two").unwrap_err(),
        board.reply(&a, &first, "two", one_meta()).unwrap_err(),
        board
            .post(&a, Kind::Task, "dev", "two", one_meta())
            .unwrap_err(),
    ];
    for error in refused {
        assert!(error.to_string().contains("--metadata"), "{error}");
    }
    assert_eq!(board.last_seq(), before);
    post(&mut board, &a, "dev", "plain");
    // Sharing again keeps the setting, and it survives a restart.
    board.share("dev", NET, true).unwrap();
    board.share("dev", NET, false).unwrap();
    let mut board = dir.open();
    post_meta(&mut board, &a, "dev", "two").unwrap();

    // A channel that already has metadata is not shared without consent either.
    board.unshare("dev").unwrap();
    let error = board.share("dev", NET, false).unwrap_err().to_string();
    assert!(error.contains("--metadata"), "{error}");
    assert!(!board.state.shares()["dev"].active);
    board.share("dev", NET, true).unwrap();
}

#[test]
fn posts_older_versions_can_read_are_sent_first() {
    let (left, right, old) = (Scratch::new(), Scratch::new(), Scratch::new());
    let (mut l, mut r, mut o) = (left.open(), right.open(), old.open());
    let (a, b) = (agent(&mut l, "a"), agent(&mut r, "b"));
    for board in [&mut l, &mut r, &mut o] {
        board.share("dev", NET, true).unwrap();
    }
    post(&mut l, &a, "dev", "readable");
    post_meta(&mut l, &a, "dev", "not readable").unwrap();
    for _ in 0..4 {
        post(&mut l, &a, "dev", &"x".repeat(MAX_BODY_BYTES));
    }
    let posts = values(&l.own_since("dev", 0));
    r.ingest(NET, "dev", &posts).unwrap();
    while r.last_seq() < 6 {
        let (posts, _) = l.missing("dev", &r.have(NET, "dev").unwrap());
        assert!(r.ingest(NET, "dev", &values(&posts)).unwrap().applied > 0);
    }
    let other = post(&mut r, &b, "dev", "from another author");
    // What an older version does: drop every post that has metadata.
    let (posts, more) = r.missing("dev", &Heads::new());
    let readable: Vec<Value> = values(&posts)
        .into_iter()
        .filter(|post| post.get("meta").is_none())
        .collect();
    assert!(more);
    assert_eq!(o.ingest(NET, "dev", &readable).unwrap().applied, 2);
    assert!(o.find(&other).is_ok());
}

#[test]
fn a_downgrade_and_the_next_update_keep_every_post() {
    let dir = Scratch::new();
    let path = dir.dir.join(POSTS);
    assert_eq!(rollback::downgrade(&dir.dir).unwrap(), None);
    let mut board = dir.open();
    let a = agent(&mut board, "a");
    let b = agent(&mut board, "b");
    let one = post(&mut board, &a, "dev", "one");
    assert_eq!(rollback::downgrade(&dir.dir).unwrap(), None);
    let two = post_meta(&mut board, &a, "dev", "two").unwrap();
    let three = post(&mut board, &a, "dev", "three");
    let other = post(&mut board, &a, "ops", "other channel");
    board.read(Some(&b), &other).unwrap();
    let log = board.own_log();
    let full = std::fs::read(&path).unwrap();

    let done = rollback::downgrade(&dir.dir).unwrap().unwrap();
    assert_eq!(done.hidden, 2);
    assert_eq!(std::fs::read(&done.copy).unwrap(), full);
    assert!(!std::fs::read_to_string(&path).unwrap().contains("\"meta\""));
    let mut board = dir.open();
    assert_eq!(all_ids(&board), [one.clone(), other.clone()]);
    assert_ne!(board.own_log(), log);
    // Still read, but a reply after it is not.
    assert_eq!(ids(&board.unread(&b, None)), std::slice::from_ref(&one));
    let four = reply(&mut board, &a, &other, "four");
    assert_eq!(ids(&board.unread(&b, None)), [one.clone(), four.clone()]);
    let own = board.own_log();

    let added = |added, conflicts| rollback::Imported { added, conflicts };
    assert_eq!(rollback::import(&dir.dir, &done.copy).unwrap(), added(2, 0));
    assert_eq!(rollback::import(&dir.dir, &done.copy).unwrap(), added(0, 0));
    let mut board = dir.open();
    assert_eq!(all_ids(&board), [one, other, four, two, three]);
    assert_eq!(board.own_log(), own);
    post(&mut board, &a, "dev", "five");
    dir.open();
}

#[test]
fn an_import_checks_everything_before_it_writes() {
    let dir = Scratch::new();
    let path = dir.dir.join(POSTS);
    let copy = dir.dir.join("copy.jsonl");
    let mut board = dir.open();
    let a = agent(&mut board, "a");
    post(&mut board, &a, "dev", "one");
    let before = std::fs::read(&path).unwrap();
    post_meta(&mut board, &a, "dev", "two").unwrap();
    post(&mut board, &a, "dev", "three");
    let full = std::fs::read_to_string(&path).unwrap();

    // The older posts file was put back by hand, so the log has diverged.
    std::fs::write(&path, &before).unwrap();
    let mut board = dir.open();
    let kept = post(&mut board, &a, "dev", "another two");
    std::fs::write(&copy, &full).unwrap();
    let diverged = std::fs::read(&path).unwrap();
    let done = rollback::import(&dir.dir, &copy).unwrap();
    assert_eq!((done.added, done.conflicts), (0, 2));
    assert_eq!(std::fs::read(&path).unwrap(), diverged);
    assert!(dir.open().find(&kept).is_ok());

    std::fs::write(&path, &before).unwrap();
    let unchanged = |reason: &str| {
        let error = format!("{:#}", rollback::import(&dir.dir, &copy).unwrap_err());
        assert!(error.contains(reason), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    };
    std::fs::write(&copy, full.replace("three", "altered")).unwrap();
    unchanged("line 3: invalid post signature");
    let gap: Vec<_> = full.lines().filter(|line| !line.contains("two")).collect();
    std::fs::write(&copy, gap.join("\n") + "\n").unwrap();
    unchanged("line 2 is out of order");
    // The channel was shared meanwhile, with members that may be older.
    std::fs::write(&copy, &full).unwrap();
    dir.open().share("dev", NET, false).unwrap();
    unchanged("--metadata");
    dir.open().share("dev", NET, true).unwrap();
    assert_eq!(rollback::import(&dir.dir, &copy).unwrap().added, 2);
}
