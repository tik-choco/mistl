//! Daemon startup, room lifetimes and local IPC for AgentNet.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, OnceCell};

use crate::config::{AgentNetAccept, AgentNetConfig};
use crate::daemon::AppState;
use crate::identity::{self, Identity};
use crate::net::{self, RoomUse};

use super::card::Card;
use super::hooks::Hooks;
use super::journal::{DEFAULT_LIMIT, Journal, MAX_LIMIT};
use super::membership::{DEFAULT_TTL, Role};
use super::policy::DEFAULT_TIMEOUT_SECS;
use super::private::{Invite, PrivateNetwork, PrivatePolicy};
use super::pubsub::Publication;
use super::runner::ConfiguredExecutor;
use super::store::{SavedNetwork, Store};
use super::transport::MistTransport;
use super::wire::{self, BROADCAST, Op};
use super::{Engine, GLOBAL, GLOBAL_ROOM, now_ms};

static ENGINES: Mutex<BTreeMap<String, Arc<Engine>>> = Mutex::const_new(BTreeMap::new());
static STORE: OnceCell<Arc<Store>> = OnceCell::const_new();
static JOURNAL: OnceCell<Arc<Journal>> = OnceCell::const_new();
static HOOKS: OnceCell<Arc<Hooks>> = OnceCell::const_new();

async fn store() -> Result<&'static Arc<Store>> {
    STORE
        .get_or_try_init(|| async { Ok(Arc::new(Store::load(crate::config::data_dir()?)?)) })
        .await
}

async fn journal() -> Result<Arc<Journal>> {
    JOURNAL
        .get_or_try_init(|| async {
            tokio::task::spawn_blocking(|| Ok(Arc::new(Journal::open(crate::config::data_dir()?)?)))
                .await?
        })
        .await
        .cloned()
}

async fn hooks(state: &Arc<AppState>) -> Result<&'static Arc<Hooks>> {
    HOOKS
        .get_or_try_init(|| async {
            let state = Arc::downgrade(state);
            tokio::task::spawn_blocking(move || {
                Ok(Arc::new(Hooks::open(
                    &crate::config::data_dir()?,
                    move |net| {
                        let state = state.upgrade()?;
                        let config = state.config().agentnet;
                        (state.network.permitted()
                            && config.enabled
                            && (net != GLOBAL || config.global))
                            .then_some(config.hook_allow_external)
                    },
                )?))
            })
            .await?
        })
        .await
}

async fn engine_hooks(state: &Arc<AppState>) -> Option<Arc<Hooks>> {
    match hooks(state).await {
        Ok(hooks) => Some(hooks.clone()),
        Err(error) => {
            tracing::warn!(%error, "AgentNet hook state could not be opened");
            None
        }
    }
}

async fn announce_hook_change(net: &str) {
    if let Some(engine) = ENGINES.lock().await.get(net) {
        engine.send_card(BROADCAST, false);
    }
}

fn configured(state: &AppState) -> Result<AgentNetConfig> {
    let config = state.config().agentnet;
    ensure!(config.enabled, "agentnet is disabled");
    config.validate()?;
    Ok(config)
}

fn start_engine(
    state: &Arc<AppState>,
    identity: Arc<Identity>,
    config: AgentNetConfig,
    room: String,
    private: Option<PrivateNetwork>,
    journal: Arc<Journal>,
    hooks: Option<Arc<Hooks>>,
) -> Arc<Engine> {
    let engine = Engine::start(
        identity,
        config,
        Arc::new(MistTransport::new(room)),
        Arc::new(ConfiguredExecutor::new(state.clone())),
        private,
        Some(journal),
        hooks,
    );
    if engine.private.is_some() {
        let (state, engine) = (state.clone(), engine.clone());
        tokio::spawn(async move {
            match crate::board::service(&state).await {
                Ok(board) => {
                    super::board::attach(&engine, board.clone());
                    match super::board::place(&engine) {
                        Ok(place) => {
                            let stopped = engine.stopped.clone();
                            drop(engine);
                            crate::board::vault::keep(board, state, place, stopped).await;
                        }
                        Err(error) => {
                            tracing::warn!(%error, "shared board channels are not kept");
                        }
                    }
                }
                Err(error) => tracing::warn!(%error, "shared board channels are not synced"),
            }
        });
    }
    engine
}

