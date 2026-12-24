//! Membership and lifecycle. Take SESSIONS before any session locks. IPC
//! handlers keep their guard until the operation finishes. Transport callbacks
//! and drain tasks only take per-room locks, never SESSIONS.

use std::sync::{Arc, LazyLock, atomic::Ordering};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tracing::warn;

use super::session::{NoticeKind, PreparedSession, SessionContext, generate_room_id};
use super::{DRAIN_INTERVAL, RoomStore, default_room_store_path};
use crate::config::TunnelConfig;
use crate::daemon::AppState;

pub(super) static SESSIONS: LazyLock<RwLock<Sessions>> = LazyLock::new(Default::default);

pub(super) struct RunningSession {
    pub ctx: SessionContext,
    drain_task: JoinHandle<()>,
    stdio_executor: Option<super::session::StdioExecutor>,
}

impl RunningSession {
    async fn build(state: &Arc<AppState>, prepared: PreparedSession) -> Self {
        let ctx = SessionContext::build(state, prepared).await;
        let stdio_executor = super::session::maybe_start_stdio_executor(state, &ctx);
        if stdio_executor.is_some() {
            tracing::info!(room = %ctx.room, "tunnel: stdio remote execution is ENABLED");
        }
        let drain = ctx.clone();
        let drain_task = tokio::spawn(async move {
            loop {
                drain.drain_and_apply_outcomes().await;
                drain.graph_tick().await;
                tokio::time::sleep(DRAIN_INTERVAL).await;
            }
        });
        Self {
            ctx,
            drain_task,
            stdio_executor,
        }
    }

    async fn close(self) {
        // Let any mutation finish before cancelling the drain. Incoming
        // proposal tasks also check closed under this same lock.
        let graph = self.ctx.manager.graph();
        let _guard = graph.mutation.lock().await;
        graph.closed.store(true, Ordering::Release);
        self.drain_task.abort();
        let _ = self.drain_task.await;
        self.ctx.pending_auth.close().await;
        if let Some((executor, task)) = self.stdio_executor {
            executor.close();
            let _ = task.await;
        }
        for forward in self.ctx.controller.list_forwards().await {
            let _ = self.ctx.controller.remove_forward(&forward.key).await;
        }
        self.ctx.manager.close().await;
    }
}

pub(super) struct Slot {
    pub room: String,
    pub session: Result<RunningSession, String>,
}

#[derive(Default)]
pub(super) struct Sessions(pub Vec<Slot>);

impl Sessions {
    pub fn live(&self) -> impl Iterator<Item = &SessionContext> {
        self.0
            .iter()
            .filter_map(|s| s.session.as_ref().ok().map(|s| &s.ctx))
    }

    pub fn running(&self) -> bool {
        self.live().next().is_some()
    }

    pub fn names(&self, cfg: &TunnelConfig) -> Vec<String> {
        if self.running() {
            self.0.iter().map(|s| s.room.clone()).collect()
        } else {
            cfg.saved_rooms()
        }
    }

    pub fn ctx(&self, room: Option<&str>) -> Result<&SessionContext> {
        let slot = match room {
            Some(room) => self
                .0
                .iter()
                .find(|s| s.room == room)
                .with_context(|| format!("not found: not in tunnel room {room}"))?,
            None => self.0.first().context(super::STOPPED)?,
        };
        slot.session
            .as_ref()
            .map(|s| &s.ctx)
            .map_err(|error| anyhow::anyhow!("tunnel room {} failed to start: {error}", slot.room))
    }

