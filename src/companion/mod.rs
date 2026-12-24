//! Durable state shared by the screens paired with one OpenClaw VM.

pub(crate) mod cli;
pub(crate) mod http;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, watch};
use tokio::time::{Instant, sleep, sleep_until};

use crate::board::{self, Board, TaskOutcome, Who, fresh_id, now_ms};
use crate::daemon::AppState;
use crate::vm::{self, CompanionLink, CompanionVm};
use crate::{statefile, web::auth::ct_eq};

const FILE: &str = "companion.json";
const CONTROL_MS: u64 = 60_000;
const TURN_MS: u64 = 15 * 60_000;
const TURN_LIMIT: usize = 50;
const PROMPT: &str = "Tidy up this memo into at most three short points. Keep to what it says and answer in its language.";

#[derive(Clone, Default, Deserialize, Serialize)]
struct Saved {
    companions: BTreeMap<String, Companion>,
    #[serde(skip)]
    reconciled: bool,
}

#[derive(Clone, Deserialize, Serialize)]
struct Companion {
    id: String,
    name: String,
    vm_id: String,
    vm: CompanionVm,
    board_agent: Who,
    board_key: String,
    devices: BTreeMap<String, Device>,
    version: u64,
    control: Option<Control>,
    #[serde(default)]
    spot: Spot,
    errand: Option<Errand>,
    last_task_id: Option<String>,
    envelope: Option<Envelope>,
    conversation: Vec<Turn>,
    #[serde(default)]
    retired_turns: BTreeMap<String, String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Device {
    id: String,
    name: String,
    token_hash: String,
}

impl Device {
    fn view(&self) -> Value {
        json!({"id":self.id, "name":self.name})
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Control {
    device: String,
    until_ms: u64,
}

/// Where the companion is or is heading. Screens know where that is.
#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Spot {
    #[default]
    Seat,
    Lamp,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Draft,
    Waiting,
    Working,
    Done,
    Failed,
}

impl Phase {
    fn active(self) -> bool {
        matches!(self, Self::Waiting | Self::Working)
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Preview {
    channel: String,
    body: String,
    digest: String,
    vm: String,
    model: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct Errand {
    id: String,
    state: Phase,
    memo: String,
    preview: Preview,
    created_ms: u64,
    confirmed_ms: Option<u64>,
    finished_ms: Option<u64>,
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    task_id: Option<String>,
}

impl Errand {
    fn view(&self) -> Value {
        json!({
            "id":self.id, "state":self.state, "memo":self.memo, "preview":self.preview,
            "created_ms":self.created_ms, "confirmed_ms":self.confirmed_ms,
            "finished_ms":self.finished_ms, "error":self.error,
        })
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Envelope {
    id: String,
    result: String,
    source: Source,
    opened: bool,
    opened_ms: Option<u64>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Source {
    kind: String,
    vm: String,
    model: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct Turn {
    id: String,
    device: String,
    text: String,
    state: Phase,
    reply: Option<String>,
    error: Option<String>,
    created_ms: u64,
}

impl Companion {
    fn holder(&self, now: u64) -> Option<(&Device, u64)> {
        let control = self.control.as_ref().filter(|c| c.until_ms > now)?;
        Some((self.devices.get(&control.device)?, control.until_ms))
    }

    fn renew(&mut self, device: &str, now: u64) {
        self.control = Some(Control {
            device: device.into(),
            until_ms: now + CONTROL_MS,
        });
    }

    fn view(&self, device: &Device, now: u64, link: &CompanionLink) -> Value {
        let holder = self.holder(now);
        json!({
            "api":1, "version":self.version,
            "companion":{"id":self.id, "name":self.name},
            "you":device.view(),
            "control":{
                "holder":holder.map(|(d, _)| d.view()),
                "yours":holder.is_some_and(|(d, _)| d.id == device.id),
                "until_ms":holder.map(|(_, until)| until)
            },
            "spot":self.spot, "link":link.view(), "errand":self.errand.as_ref().map(Errand::view),
            "envelope":self.envelope, "conversation":self.conversation,
        })
    }
}

fn hash(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn secret() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}

pub(crate) struct Service {
    dir: PathBuf,
    board: Arc<board::Service>,
    saved: Arc<Mutex<Saved>>,
    changed: watch::Sender<u64>,
}

pub(crate) async fn service(state: &Arc<AppState>) -> Result<Arc<Service>> {
    state
        .companion
        .get_or_try_init(|| async {
            let board = board::service(state).await?;
            let dir = crate::config::data_dir()?;
            tokio::task::spawn_blocking(move || Service::open(dir, board)).await?
        })
        .await
        .cloned()
}

impl Service {
    pub(crate) fn open(dir: PathBuf, board: Arc<board::Service>) -> Result<Arc<Self>> {
        statefile::restrict_existing(&dir.join(FILE));
        let saved = statefile::read(&dir, FILE)?;
        Ok(Arc::new(Self {
            dir,
            board,
            saved: Arc::new(Mutex::new(saved)),
            changed: watch::Sender::new(0),
        }))
    }

    // The owned guard stays with the disk operation even if its caller disconnects.
    async fn with<T: Send + 'static>(
        self: &Arc<Self>,
        run: impl FnOnce(&Self, &mut Saved, &mut Board) -> T + Send + 'static,
    ) -> Result<T> {
        let mut saved = self.saved.clone().lock_owned().await;
        let service = self.clone();
        self.board
            .with(move |board| {
                if !saved.reconciled {
                    service.reconcile_all(&mut saved, board)?;
                    saved.reconciled = true;
                }
                Ok(run(&service, &mut saved, board))
            })
            .await?
    }

    fn save(&self, saved: &mut Saved, next: Saved) -> Result<()> {
        statefile::write_private(&self.dir.join(FILE), &serde_json::to_vec_pretty(&next)?)?;
        *saved = next;
        self.changed.send_modify(|n| *n += 1);
        Ok(())
    }

    fn replace(&self, saved: &mut Saved, companion: Companion) -> Result<()> {
        let mut next = saved.clone();
        next.companions.insert(companion.id.clone(), companion);
        self.save(saved, next)
    }

    fn reconcile_all(&self, saved: &mut Saved, board: &mut Board) -> Result<()> {
        for id in saved.companions.keys().cloned().collect::<Vec<_>>() {
            self.reconcile(saved, board, &id, now_ms())?;
        }
        Ok(())
    }

    fn reconcile(&self, saved: &mut Saved, board: &mut Board, id: &str, now: u64) -> Result<()> {
        let mut next = saved.companions[id].clone();
        if next
            .errand
            .as_ref()
            .is_some_and(|e| e.confirmed_ms.is_some() && e.task_id.is_none())
        {
            self.link_task(saved, board, id)?;
            next = saved.companions[id].clone();
        }
        let mut changed = false;
        if let Some(errand) = next.errand.as_mut()
            && errand.state.active()
            && let Some(task) = &errand.task_id
        {
            let outcome = board.task_outcome(task, &next.vm.agent);
            let phase = match outcome {
                TaskOutcome::Waiting => Phase::Waiting,
                TaskOutcome::Working if vm::companion_vm_exists(&self.dir, &next.vm_id) => {
                    Phase::Working
                }
                TaskOutcome::Working => Phase::Waiting,
                TaskOutcome::Done { body, at } => {
                    errand.finished_ms = Some(at);
                    next.envelope = Some(Envelope {
                        id: errand.id.clone(),
                        result: body,
                        source: Source {
                            kind: "openclaw-vm".into(),
                            vm: errand.preview.vm.clone(),
                            model: errand.preview.model.clone(),
                        },
                        opened: false,
                        opened_ms: None,
                    });
                    Phase::Done
                }
                TaskOutcome::Returned { reason, at } => {
                    errand.finished_ms = Some(at);
                    errand.error = Some(if reason.trim().is_empty() {
                        "The VM returned the task".into()
                    } else {
                        reason
                    });
                    Phase::Failed
                }
                TaskOutcome::FinishedElsewhere { at } => {
                    errand.finished_ms = Some(at);
                    errand.error = Some("Another agent finished the task".into());
                    Phase::Failed
                }
            };
            if errand.state != phase {
                errand.state = phase;
                next.version += 1;
                changed = true;
            }
        }
        if let Some(turn) = next.conversation.last_mut()
            && turn.state.active()
            && now.saturating_sub(turn.created_ms) >= TURN_MS
        {
            turn.state = Phase::Failed;
            turn.error = Some("The VM did not answer in time".into());
            next.version += 1;
            changed = true;
        }
        if changed {
            self.replace(saved, next)?;
        }
        Ok(())
    }

    fn link_task(&self, saved: &mut Saved, board: &mut Board, id: &str) -> Result<()> {
        let mut next = saved.companions[id].clone();
        let errand = next.errand.as_mut().context("missing confirmed errand")?;
        let confirmed = errand.confirmed_ms.context("missing confirmation time")?;
        let Preview { channel, body, .. } = &errand.preview;
        if board.was_shared(channel) {
            return Ok(());
        }
        let task = match board.recover_task(
            &next.board_agent,
            channel,
            body,
            confirmed,
            next.last_task_id.as_deref(),
        ) {
            Some(task) => task,
            None => {
                let task = board.post_task(&next.board_agent, channel, body, confirmed)?;
                self.board.notify();
                task
            }
        };
        errand.task_id = Some(task.clone());
        next.last_task_id = Some(task);
        self.replace(saved, next)
    }

    pub(crate) async fn share(
        self: &Arc<Self>,
        channel: &str,
        net: &str,
        metadata: bool,
    ) -> Result<Value> {
        let (channel, net) = (channel.to_owned(), net.to_owned());
        self.with(move |s, saved, board| {
            ensure!(
                !saved.companions.values().any(|c| c.vm.board == channel),
                "channel {channel:?} belongs to a companion; remove it with `mistl companion rm` before sharing"
            );
            let result = board.share(&channel, &net, metadata)?;
            s.board.notify();
            Ok(result)
        }).await?
    }

    async fn create(
        self: &Arc<Self>,
        name: String,
        vm_id: String,
        vm: CompanionVm,
    ) -> Result<Value> {
        self.with(move |s, saved, board| {
            s.reconcile_all(saved, board)?;
            ensure!(
                !saved.companions.values().any(|c| c.vm_id == vm_id),
                "VM {vm_id} already has a companion"
            );
            ensure!(
                !board.was_shared(&vm.board),
                "channel {:?} has been shared; use a VM with a private channel",
                vm.board
            );
            let id = fresh_id();
            let board_key = secret();
            let board_agent =
                board.register_agent(&format!("companion-{}", &id[..8]), &board_key)?;
            s.replace(
                saved,
                Companion {
                    id: id.clone(),
                    name,
                    vm_id,
                    vm,
                    board_agent,
                    board_key,
                    devices: BTreeMap::new(),
                    version: 1,
                    control: None,
                    spot: Spot::default(),
                    errand: None,
                    last_task_id: None,
                    envelope: None,
                    conversation: Vec::new(),
                    retired_turns: BTreeMap::new(),
                },
            )?;
            Ok(json!({"id":id}))
        })
        .await?
    }

    async fn list(self: &Arc<Self>, app: &AppState) -> Result<Value> {
        let companions = self
            .with(|s, saved, board| {
                s.reconcile_all(saved, board)?;
                anyhow::Ok(saved.companions.values().cloned().collect::<Vec<_>>())
            })
            .await??;
        let mut rows = Vec::new();
        for c in companions {
            let link = vm::companion_link(&self.dir, &c.vm_id, app.network.permitted()).await;
            let devices: Vec<_> = c.devices.values().map(Device::view).collect();
            rows.push(json!({
                "id":c.id, "name":c.name, "vm":c.vm_id, "vm_name":c.vm.name,
                "vm_gone":!vm::companion_vm_exists(&self.dir, &c.vm_id),
                "devices":devices, "link":link.view(), "version":c.version,
                "errand":c.errand.as_ref().map(|e| e.state),
                "control":c.holder(now_ms()).map(|(d, _)| d.view()),
            }));
        }
        Ok(json!({"companions":rows}))
    }

    async fn pair(self: &Arc<Self>, id: String, name: String) -> Result<Value> {
        self.with(move |s, saved, board| {
            let id = resolve(saved, &id)?;
            s.reconcile(saved, board, &id, now_ms())?;
            let mut next = saved.companions[&id].clone();
            let token = format!("mcd_{}", secret());
            let device = next
                .devices
                .values()
                .find(|d| d.name == name)
                .map_or_else(fresh_id, |d| d.id.clone());
            let device = Device {
                id: device,
                name,
                token_hash: hash(&token),
            };
            let value = json!({"id":id, "device":device.view(), "token":token});
            next.devices.insert(device.id.clone(), device);
            s.replace(saved, next)?;
            Ok(value)
        })
        .await?
    }

    async fn unpair(self: &Arc<Self>, id: String, device: String) -> Result<Value> {
        self.with(move |s, saved, board| {
            let id = resolve(saved, &id)?;
            let now = now_ms();
            s.reconcile(saved, board, &id, now)?;
            let mut next = saved.companions[&id].clone();
            let device = next
                .devices
                .values()
                .find(|d| d.name == device)
                .with_context(|| format!("no device named {device:?}"))?
                .id
                .clone();
            if next.control.as_ref().is_some_and(|c| c.device == device) {
                if next.holder(now).is_some() {
                    next.version += 1;
                }
                next.control = None;
            }
            next.devices.remove(&device);
            s.replace(saved, next)?;
            Ok(json!({"unpaired":true}))
        })
        .await?
    }

    async fn remove(self: &Arc<Self>, id: String) -> Result<Value> {
        self.with(move |s, saved, board| {
            let id = resolve(saved, &id)?;
            s.reconcile(saved, board, &id, now_ms())?;
            let mut next = saved.clone();
            next.companions.remove(&id);
            s.save(saved, next)?;
            Ok(json!({"removed":true}))
        })
        .await?
    }

    pub(crate) async fn reconcile_vm(self: &Arc<Self>, vm_id: &str) -> Result<()> {
        let vm_id = vm_id.to_owned();
        self.with(move |s, saved, board| {
            if let Some(id) = companion_for_vm(saved, &vm_id) {
                s.reconcile(saved, board, &id, now_ms())?;
            }
            anyhow::Ok(())
        })
        .await?
    }

    pub(crate) async fn talk_next(self: &Arc<Self>, vm_id: &str) -> Result<Option<Value>> {
        let vm_id = vm_id.to_owned();
        let mut changes = self.changed.subscribe();
        let mut board_changes = self.board.changes();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let vm_id = vm_id.clone();
            let (answer, lost) = self.with(move |s, saved, board| {
                let Some(id) = companion_for_vm(saved, &vm_id) else {
                    return anyhow::Ok((None, false));
                };
                let was_working = saved.companions[&id].conversation.last().is_some_and(|t| t.state == Phase::Working);
                s.reconcile(saved, board, &id, now_ms())?;
                let mut next = saved.companions[&id].clone();
                let Some(turn) = next.conversation.last_mut().filter(|t| t.state.active()) else {
                    return Ok((None, was_working));
                };
                let (answer, lost) = if turn.state == Phase::Working {
                    turn.state = Phase::Failed;
                    turn.error = Some("the VM stopped while answering".into());
                    (None, true)
                } else {
                    turn.state = Phase::Working;
                    (Some(json!({"id":turn.id, "text":turn.text, "session":format!("companion-{id}")})), false)
                };
                next.version += 1;
                s.replace(saved, next)?;
                Ok((answer, lost))
            }).await??;
            if answer.is_some() || lost || Instant::now() >= deadline {
                return Ok(answer);
            }
            tokio::select! {
                _ = changes.changed() => {}
                _ = board_changes.changed() => {}
                _ = sleep_until(deadline) => {}
            }
        }
    }

    pub(crate) async fn talk_done(
        self: &Arc<Self>,
        vm_id: &str,
        turn_id: String,
        result: Result<String, String>,
    ) -> Result<bool> {
        let vm_id = vm_id.to_owned();
        self.with(move |s, saved, board| {
            let Some(id) = companion_for_vm(saved, &vm_id) else {
                return Ok(false);
            };
            s.reconcile(saved, board, &id, now_ms())?;
            let mut next = saved.companions[&id].clone();
            let Some(turn) = next
                .conversation
                .last_mut()
                .filter(|t| t.id == turn_id && t.state == Phase::Working)
            else {
                return Ok(false);
            };
            match result {
                Ok(reply) => {
                    turn.state = Phase::Done;
                    turn.reply = Some(reply);
                }
                Err(error) => {
                    turn.state = Phase::Failed;
                    turn.error = Some(error);
                }
            }
            next.version += 1;
            s.replace(saved, next)?;
            Ok(true)
        })
        .await?
    }
}

fn companion_for_vm(saved: &Saved, vm_id: &str) -> Option<String> {
    saved
        .companions
        .values()
        .find(|c| c.vm_id == vm_id)
        .map(|c| c.id.clone())
}

fn resolve(saved: &Saved, id: &str) -> Result<String> {
    saved
        .companions
        .get(id)
        .map(|c| c.id.clone())
        .with_context(|| format!("no companion with id {id:?}"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateArgs {
    name: String,
    vm: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceArgs {
    id: String,
    device: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdArgs {
    id: String,
}

fn display_name(name: String) -> Result<String> {
    let name = name.trim();
    ensure!(
        !name.is_empty() && !name.chars().any(char::is_control),
        "use a nonempty name without control characters"
    );
    Ok(name.into())
}

pub(crate) async fn handle(cmd: &str, args: Value, app: &Arc<AppState>) -> Result<Value> {
    match cmd {
        "companion.create" => {
            let CreateArgs { name, vm } =
                serde_json::from_value(args).context("invalid companion arguments")?;
            let name = display_name(name)?;
            let _vm = vm::lock_vm(&vm).await?;
            let s = service(app).await?;
            let (binding, _) = vm::companion_vm(&s.dir, &vm, app.network.permitted()).await?;
            s.create(name, vm, binding).await
        }
        "companion.ls" => service(app).await?.list(app).await,
        "companion.pair" | "companion.unpair" => {
            let DeviceArgs { id, device } =
                serde_json::from_value(args).context("invalid companion arguments")?;
            let device = display_name(device)?;
            let s = service(app).await?;
            if cmd == "companion.pair" {
                s.pair(id, device).await
            } else {
                s.unpair(id, device).await
            }
        }
        "companion.rm" => {
            let IdArgs { id } =
                serde_json::from_value(args).context("invalid companion arguments")?;
            service(app).await?.remove(id).await
        }
        _ => bail!("unknown command: {cmd}"),
    }
}

#[cfg(test)]
pub(crate) mod tests;