pub(crate) async fn has_private_network(net: &str) -> Result<bool> {
    Ok(store().await?.get(net).is_some())
}

/// Ask the daemon `owner` on `net` to change a task it created.
pub(crate) async fn board_task(
    state: &Arc<AppState>,
    net: &str,
    owner: &str,
    who: &crate::board::Who,
    request: crate::board::TaskRequest,
) -> Result<Option<u64>> {
    service(state, net)
        .await?
        .board_task(owner, who, request)
        .await
}

fn validate_card(
    config: &AgentNetConfig,
    identity: &Identity,
    private: Option<&PrivateNetwork>,
) -> Result<()> {
    let now = now_ms();
    let card = Card::local(config, Vec::new(), now);
    let (net, cipher) = private.map_or((GLOBAL, None), |private| {
        (private.network.network_id.as_str(), Some(&private.cipher))
    });
    wire::build_with_cipher(identity, Op::Announce, net, BROADCAST, now, &card, cipher)
        .context("invalid local agentnet card")?;
    Ok(())
}

async fn service(state: &Arc<AppState>, id: &str) -> Result<Arc<Engine>> {
    let config = configured(state)?;
    ensure!(
        id != GLOBAL || config.global,
        "agentnet global network is disabled"
    );
    state.network.require_online()?;
    let mut engines = ENGINES.lock().await;
    if let Some(engine) = engines.get(id) {
        engine.ensure_active()?;
        return Ok(engine.clone());
    }
    let identity = identity::current(state)
        .await
        .context("agentnet identity")?;
    let private = if id == GLOBAL {
        None
    } else {
        let store = store().await?;
        let saved = store.get(id).context("unknown private agentnet network")?;
        let private = PrivateNetwork::new(saved, store.clone(), identity.did(), now_ms())?;
        ensure!(
            private.local_active(now_ms()),
            "local agentnet membership is inactive"
        );
        Some(private)
    };
    let room = private
        .as_ref()
        .map_or_else(|| GLOBAL_ROOM.into(), |private| private.network.room());
    validate_card(&config, &identity, private.as_ref())?;
    let journal = journal().await?;
    net::ensure_started(state, RoomUse::AgentNet, room.clone()).await?;
    let engine = start_engine(
        state,
        identity,
        config,
        room,
        private,
        journal,
        engine_hooks(state).await,
    );
    engines.insert(id.into(), engine.clone());
    Ok(engine)
}

pub(crate) fn spawn_background(state: Arc<AppState>) {
    let config = state.config().agentnet;
    if !config.enabled || !state.network.permitted() {
        return;
    }
    tokio::spawn(async move {
        if config.global
            && let Err(error) = service(&state, GLOBAL).await
        {
            tracing::warn!(%error, "agentnet global startup failed");
        }
        match store().await {
            Ok(store) => {
                for saved in store.list() {
                    let id = saved.invite.network.network_id;
                    if let Err(error) = service(&state, &id).await {
                        tracing::warn!(net = %id, %error, "agentnet private startup failed");
                    }
                }
            }
            Err(error) => tracing::warn!(%error, "agentnet private state could not be read"),
        }
    });
}