    /// Start missing rooms in saved order. A failed slot keeps its position,
    /// including when the primary fails and only a secondary can start.
    async fn start_rooms(&mut self, state: &Arc<AppState>, names: &[String]) -> Result<()> {
        let primary = names.first().context("no tunnel room to start")?;
        if !self.running() {
            self.0.clear();
            for warning in unauthenticated_sender_warnings(&state.config().tunnel) {
                warn!("tunnel: {warning}");
            }
        }
        for (index, room) in names.iter().enumerate() {
            if self.0.get(index).is_some_and(|s| s.session.is_ok()) {
                continue;
            }
            let session = match PreparedSession::prepare(state, room, primary).await {
                Ok(prepared) => Ok(RunningSession::build(state, prepared).await),
                Err(error) => {
                    warn!(%room, %error, "tunnel: could not start room");
                    Err(format!("{error:#}"))
                }
            };
            let slot = Slot {
                room: room.clone(),
                session,
            };
            if index == self.0.len() {
                self.0.push(slot);
            } else {
                self.0[index] = slot;
            }
        }
        if !self.running()
            && let Err(error) = &self.0[0].session
        {
            bail!("tunnel: starting session in {primary}: {error}");
        }
        persist_enabled(state, true);
        Ok(())
    }

    pub async fn join(&mut self, state: &Arc<AppState>, room: &str) -> Result<Value> {
        let cfg = state.config().tunnel;
        let mut names = self.names(&cfg);
        let already = self.live().any(|ctx| ctx.room == room);
        if !self.running() && cfg.room_id.is_empty() {
            names.retain(|r| r != room);
            names.insert(0, room.into());
        } else if !names.iter().any(|r| r == room) {
            ensure!(
                names.len() < TunnelConfig::MAX_ROOMS,
                "at most {} tunnel rooms can be joined",
                TunnelConfig::MAX_ROOMS
            );
            names.push(room.into());
        }
        if !already {
            save(state, &names)?;
        }
        self.start_rooms(state, &names).await?;
        self.ctx(Some(room))?;
        record_use(room).await;
        Ok(json!({"room": room, "already_joined": already, "rooms": names}))
    }
}

/// Settings that approve a peer by its sender id. The transport does not
/// authenticate that id per message, so another member of the same room can
/// claim an approved one. Remove this, and the matching limitation in
/// `docs/authorization.md`, once tunnel authorization is bound to an
/// authenticated session instead of `verified_did_for_peer`.
fn unauthenticated_sender_warnings(cfg: &TunnelConfig) -> Vec<String> {
    [
        (cfg.auto_accept, "auto_accept"),
        (!cfg.allow_peers.is_empty(), "allow_peers"),
        (cfg.stdio_enabled, "stdio_enabled"),
    ]
    .into_iter()
    .filter(|(enabled, _)| *enabled)
    .map(|(_, key)| {
        format!(
            "[tunnel] {key} is set, but peer approval does not yet protect against \
             another member of the same room posing as an approved peer; \
             only use it in rooms where you trust every member"
        )
    })
    .collect()
}

fn save(state: &AppState, names: &[String]) -> Result<()> {
    state
        .set_tunnel_rooms(&names[0], &names[1..])
        .context("tunnel: persisting rooms")
}

async fn record_use(room: &str) {
    let recorded = async {
        RoomStore::load(default_room_store_path())
            .await?
            .record_use(room)
            .await
    }
    .await;
    if let Err(error) = recorded {
        warn!(%error, %room, "tunnel: failed to record recent room");
    }
}

fn persist_enabled(state: &AppState, enabled: bool) {
    if let Err(error) = state.set_tunnel_enabled(enabled) {
        warn!(%error, enabled, "tunnel: failed to persist [tunnel] enabled");
    }
}

pub(super) async fn start(state: &Arc<AppState>) -> Result<Value> {
    let mut sessions = SESSIONS.write().await;
    let cfg = state.config().tunnel;
    let already = sessions.running();
    let mut names = sessions.names(&cfg);
    if !already && cfg.room_id.is_empty() {
        names.insert(0, generate_room_id());
        save(state, &names)?;
    }
    sessions.start_rooms(state, &names).await?;
    if !already {
        for room in names.iter().rev() {
            record_use(room).await;
        }
    }
    Ok(json!({"running": true, "already_running": already, "room": names[0]}))
}

