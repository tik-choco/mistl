use super::*;
use crate::board::{Action, TaskRequest};
use crate::daemon::{Caller, dispatch_as};

const VM: &str = "0102030405060708";
const CHANNEL: &str = "jobs";
const VM_AGENT: &str = "openclaw-01020304";
pub(crate) const TURN: &str = "a91e3b3d-bcc3-4ad2-8755-64bd38a28901";

pub(crate) struct Fixture {
    pub(crate) dir: PathBuf,
    pub(crate) app: Arc<AppState>,
    pub(crate) id: String,
    pub(crate) desk: String,
    phone: String,
    service: Arc<Service>,
    identity: Arc<crate::identity::Identity>,
}

impl Fixture {
    pub(crate) async fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("mistl-companion-{}", fresh_id()));
        vm::write_companion_test_vm(&dir, VM, true).unwrap();
        let identity = Arc::new(crate::identity::for_test());
        let board = board::Service::open(dir.clone(), identity.clone()).unwrap();
        let service = Service::open(dir.clone(), board).unwrap();
        let mut app = AppState::for_test();
        Arc::get_mut(&mut app).unwrap().network = crate::network::NetworkControl::load(&dir);
        app.companion.set(service.clone()).ok().unwrap();
        assert!(!app.network.permitted());
        let created = dispatch_as(
            Caller::Ipc,
            "companion.create",
            json!({"name":"Mochi","vm":VM}),
            &app,
        )
        .await
        .unwrap();
        let id = created["id"].as_str().unwrap().to_owned();
        let pair = |device| service.pair(id.clone(), device);
        let desk = pair("desk".into()).await.unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let phone = pair("phone".into()).await.unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        Self {
            dir,
            app,
            id,
            desk,
            phone,
            service,
            identity,
        }
    }

    pub(crate) fn vm_dir(&self) -> PathBuf {
        self.dir.join("vm").join(VM)
    }

    pub(crate) async fn state(&self, token: &str) -> Value {
        self.read_from(&self.service, token).await
    }

    async fn read_from(&self, service: &Arc<Service>, token: &str) -> Value {
        let caller = service.authenticate(token).await.ok().unwrap();
        service
            .http_state(caller, None, &self.app)
            .await
            .ok()
            .unwrap()
    }

    async fn post(&self, token: &str, route: &str, body: Value) -> Value {
        let session = self.service.authenticate(token).await.ok().unwrap();
        match self
            .service
            .http_post(session, route, body.to_string().as_bytes(), &self.app)
            .await
        {
            Ok(state) => state,
            Err(error) => error.body(),
        }
    }

    pub(crate) async fn say(&self, id: &str, message: &str) -> Value {
        let current = self.state(&self.desk).await;
        let session = self.service.authenticate(&self.desk).await.ok().unwrap();
        let body = json!({"version":current["version"], "id":id, "text":message});
        match self
            .service
            .post_with_link(
                session,
                "conversation",
                body.to_string().as_bytes(),
                CompanionLink::Live,
            )
            .await
        {
            Ok(state) => state,
            Err(error) => error.body(),
        }
    }

    async fn take(&self) -> u64 {
        version(
            &self
                .post(&self.desk, "control", json!({"action":"take"}))
                .await,
        )
    }

    async fn draft(&self) -> Value {
        let version = self.take().await;
        self.post(
            &self.desk,
            "errand",
            json!({"version":version,"memo":"  日本語のメモ  "}),
        )
        .await
    }

    async fn confirmed(&self) -> Value {
        let draft = self.draft().await;
        self.post(&self.desk, "errand/confirm", confirmation(&draft))
            .await
    }

    async fn last_task(&self) -> String {
        self.service.saved.lock().await.companions[&self.id]
            .last_task_id
            .clone()
            .unwrap()
    }

    pub(crate) async fn board_len(&self) -> u64 {
        self.service
            .board
            .with(|board| board.last_seq())
            .await
            .unwrap()
    }

    fn reopen(&self) -> Arc<Service> {
        let board = board::Service::open(self.dir.clone(), self.identity.clone()).unwrap();
        Service::open(self.dir.clone(), board).unwrap()
    }

    async fn act(&self, task: &str, who: &Who, action: Action, body: &str) -> u64 {
        let (task, who, body) = (task.to_owned(), who.clone(), body.to_owned());
        let at = self
            .service
            .board
            .with(move |board| {
                if action == Action::Release {
                    board.reply(&who, &task, &body).unwrap();
                }
                board
                    .update_task(
                        &who,
                        None,
                        &TaskRequest {
                            task,
                            action,
                            lease_ms: 60_000,
                            body: if action == Action::Done {
                                body
                            } else {
                                String::new()
                            },
                        },
                    )
                    .unwrap();
                board.own_since(CHANNEL, 0).last().unwrap().created_ms
            })
            .await
            .unwrap();
        self.service.board.notify();
        at
    }

    async fn change_saved(&self, change: impl FnOnce(&mut Companion) + Send + 'static) {
        let id = self.id.clone();
        self.service
            .with(move |s, saved, _| {
                let mut next = saved.companions[&id].clone();
                change(&mut next);
                s.replace(saved, next).unwrap();
            })
            .await
            .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn version(value: &Value) -> u64 {
    value["version"].as_u64().unwrap()
}

fn confirmation(draft: &Value) -> Value {
    json!({
        "version":draft["version"], "id":draft["errand"]["id"],
        "digest":draft["errand"]["preview"]["digest"],
    })
}

#[tokio::test]
async fn devices_share_control_versions_and_state_without_storing_tokens() {
    let f = Fixture::new().await;
    let desk = f.state(&f.desk).await;
    let phone = f.state(&f.phone).await;
    assert_eq!(desk["companion"], phone["companion"]);
    assert_eq!(desk["control"]["holder"], Value::Null);
    assert_ne!(desk["you"], phone["you"]);

    let taken = f.take().await;
    assert_eq!(taken, version(&desk) + 1);
    assert_eq!(f.take().await, taken);
    let held = f
        .post(&f.phone, "control", json!({"action":"take","force":false}))
        .await;
    assert_eq!(held["error"]["code"], "control_held");
    assert_eq!(held["state"]["control"]["holder"], desk["you"]);
    assert_eq!(held["state"]["control"]["yours"], false);
    let refused = f
        .post(&f.phone, "errand", json!({"version":0,"memo":"x"}))
        .await;
    assert_eq!(refused["error"]["code"], "control_required");

    let forced = f
        .post(&f.phone, "control", json!({"action":"take","force":true}))
        .await;
    assert_eq!(version(&forced), taken + 1);
    assert_eq!(forced["control"]["holder"], phone["you"]);
    let conflict = f
        .post(&f.phone, "errand", json!({"version":taken, "memo":"x"}))
        .await;
    assert_eq!(conflict["error"]["code"], "version_conflict");
    assert_eq!(conflict["state"], forced);

    f.change_saved(|c| c.control.as_mut().unwrap().until_ms = 1)
        .await;
    let expired = f.state(&f.phone).await;
    assert_eq!(version(&expired), taken + 1);
    assert_eq!(
        expired["control"],
        json!({"holder":null,"yours":false,"until_ms":null})
    );
    let retaken = f.take().await;
    assert_eq!(retaken, taken + 2);
    let released = f
        .post(&f.desk, "control", json!({"action":"release"}))
        .await;
    assert_eq!(version(&released), retaken + 1);
    assert!(released["control"]["holder"].is_null());

    let old_version = f.take().await;
    let new = f.service.pair(f.id.clone(), "desk".into()).await.unwrap();
    assert_eq!(new["device"], desk["you"]);
    assert!(f.service.authenticate(&f.desk).await.is_err());
    let rotated = new["token"].as_str().unwrap();
    assert!(rotated.starts_with("mcd_"));
    assert_eq!(rotated.len(), 68);
    assert_eq!(f.state(rotated).await["control"]["yours"], true);

    let raw = std::fs::read_to_string(f.dir.join(FILE)).unwrap();
    for token in [&f.desk, &f.phone, rotated] {
        assert!(!raw.contains(token));
    }
    assert!(raw.contains(&hash(rotated)));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(f.dir.join(FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    f.service.unpair(f.id.clone(), "desk".into()).await.unwrap();
    assert!(f.service.authenticate(rotated).await.is_err());
    let current = f.state(&f.phone).await;
    assert_eq!(version(&current), old_version + 1);
    assert!(current["control"]["holder"].is_null());
}

#[tokio::test]
async fn concurrent_confirms_post_once_and_board_completion_becomes_one_envelope() {
    let f = Fixture::new().await;
    let draft = f.draft().await;
    let preview = &draft["errand"]["preview"];
    let expected = format!("{PROMPT}\n\n日本語のメモ");
    assert_eq!(preview["body"], expected);
    assert_eq!(preview["channel"], CHANNEL);
    assert_eq!(preview["digest"], hash(&format!("{CHANNEL}\n{expected}")));
    assert_eq!(f.board_len().await, 0);
    let mut wrong = confirmation(&draft);
    wrong["digest"] = json!("different");
    assert_eq!(
        f.post(&f.desk, "errand/confirm", wrong).await["error"]["code"],
        "digest_mismatch"
    );

    let (one, two) = tokio::join!(
        f.post(&f.desk, "errand/confirm", confirmation(&draft)),
        f.post(&f.desk, "errand/confirm", confirmation(&draft)),
    );
    assert_eq!(one, two);
    assert_eq!(
        f.post(&f.phone, "errand/confirm", confirmation(&draft))
            .await["version"],
        one["version"]
    );
    assert_eq!(one["errand"]["state"], "waiting");
    assert_eq!(f.board_len().await, 1);
    let task = f.last_task().await;
    let row = f
        .service
        .board
        .with({
            let task = task.clone();
            move |b| b.find(&task).unwrap().view()
        })
        .await
        .unwrap();
    assert_eq!(row["body"], expected);
    assert_eq!(row["author"], format!("companion-{}", &f.id[..8]));

    let agent = f.service.board.agent_for_test(VM_AGENT).await;
    f.act(&task, &agent, Action::Claim, "").await;
    let at = f.act(&task, &agent, Action::Done, "まとめ").await;
    let before = f.service.saved.lock().await.companions[&f.id].version;
    let reopened = f.reopen();
    let (desk, phone) = tokio::join!(
        f.read_from(&reopened, &f.desk),
        f.read_from(&reopened, &f.phone)
    );
    assert_eq!(version(&desk), before + 1);
    assert_eq!(desk["envelope"], phone["envelope"]);
    assert_eq!(desk["errand"]["finished_ms"], at);
    assert_eq!(desk["errand"]["state"], "done");
    assert_eq!(
        desk["envelope"],
        json!({
            "id":draft["errand"]["id"], "result":"まとめ",
            "source":{"kind":"openclaw-vm","vm":"openclaw-1","model":"org/model:1+dev"},
            "opened":false, "opened_ms":null,
        })
    );
    let opener = reopened.authenticate(&f.desk).await.ok().unwrap();
    let opened = reopened
        .http_post(
            opener,
            "envelope/open",
            json!({"id":desk["envelope"]["id"],"version":desk["version"]})
                .to_string()
                .as_bytes(),
            &f.app,
        )
        .await
        .ok()
        .unwrap();
    assert_eq!(opened["envelope"]["opened"], true);
    let other = reopened.authenticate(&f.phone).await.ok().unwrap();
    let retried = reopened
        .http_post(
            other,
            "envelope/open",
            json!({"id":desk["envelope"]["id"],"version":0})
                .to_string()
                .as_bytes(),
            &f.app,
        )
        .await
        .ok()
        .unwrap();
    assert_eq!(opened["version"], retried["version"]);
    assert_eq!(opened["envelope"], retried["envelope"]);
}

#[tokio::test]
async fn reconcile_recovers_both_confirmation_crash_windows() {
    for posted in [false, true] {
        let f = Fixture::new().await;
        let draft = f.draft().await;
        let at = now_ms();
        f.change_saved(move |c| {
            let e = c.errand.as_mut().unwrap();
            e.confirmed_ms = Some(at);
            e.state = Phase::Waiting;
            c.version += 1;
        })
        .await;
        let mut expected_task = None;
        if posted {
            let c = f.service.saved.lock().await.companions[&f.id].clone();
            let e = c.errand.unwrap();
            expected_task = Some(
                f.service
                    .board
                    .with(move |b| {
                        b.post_task(&c.board_agent, &e.preview.channel, &e.preview.body, at)
                            .unwrap()
                    })
                    .await
                    .unwrap(),
            );
        }
        let reopened = f.reopen();
        let (one, two) = tokio::join!(
            f.read_from(&reopened, &f.desk),
            f.read_from(&reopened, &f.phone)
        );
        assert_eq!(one["errand"]["state"], "waiting");
        assert_eq!(one["version"], draft["version"].as_u64().unwrap() + 1);
        assert_eq!(one["errand"], two["errand"]);
        assert_eq!(reopened.board.with(|b| b.last_seq()).await.unwrap(), 1);
        let repaired = reopened.saved.lock().await.companions[&f.id]
            .last_task_id
            .clone()
            .unwrap();
        if let Some(expected) = expected_task {
            assert_eq!(repaired, expected);
        }

        let retry = reopened.authenticate(&f.phone).await.ok().unwrap();
        let repeat = reopened
            .http_post(
                retry,
                "errand/confirm",
                confirmation(&draft).to_string().as_bytes(),
                &f.app,
            )
            .await
            .ok()
            .unwrap();
        assert_eq!(repeat["version"], one["version"]);
        let opened_again = f.reopen();
        assert_eq!(
            f.read_from(&opened_again, &f.desk).await["errand"],
            one["errand"]
        );
        assert_eq!(opened_again.board.with(|b| b.last_seq()).await.unwrap(), 1);
    }
}

#[tokio::test]
async fn a_repeated_memo_never_recovers_the_previous_errands_task() {
    let f = Fixture::new().await;
    let first = f.confirmed().await;
    let first_task = f.last_task().await;
    let agent = f.service.board.agent_for_test(VM_AGENT).await;
    f.act(&first_task, &agent, Action::Claim, "").await;
    f.act(&first_task, &agent, Action::Release, "Returned")
        .await;
    let second = f.draft().await;
    assert_ne!(first["errand"]["id"], second["errand"]["id"]);
    assert_eq!(first["errand"]["preview"], second["errand"]["preview"]);
    let count = f.board_len().await;
    let at = first["errand"]["confirmed_ms"].as_u64().unwrap();
    f.change_saved(move |c| {
        let e = c.errand.as_mut().unwrap();
        e.confirmed_ms = Some(at);
        e.state = Phase::Waiting;
        c.version += 1;
    })
    .await;
    assert_eq!(f.state(&f.desk).await["errand"]["state"], "waiting");
    assert_ne!(f.last_task().await, first_task);
    assert_eq!(f.board_len().await, count + 1);
}

#[tokio::test]
async fn memo_length_counts_trimmed_unicode_and_drafts_can_be_canceled() {
    let f = Fixture::new().await;
    let version = f.take().await;
    for memo in ["　 ".into(), "🌱".repeat(4001)] {
        let refused = f
            .post(&f.desk, "errand", json!({"version":version, "memo":memo}))
            .await;
        assert_eq!(refused["error"]["code"], "invalid_request");
    }
    let memo = "🌱".repeat(4000);
    let accepted = f
        .post(
            &f.desk,
            "errand",
            json!({"version":version,"memo":format!("  {memo}  ")}),
        )
        .await;
    assert_eq!(accepted["errand"]["memo"], memo);
    let canceled = f
        .post(
            &f.desk,
            "errand/cancel",
            json!({
                "version":accepted["version"], "id":accepted["errand"]["id"]
            }),
        )
        .await;
    assert!(canceled["errand"].is_null());
    assert_eq!(f.board_len().await, 0);
}

#[tokio::test]
async fn board_release_and_another_agents_result_fail_without_an_envelope() {
    for action in [Action::Release, Action::Done] {
        let f = Fixture::new().await;
        f.confirmed().await;
        let task = f.last_task().await;
        let name = if action == Action::Release {
            VM_AGENT
        } else {
            "another-agent"
        };
        let agent = f.service.board.agent_for_test(name).await;
        f.act(&task, &agent, Action::Claim, "").await;
        let claimed = f.state(&f.desk).await;
        assert_eq!(
            claimed["errand"]["state"],
            if action == Action::Release {
                "working"
            } else {
                "waiting"
            }
        );
        let at = f.act(&task, &agent, action, "The VM stopped").await;
        let failed = f.state(&f.desk).await;
        assert_eq!(failed["errand"]["state"], "failed");
        assert_eq!(failed["errand"]["finished_ms"], at);
        assert_eq!(
            failed["errand"]["error"],
            if action == Action::Release {
                "The VM stopped"
            } else {
                "Another agent finished the task"
            }
        );
        assert!(failed["envelope"].is_null());
        assert_eq!(version(&failed), version(&claimed) + 1);
        assert_eq!(f.state(&f.phone).await["version"], failed["version"]);
    }
}

#[tokio::test]
async fn shared_channels_are_refused_at_creation_preparation_and_confirmation() {
    let f = Fixture::new().await;
    let error = f
        .service
        .share(CHANNEL, "dummy-net")
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("mistl companion rm"));
    let draft = f.draft().await;

    // This bypasses the companion-aware command to simulate an older host.
    f.service.board.share_for_test(CHANNEL, "dummy-net").await;
    let attempted = f
        .post(&f.desk, "errand/confirm", confirmation(&draft))
        .await;
    assert_eq!(attempted["error"]["code"], "channel_shared");
    assert_eq!(attempted["state"], draft);
    assert_eq!(f.board_len().await, 0);
    let attempted = f
        .post(
            &f.desk,
            "errand",
            json!({"version":draft["version"],"memo":"another"}),
        )
        .await;
    assert_eq!(attempted["error"]["code"], "channel_shared");

    f.service.remove(f.id.clone()).await.unwrap();
    f.service
        .board
        .with(|b| b.unshare(CHANNEL).unwrap())
        .await
        .unwrap();
    let error = dispatch_as(
        Caller::Ipc,
        "companion.create",
        json!({"name":"Mochi","vm":VM}),
        &f.app,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("has been shared"), "{error}");
}

#[tokio::test]
async fn removed_vm_is_gone_in_list_and_leaves_a_waiting_errand() {
    let f = Fixture::new().await;
    let confirmed = f.confirmed().await;
    let task = f.last_task().await;
    let agent = f.service.board.agent_for_test(VM_AGENT).await;
    f.act(&task, &agent, Action::Claim, "").await;
    assert_eq!(f.state(&f.desk).await["errand"]["state"], "working");

    std::fs::remove_file(f.vm_dir().join("vm.json")).unwrap();
    let listed = dispatch_as(Caller::Ipc, "companion.ls", json!({}), &f.app)
        .await
        .unwrap();
    assert_eq!(listed["companions"][0]["id"], f.id);
    assert_eq!(listed["companions"][0]["vm_gone"], true);
    assert_eq!(listed["companions"][0]["errand"], "waiting");
    let gone = f.state(&f.phone).await;
    assert_eq!(gone["errand"]["id"], confirmed["errand"]["id"]);
    assert_eq!(
        gone["link"],
        json!({"mode":"request_only","reason":"The VM was removed"})
    );
}

#[tokio::test]
async fn state_long_poll_wakes_for_board_and_control_changes() {
    let f = Fixture::new().await;
    let initial = f.confirmed().await;
    let task = f.last_task().await;
    let agent = f.service.board.agent_for_test(VM_AGENT).await;
    let caller = f.service.authenticate(&f.phone).await.ok().unwrap();
    let poll = Some((version(&initial), Duration::from_secs(25)));
    let (observed, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(f.service.http_state(caller, poll, &f.app), async {
            while f.service.changed.receiver_count() == 0 {
                tokio::task::yield_now().await;
            }
            f.act(&task, &agent, Action::Claim, "").await;
        })
    })
    .await
    .unwrap();
    let observed = observed.ok().unwrap();
    assert_eq!(observed["errand"]["state"], "working");

    let session = f.service.authenticate(&f.phone).await.ok().unwrap();
    let poll = Some((version(&observed), Duration::from_secs(25)));
    let (observed, forced) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            f.service.http_state(session, poll, &f.app),
            f.post(&f.phone, "control", json!({"action":"take","force":true})),
        )
    })
    .await
    .unwrap();
    assert_eq!(observed.ok().unwrap()["version"], forced["version"]);
}