async fn install(state: &Arc<AppState>, invite: Invite, identity: Arc<Identity>) -> Result<Value> {
    let config = configured(state)?;
    let store = store().await?;
    let journal = journal().await?;
    let hooks = engine_hooks(state).await;
    let network = invite.network.clone();
    let id = &network.network_id;
    let now = now_ms();
    let mut engines = ENGINES.lock().await;
    // Freeze revocation updates while replacing an active local credential.
    {
        let existing = engines.get(id);
        let _processing = existing.map(|engine| engine.processing());
        let mut saved = SavedNetwork {
            invite,
            policy: PrivatePolicy::default(),
        };
        let current = store.get(id);
        if let Some(current) = &current {
            ensure!(
                saved.invite.network == current.invite.network,
                "invite conflicts with saved network"
            );
            saved.policy = current.policy.clone();
            saved.invite.merge_revocation(&current.invite, now)?;
        }
        let private = PrivateNetwork::new(saved.clone(), store.clone(), identity.did(), now)?;
        ensure!(
            private.local_active(now),
            "local agentnet membership is revoked"
        );
        validate_card(&config, &identity, Some(&private))?;
        match current {
            Some(current) if current.invite.same_membership(&saved.invite) => {}
            Some(_) => {
                store.edit(id, |entry| *entry = saved)?;
                if let Some(engine) = existing {
                    engine.stop();
                    let next = start_engine(
                        state,
                        identity.clone(),
                        config,
                        network.room(),
                        Some(private),
                        journal,
                        hooks,
                    );
                    drop(_processing);
                    engines.insert(id.clone(), next);
                }
            }
            None => store.insert(saved)?,
        }
    }
    drop(engines);
    match service(state, id).await {
        Ok(_) => Ok(json!({ "net": id, "name": network.name, "joined": true })),
        Err(error) => Ok(json!({
            "net": id, "name": network.name, "joined": false, "error": error.to_string(),
        })),
    }
}

async fn leave(id: &str) -> Result<Value> {
    ensure!(id != GLOBAL, "cannot leave the global network");
    let store = store().await?;
    let mut engines = ENGINES.lock().await;
    if let Some(engine) = engines.get(id) {
        let private = engine
            .private
            .as_ref()
            .context("cannot leave the global network")?;
        net::leave_room(RoomUse::AgentNet, &private.network.room()).await?;
        let result = {
            let _processing = engine.processing();
            let result = store.remove(id);
            engine.stop();
            result
        };
        engines.remove(id);
        result?;
    } else {
        store.remove(id)?;
    }
    Ok(json!({ "net": id, "joined": false }))
}

fn running(engine: &Engine, config: &AgentNetConfig, online: bool) -> bool {
    online
        && config.enabled
        && (engine.network != GLOBAL || config.global)
        && engine.ensure_active().is_ok()
}

fn network_summary(
    saved: &SavedNetwork,
    engine: Option<&Arc<Engine>>,
    config: &AgentNetConfig,
    online: bool,
) -> Value {
    let network = &saved.invite.network;
    let active = engine.filter(|engine| running(engine, config, online));
    json!({
        "net": network.network_id, "name": network.name, "owner": network.owner,
        "joined": engine.is_some() && online && config.enabled,
        "active": active.is_some(), "peers": active.map_or(0, |engine| engine.peers().len()),
        "role": saved.invite.credential["role"], "exp": saved.invite.credential["exp"],
        "revocation_version": saved.invite.revocation.as_ref().map_or(0, |list| list["version"].as_u64().unwrap_or(0)),
        "policy": saved.policy,
    })
}

