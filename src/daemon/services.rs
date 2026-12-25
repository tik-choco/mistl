//! All externally active startup services share the same connection gate.
use super::AppState;
use std::sync::Arc;

pub(super) fn spawn(state: Arc<AppState>) {
    // Config changes also need to apply when external connections are off.
    super::restart::spawn(state.clone());
    // Login autostart defaults to on (stable only; an opt-out is kept).
    crate::install::apply_default_autostart();
    if let Err(error) = crate::config::data_dir().and_then(|data_dir| crate::authz::init(&data_dir))
    {
        tracing::warn!(%error, "failed to initialize authorization state; refusing access");
        crate::authz::init_failed();
        return;
    }
    if state.network.permitted() {
        let authz_state = state.clone();
        tokio::spawn(async move {
            match crate::identity::current(&authz_state).await {
                Ok(identity) => {
                    let runtime = tokio::runtime::Handle::current();
                    crate::identity::grants::start(identity.clone(), runtime.clone());
                    crate::authz::start(identity, runtime);
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to start authorization background task")
                }
            }
        });
    }
    crate::ai::migrate_provide_state();
    // Local VMs need no network; `[vm] enabled` gates autostart only.
    crate::vm::spawn_background(state.clone());
    // Static web sites: served from local pinned blocks offline too; joins
    // `mistl-web-v1` only when the network is permitted.
    crate::web_host::spawn_background(state.clone());
    // Model lists and the local OpenAI-compatible API (restored when it was
    // left running). Offline both are limited to this machine's own model.
    crate::ai::spawn_http_refresh(state.clone(), None);
    crate::ai::spawn_serve_autoresume(state.clone());
    if !state.network.permitted() {
        return;
    }
    crate::mcp::secure::spawn_background(state.clone());
    // Background self-update: periodically check GitHub Releases and, if
    // enabled, stage a newer binary (applied on the next daemon start).
    crate::update::spawn_auto_update(state.clone());

    // tc-chat room relay/bot: starts only if `[chat_relay] enabled` and
    // `rooms` are configured (a no-op otherwise). Spawned eagerly here --
    // rather than lazily on first `chat.*` IPC call, like ai/stream's own
    // services -- because the whole point is receiving tc-chat traffic
    // while nobody is asking.
    crate::chat_relay::spawn_background(state.clone());
    crate::peer_relay::spawn_background(state.clone());
    crate::escrow::spawn_background(state.clone());
    crate::escrow::codes::start(state.clone());
    crate::board::vault::spawn_background(state.clone());

    // mistl-to-mistl direct messages: registers the inbound handler so
    // messages from verified peers are received while nobody is asking.
    crate::dm::spawn_background(state.clone());
    crate::agentnet::spawn_background(state.clone());

    // tc-storage folder-share sync (requester side) and owner
    // responder/announcer: both no-ops unless syncs/shares are persisted.
    crate::storage::folder_sync::spawn_background(state.clone());
    crate::storage::folder_owner::spawn_background(state.clone());

    // Cron-like job scheduler: fires due jobs on a 1-second tick, checking
    // `[scheduler] enabled` each time so the switch applies live.
    crate::scheduler::spawn_background(state.clone());

    // Bot pipeline engine: source -> transform(s) -> sink(s) automation
    // runs, fired on a 1-second tick while `[bot] enabled = true`.
    crate::bot::spawn_background(state.clone());

    // Join referenced rooms and provide according to enabled Room flags.
    crate::ai::spawn_room_connections(state.clone());

    // WebRTC P2P tunnel (ported from the standalone `p2p` tool): joins
    // `[tunnel] room_id` and restores persisted forwards only if `[tunnel]
    // enabled = true`. A no-op (logged) otherwise -- `mistl tunnel start`
    // (CLI, dashboard, or TUI) still starts it manually regardless, exactly
    // like `crate::scheduler`/`crate::bot`'s own `enabled` flags gate only
    // their background loops, not their manual commands.
    crate::tunnel::spawn_background(state.clone());

    // Nostr relay: listens (wss by default) and joins its mesh rooms only
    // if `[nostr] enabled = true`; `mistl nostr start` works regardless.
    crate::nostr::spawn_background(state.clone());
}