pub(super) async fn stop(state: &Arc<AppState>) -> Result<Value> {
    let mut sessions = SESSIONS.write().await;
    persist_enabled(state, false);
    let was_running = sessions.running();
    for slot in sessions.0.drain(..) {
        if let Ok(session) = slot.session {
            session.close().await;
        }
    }
    Ok(json!({"running":false, "was_running":was_running}))
}

fn requested_room(args: &Value) -> Result<String> {
    Ok(super::room_arg(args)?
        .filter(|r| !r.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(generate_room_id))
}

pub(super) async fn room_join(state: &Arc<AppState>, args: Value) -> Result<Value> {
    let room = requested_room(&args)?;
    SESSIONS.write().await.join(state, &room).await
}

/// Return the removed index. Keep the last primary saved for the next start.
fn leave(names: &mut Vec<String>, room: &str) -> Option<usize> {
    let index = names.iter().position(|name| name == room)?;
    if names.len() > 1 {
        names.remove(index);
    }
    Some(index)
}

pub(super) async fn room_leave(state: &Arc<AppState>, args: Value) -> Result<Value> {
    let room = super::room_arg(&args)?
        .filter(|r| !r.is_empty())
        .context("tunnel.room.leave requires room")?;
    let mut sessions = SESSIONS.write().await;
    let mut names = sessions.names(&state.config().tunnel);
    let last = names.len() == 1;
    let index = leave(&mut names, room);
    let left = index.is_some() && (!last || sessions.running());
    if let Some(index) = index {
        save(state, &names)?;
        if sessions.running() {
            if let Ok(session) = sessions.0.remove(index).session {
                session.close().await;
            }
        } else {
            sessions.0.retain(|slot| slot.room != room);
        }
        if last {
            persist_enabled(state, false);
        }
    }
    Ok(json!({"room":room,"left":left,"rooms":names,"running":sessions.running()}))
}

/// Return the original index when promoting a saved room, otherwise replace
/// only the primary. Keep all other rooms in their original relative order.
fn promote(names: &mut Vec<String>, room: &str) -> Option<usize> {
    let index = names.iter().position(|name| name == room);
    if !names.is_empty() {
        names.remove(index.unwrap_or(0));
    }
    names.insert(0, room.into());
    index
}

pub(super) async fn room_set(state: &Arc<AppState>, args: Value) -> Result<Value> {
    let room = requested_room(&args)?;
    let mut sessions = SESSIONS.write().await;
    let cfg = state.config().tunnel;
    let mut names = sessions.names(&cfg);
    let index = if !sessions.running() && cfg.room_id.is_empty() {
        names.retain(|r| *r != room);
        names.insert(0, room.clone());
        None
    } else {
        promote(&mut names, &room)
    };
    if !sessions.running() {
        save(state, &names)?;
        if index.is_none()
            && !cfg.room_id.is_empty()
            && let Err(error) = move_saved_forwards(&cfg.room_id, &room).await
        {
            state.set_tunnel_rooms(&cfg.room_id, &cfg.rooms)?;
            return Err(error);
        }
        sessions.0.clear();
    } else if let Some(index) = index {
        save(state, &names)?;
        sessions.0[..=index].rotate_right(1);
    } else {
        switch_room(state, &mut sessions, &names).await?;
    }
    record_use(&room).await;
    Ok(json!({"room":room}))
}

// A stopped or failed primary has no controller to snapshot.
async fn move_saved_forwards(old: &str, new: &str) -> Result<()> {
    super::forward_store::ForwardStore::shared()
        .await?
        .move_primary(old, new, None)
        .await
}

async fn switch_room(
    state: &Arc<AppState>,
    sessions: &mut Sessions,
    names: &[String],
) -> Result<()> {
    let room = &names[0];
    let prepared = PreparedSession::prepare(state, room, room).await?;
    let previous = &sessions.0[0];
    let change = async {
        save(state, names)?;
        let moved = if let Ok(old) = &previous.session {
            let graph = old.ctx.manager.graph();
            let _guard = graph.mutation.lock().await;
            let result = old.ctx.move_forwards(room).await;
            if result.is_ok() {
                graph.closed.store(true, Ordering::Release);
            }
            result
        } else {
            move_saved_forwards(&previous.room, room).await
        };
        if let Err(error) = moved {
            state.set_tunnel_rooms(&previous.room, &names[1..])?;
            return Err(error);
        }
        Ok(())
    }
    .await;
    if let Err(error) = change {
        prepared.manager.close().await;
        return Err(error);
    }
    if let Ok(old) = sessions.0.remove(0).session {
        old.close().await;
    }
    let session = RunningSession::build(state, prepared).await;
    session
        .ctx
        .push_notice(NoticeKind::Info, format!("switched to room {room}"))
        .await;
    sessions.0.insert(
        0,
        Slot {
            room: room.clone(),
            session: Ok(session),
        },
    );
    Ok(())
}

/// VM pools default to their own room only when no tunnel room is set.
/// A pool room that is already secondary needs no switch or hint.
pub(crate) async fn set_room_if_unset(state: &Arc<AppState>, room: &str) -> Result<String> {
    let sessions = SESSIONS.write().await;
    let names = sessions.names(&state.config().tunnel);
    if names.is_empty() {
        state.set_tunnel_rooms(room, &[])?;
        record_use(room).await;
    } else if !names.iter().any(|r| r == room) {
        return Ok(names[0].clone());
    }
    Ok(room.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_about_each_setting_that_trusts_the_sender_id() {
        assert!(unauthenticated_sender_warnings(&TunnelConfig::default()).is_empty());
        let all = TunnelConfig {
            auto_accept: true,
            allow_peers: vec!["0123456789abcdef".into()],
            stdio_enabled: true,
            ..Default::default()
        };
        let warnings = unauthenticated_sender_warnings(&all);
        assert_eq!(warnings.len(), 3);
        for (warning, key) in warnings
            .iter()
            .zip(["auto_accept", "allow_peers", "stdio_enabled"])
        {
            assert!(warning.contains(key), "{warning}");
            // The peer list itself stays out of the log.
            assert!(!warning.contains("0123456789abcdef"));
        }
        let one = TunnelConfig {
            stdio_enabled: true,
            ..Default::default()
        };
        assert_eq!(unauthenticated_sender_warnings(&one).len(), 1);
    }

    #[test]
    fn promotion_and_leaving_keep_join_order_and_last_primary() {
        let mut names = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert_eq!(promote(&mut names, "c"), Some(2));
        assert_eq!(names, ["c", "a", "b"]);
        assert_eq!(promote(&mut names, "d"), None);
        assert_eq!(names, ["d", "a", "b"]);
        assert_eq!(leave(&mut names, "unknown"), None);
        assert_eq!(leave(&mut names, "a"), Some(1));
        assert_eq!(names, ["d", "b"]);
        assert_eq!(leave(&mut names, "d"), Some(0));
        assert_eq!(names, ["b"]);
        assert_eq!(leave(&mut names, "b"), Some(0));
        assert_eq!(names, ["b"]);
    }

    #[test]
    fn unknown_and_failed_rooms_never_fall_back() {
        let sessions = Sessions(vec![Slot {
            room: "first".into(),
            session: Err("broken graph".into()),
        }]);
        assert_eq!(
            sessions.ctx(Some("missing")).err().unwrap().to_string(),
            "not found: not in tunnel room missing"
        );
        assert!(
            sessions
                .ctx(None)
                .err()
                .unwrap()
                .to_string()
                .contains("broken graph")
        );
    }

    #[test]
    fn target_must_be_unique_and_peers_may_prefer_primary() {
        use super::super::unique_room;
        assert_eq!(unique_room(&["a"], "target", None).unwrap(), "a");
        let err = unique_room(&["a", "b"], "target", None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("a, b"));
        assert_eq!(unique_room(&["a", "b"], "peer", Some("a")).unwrap(), "a");
        assert!(unique_room(&["a", "b"], "peer", Some("c")).is_err());
        assert!(unique_room(&[], "peer", Some("c")).is_err());
    }
}