async fn status(state: &AppState, selected: Option<&str>) -> Result<Value> {
    let config = state.config().agentnet;
    let online = state.network.permitted();
    let engines = ENGINES.lock().await;
    let global = engines
        .get(GLOBAL)
        .filter(|engine| running(engine, &config, online));
    let mut networks = Vec::new();
    if config.global && selected.is_none_or(|id| id == GLOBAL) {
        networks.push(json!({
            "net": GLOBAL, "room": GLOBAL_ROOM, "name": config.name,
            "joined": global.is_some(), "active": global.is_some(),
            "peers": global.map_or(0, |engine| engine.peers().len()),
        }));
    }
    let mut private_state_error = None;
    if selected != Some(GLOBAL) {
        match store().await {
            Ok(store) => networks.extend(
                store
                    .list()
                    .iter()
                    .filter(|saved| selected.is_none_or(|id| id == saved.invite.network.network_id))
                    .map(|saved| {
                        network_summary(
                            saved,
                            engines.get(&saved.invite.network.network_id),
                            &config,
                            online,
                        )
                    }),
            ),
            Err(error) => private_state_error = Some(error.to_string()),
        }
    }
    let joined = networks.iter().any(|entry| entry["joined"] == true);
    let active = networks.iter().any(|entry| entry["active"] == true);
    let peers: u64 = networks
        .iter()
        .filter_map(|entry| entry["peers"].as_u64())
        .sum();
    let mut result = json!({
        "enabled": config.enabled, "global": config.global, "joined": joined, "active": active,
        "net": selected.unwrap_or(GLOBAL), "name": config.name,
        "did": engines.values().next().map(|engine| engine.identity.did()),
        "peers": peers, "networks": networks,
    });
    if selected.is_none_or(|id| id == GLOBAL) {
        result["room"] = json!(GLOBAL_ROOM);
    }
    if let Some(error) = private_state_error {
        result["private_state_error"] = json!(error);
    }
    Ok(result)
}

fn net_arg(args: &Value) -> Result<Option<&str>> {
    let net = args
        .get("net")
        .filter(|value| !value.is_null())
        .map(|value| value.as_str().context("invalid agentnet network ID"))
        .transpose()?;
    ensure!(net.is_none_or(valid_net), "invalid agentnet network ID");
    Ok(net)
}

pub(crate) fn valid_net(net: &str) -> bool {
    net == GLOBAL || wire::valid_id(net)
}