#[tokio::test]
async fn conversation_requires_live_link_and_keeps_idempotency_after_timeout() {
    let f = Fixture::new().await;
    let version = f.take().await;
    let body = json!({"version":version,"id":TURN,"text":"  hello  "});
    let refused = f.post(&f.desk, "conversation", body.clone()).await;
    assert_eq!(refused["error"]["code"], "request_only");
    let queued = f.say(TURN, "  hello  ").await;
    assert_eq!(queued["conversation"][0]["text"], "hello");
    assert_eq!(queued["conversation"][0]["state"], "waiting");
    let busy = f.say("b91e3b3d-bcc3-4ad2-8755-64bd38a28901", "more").await;
    assert_eq!(busy["error"]["code"], "turn_active");
    let repeat = f.post(&f.phone, "conversation", body.clone()).await;
    assert_eq!(repeat["version"], queued["version"]);

    f.change_saved(|c| c.conversation[0].created_ms = now_ms() - TURN_MS - 1)
        .await;
    let expired = f.state(&f.phone).await;
    assert_eq!(expired["conversation"][0]["state"], "failed");
    assert_eq!(
        expired["conversation"][0]["error"],
        "The VM did not answer in time"
    );
    assert_eq!(
        f.post(&f.phone, "conversation", body).await["version"],
        expired["version"]
    );
    assert_eq!(f.board_len().await, 0);
}