#[derive(Deserialize)]
struct CallArgs {
    cap: String,
    to: Option<String>,
    timeout: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishArgs {
    net: Option<String>,
    topic: String,
    data: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PollArgs {
    net: Option<String>,
    topic: String,
    #[serde(default)]
    wait_secs: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HookAddArgs {
    net: Option<String>,
    pattern: String,
    url: String,
}

#[derive(Deserialize)]
struct AgreementArgs {
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct InviteArgs {
    did: String,
    #[serde(default)]
    role: Role,
    ttl: Option<u64>,
}

#[derive(Deserialize)]
struct PolicyArgs {
    accept: Option<AgentNetAccept>,
    allow: Option<Vec<String>>,
    deny: Option<Vec<String>>,
}

async fn set_policy(id: &str, args: PolicyArgs) -> Result<PrivatePolicy> {
    let engines = ENGINES.lock().await;
    let store = store().await?;
    let mut policy = store
        .get(id)
        .context("unknown private agentnet network")?
        .policy;
    if args.accept.is_none() && args.allow.is_none() && args.deny.is_none() {
        return Ok(policy);
    }
    if let Some(accept) = args.accept {
        policy.accept = accept;
    }
    if let Some(allow) = args.allow {
        policy.allow = allow;
    }
    if let Some(deny) = args.deny {
        policy.deny = deny;
    }
    if let Some(engine) = engines.get(id) {
        let _processing = engine.processing();
        engine
            .private
            .as_ref()
            .expect("private network")
            .policy(policy.clone())?;
    } else {
        policy.validate()?;
        store.edit(id, |saved| saved.policy = policy.clone())?;
    }
    Ok(policy)
}

async fn peers(state: &AppState, selected: Option<&str>, cap: Option<&str>) -> Result<Vec<Value>> {
    let config = state.config().agentnet;
    let online = state.network.permitted();
    ensure!(
        cap.is_none_or(super::valid_cap),
        "invalid agentnet capability"
    );
    let engines = ENGINES.lock().await;
    let mut peers = Vec::new();
    for (id, engine) in engines.iter().filter(|(id, engine)| {
        selected.is_none_or(|net| net == *id) && running(engine, &config, online)
    }) {
        for peer in engine.discover(cap)? {
            let mut peer = serde_json::to_value(peer)?;
            peer["net"] = json!(id);
            peers.push(peer);
        }
    }
    Ok(peers)
}

async fn agreements(net: Option<&str>, limit: usize) -> Result<Vec<super::agreement::Record>> {
    ensure!(
        (1..=MAX_LIMIT).contains(&limit),
        "agentnet agreement limit must be 1–{MAX_LIMIT}"
    );
    let journal = journal().await?;
    let net = net.map(str::to_owned);
    tokio::task::spawn_blocking(move || journal.recent(net.as_deref(), limit)).await?
}

pub(crate) async fn handle(cmd: &str, args: Value, state: &Arc<AppState>) -> Result<Value> {
    let selected = net_arg(&args)?;
    let id = selected.unwrap_or(GLOBAL);
    match cmd {
        "agentnet.status" => status(state, selected).await,
        "agentnet.peers" => {
            let cap = args
                .get("cap")
                .filter(|value| !value.is_null())
                .map(|value| value.as_str().context("invalid agentnet capability"))
                .transpose()?;
            Ok(json!({ "net": selected, "peers": peers(state, selected, cap).await? }))
        }
        "agentnet.agreements" => {
            let args = AgreementArgs::deserialize(&args).context("invalid agreement arguments")?;
            let records = agreements(selected, args.limit.unwrap_or(DEFAULT_LIMIT)).await?;
            Ok(json!({ "net": selected, "agreements": records }))
        }
        "agentnet.hook.add" => {
            let args =
                HookAddArgs::deserialize(&args).context("invalid AgentNet hook arguments")?;
            let id = args.net.as_deref().unwrap_or(GLOBAL);
            if id != GLOBAL {
                ensure!(
                    store().await?.get(id).is_some(),
                    "unknown private agentnet network"
                );
            }
            let hooks = hooks(state).await?.clone();
            let allow_external = state.config().agentnet.hook_allow_external;
            let (info, secret) = tokio::task::spawn_blocking(move || {
                hooks.add(
                    args.net.as_deref().unwrap_or(GLOBAL),
                    &args.pattern,
                    &args.url,
                    allow_external,
                )
            })
            .await??;
            announce_hook_change(&info.net).await;
            Ok(json!({ "hook": info, "secret": secret }))
        }
        "agentnet.hook.ls" => Ok(json!({ "hooks": hooks(state).await?.list(selected) })),
        "agentnet.hook.rm" => {
            let id = args["id"].as_str().context("missing AgentNet hook ID")?;
            ensure!(wire::valid_id(id), "invalid AgentNet hook ID");
            let id = id.to_owned();
            let hooks = hooks(state).await?.clone();
            let info = tokio::task::spawn_blocking(move || hooks.remove(&id)).await??;
            announce_hook_change(&info.net).await;
            Ok(json!({ "removed": info.id }))
        }
        "agentnet.overview" => {
            let mut overview = status(state, selected).await?;
            overview["cards"] = json!(peers(state, selected, None).await?);
            overview["agreements"] = match agreements(selected, DEFAULT_LIMIT).await {
                Ok(records) => json!(
                    records
                        .into_iter()
                        .map(|record| json!({
                            "net": record.net, "task": record.task, "role": record.role,
                            "recorded_ms": record.recorded_ms, "outcome": record.outcome,
                        }))
                        .collect::<Vec<_>>()
                ),
                Err(error) => {
                    overview["journal_error"] = json!(error.to_string());
                    json!([])
                }
            };
            Ok(overview)
        }
        "agentnet.call" => {
            let call = CallArgs::deserialize(&args).context("invalid agentnet call arguments")?;
            let input = args.get("input").context("missing agentnet input")?.clone();
            let result = service(state, id)
                .await?
                .call(
                    &call.cap,
                    input,
                    call.to.as_deref(),
                    call.timeout.unwrap_or(DEFAULT_TIMEOUT_SECS),
                )
                .await?;
            Ok(serde_json::to_value(result)?)
        }
        "agentnet.publish" => {
            let publish = PublishArgs::deserialize(&args).context("invalid publication")?;
            service(state, publish.net.as_deref().unwrap_or(GLOBAL))
                .await?
                .publish(Publication {
                    topic: publish.topic,
                    data: publish.data,
                })
                .await?;
            Ok(json!({ "ok": true }))
        }
        "agentnet.subscribe" => {
            let topic = args["topic"].as_str().context("missing agentnet topic")?;
            service(state, id).await?.subscribe(topic)?;
            Ok(json!({ "ok": true }))
        }
        "agentnet.poll" => {
            let poll = PollArgs::deserialize(&args).context("invalid poll arguments")?;
            let publication = service(state, poll.net.as_deref().unwrap_or(GLOBAL))
                .await?
                .poll(&poll.topic, poll.wait_secs)
                .await?;
            Ok(json!({ "publication": publication }))
        }
        "agentnet.net.create" => {
            configured(state)?;
            let name = args["name"]
                .as_str()
                .context("missing private network name")?;
            let identity = identity::current(state).await?;
            let invite = Invite::create(&identity, name.into(), now_ms())?;
            install(state, invite, identity).await
        }
        "agentnet.net.join" => {
            configured(state)?;
            let invite =
                Invite::decode(args["invite"].as_str().context("missing agentnet invite")?)?;
            install(state, invite, identity::current(state).await?).await
        }
        "agentnet.net.leave" => leave(id).await,
        "agentnet.net.list" => {
            let store = store().await?;
            let config = state.config().agentnet;
            let engines = ENGINES.lock().await;
            let networks: Vec<_> = store
                .list()
                .iter()
                .map(|saved| {
                    network_summary(
                        saved,
                        engines.get(&saved.invite.network.network_id),
                        &config,
                        state.network.permitted(),
                    )
                })
                .collect();
            Ok(json!({ "networks": networks }))
        }
        "agentnet.net.invite" => {
            ensure!(id != GLOBAL, "select a private network");
            let args = InviteArgs::deserialize(&args).context("invite requires an invitee DID")?;
            let engine = service(state, id).await?;
            let _processing = engine.processing();
            engine.ensure_active()?;
            let invite = engine.private.as_ref().expect("private network").invite(
                &engine.identity,
                &args.did,
                args.role,
                args.ttl.unwrap_or(DEFAULT_TTL),
                now_ms(),
            )?;
            Ok(json!({ "invite": invite }))
        }
        "agentnet.net.revoke" => {
            ensure!(id != GLOBAL, "select a private network");
            let target = args["did"]
                .as_str()
                .context("missing DID or credential ID to revoke")?;
            let engine = service(state, id).await?;
            let private = engine.private.as_ref().expect("private network");
            let wire = {
                let _processing = engine.processing();
                engine.ensure_active()?;
                let now = now_ms();
                let wire = private.revocation_for(&engine.identity, target, now)?;
                engine.apply_revocation(private, &wire, now)?;
                wire
            };
            // Peers that miss the broadcast learn the snapshot on their next hello.
            let broadcast = engine.send(Op::Revoke, BROADCAST, &wire).await.is_ok();
            Ok(json!({ "net": id, "version": wire["version"], "broadcast": broadcast }))
        }
        "agentnet.net.policy" => {
            let args = PolicyArgs::deserialize(&args).context("invalid private network policy")?;
            Ok(json!({ "net": id, "policy": set_policy(id, args).await? }))
        }
        _ => bail!("unknown command: {cmd}"),
    }
}
