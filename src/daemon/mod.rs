pub(crate) mod activity;
pub mod ipc;
pub(crate) mod restart;
mod services;

use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::sync::watch;
use tracing::info;

use crate::config::{self, Config};

/// Shared state for all daemon services.
pub struct AppState {
    pub mcp: Arc<crate::mcp::Gateway>,
    pub mcp_transport: tokio::sync::OnceCell<Arc<crate::mcp::secure::Service>>,
    pub(crate) ai_external: Mutex<crate::ai::external::Store>,
    pub(crate) ai_model_discovery: crate::ai::ModelDiscovery,
    pub(crate) companion: tokio::sync::OnceCell<Arc<crate::companion::Service>>,
    pub network: crate::network::NetworkControl,
    /// Live configuration. Behind a lock so `config.set` can hot-reload it:
    /// services read it when they (re)start, so most changes apply on the
    /// next `*.start` without a daemon restart.
    config: std::sync::RwLock<Config>,
    pub started_at: Instant,
    shutdown: watch::Sender<bool>,
    /// Set by [`AppState::request_restart`]: after the daemon shuts down it
    /// relaunches itself from the (freshly self-updated) executable.
    restart: AtomicBool,
    config_restart: Mutex<Option<restart::PendingRestart>>,
    /// Serialize saves and their live effects, including the restart decision.
    pub(crate) config_apply: tokio::sync::Mutex<()>,
    /// When the daemon last saw an HTTP request that indicates an open
    /// dashboard tab (page load or the dashboard's status poll). Used by
    /// [`crate::web::autoreopen`] to tell "a tab is already open" from "the
    /// dashboard was left closed" both at startup (grace-period check) and
    /// at shutdown (deciding whether to persist `dashboard_open`).
    dashboard_seen: Mutex<Option<Instant>>,
    /// Browsable URL of the dashboard for this run, set once the web server
    /// is bound (`None` while the UI is disabled or failed to bind). Reported
    /// by `daemon.status` so clients -- `mistl daemon start`, `mistl status`
    /// -- can show where the UI actually is, including a `--host` override
    /// that the persisted `ui.listen` doesn't know about.
    dashboard_url: Mutex<Option<String>>,
}

impl AppState {
    /// Runtime AI snapshot. External registrations never enter the saved config.
    pub fn effective_config(&self) -> Config {
        let config = self.config();
        self.ai_external
            .lock()
            .expect("external registrations lock")
            .merge(config)
    }

    /// [`Self::effective_config`] reduced to what AI requests may use now.
    /// While external connections are OFF that is only the model `mistl lm
    /// serve` runs on this machine: no room and no other endpoint, not even a
    /// loopback one, since mistl cannot tell whether that forwards elsewhere.
    /// Everything that routes an AI request must start from this.
    pub fn routable_config(&self) -> Config {
        let mut config = self.effective_config();
        if !self.network.permitted() {
            config.ai.providers.retain(crate::lm::is_local_engine);
            config.ai.tts = None;
            config.ai.stt = None;
        }
        config
    }

    /// Snapshot of the current config (cheap; Config is small and cloned).
    pub fn config(&self) -> Config {
        self.config.read().expect("config lock poisoned").clone()
    }

    pub fn set_config(&self, config: Config) {
        *self.config.write().expect("config lock poisoned") = config;
    }

    pub fn set_config_path(&self, path: &str, value: Value) -> Result<()> {
        let mut config = self.config.write().expect("config lock poisoned");
        let updated = config::set_by_path(&config, path, value)?;
        updated.save()?;
        *config = updated;
        Ok(())
    }

    pub fn set_escrow_room(&self, room: &str, add: bool) -> Result<()> {
        anyhow::ensure!(crate::escrow::valid_room(room), "invalid escrow room id");
        let mut config = self.config.write().expect("config lock poisoned");
        let mut updated = config.clone();
        if add {
            if !updated.escrow.rooms.iter().any(|r| r == room) {
                updated.escrow.rooms.push(room.into());
            }
            updated.escrow.enabled = true;
        } else {
            updated.escrow.rooms.retain(|r| r != room);
        }
        updated.escrow.validate()?;
        updated.save()?;
        *config = updated;
        drop(config);
        // Escrow joins its rooms once per process, like `config.set escrow.*`.
        self.schedule_config_restart();
        Ok(())
    }

    /// Save a whole ordered membership change in one config write.
    pub fn set_tunnel_rooms(&self, room: &str, rooms: &[String]) -> Result<()> {
        let mut config = self.config.write().expect("config lock poisoned");
        if config.tunnel.room_id == room && config.tunnel.rooms == rooms {
            return Ok(());
        }
        let mut updated = config.clone();
        updated.tunnel.room_id = room.into();
        updated.tunnel.rooms = rooms.to_vec();
        updated.save()?;
        *config = updated;
        Ok(())
    }

    pub fn set_tunnel_enabled(&self, enabled: bool) -> Result<()> {
        let mut config = self.config.write().expect("config lock poisoned");
        if config.tunnel.enabled != enabled {
            let mut updated = config.clone();
            updated.tunnel.enabled = enabled;
            updated.save()?;
            *config = updated;
        }
        Ok(())
    }

    pub fn set_ai_provide(&self, start: bool) -> Result<Vec<String>> {
        let mut config = self.config.write().expect("config lock poisoned");
        let mut updated = config.clone();
        let rooms = crate::ai::set_provide_flags(&mut updated.ai, start);
        updated.save()?;
        *config = updated;
        Ok(rooms)
    }

    pub fn cache_ai_models(
        &self,
        fetched: &crate::config::AiProviderConfig,
        models: &[String],
    ) -> Result<()> {
        if fetched.id.starts_with("ext:") {
            self.ai_external
                .lock()
                .expect("external registrations lock")
                .cache_models(fetched, models);
            return Ok(());
        }
        let mut config = self.config.write().expect("config lock poisoned");
        let mut updated = config.clone();
        if let Some(provider) = updated.ai.providers.iter_mut().find(|p| {
            p.id == fetched.id
                && p.base_url == fetched.base_url
                && p.api_key == fetched.api_key
                && p.enabled
        }) {
            provider.models = models.to_vec();
            provider.models_fetched_at =
                Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
            updated.save()?;
            *config = updated;
        }
        Ok(())
    }

    pub fn request_shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    /// Shut the daemon down and relaunch it once the sockets are released.
    /// Used by `update apply --restart` so a staged self-update takes effect
    /// immediately instead of on the next manual start.
    pub fn request_restart(&self) {
        self.restart.store(true, Ordering::SeqCst);
        self.request_shutdown();
    }

    fn wants_restart(&self) -> bool {
        self.restart.load(Ordering::SeqCst)
    }

    /// Record that a dashboard HTTP request just came in (see call sites in
    /// `web::server` for exactly which requests count).
    pub fn note_dashboard_activity(&self) {
        *self
            .dashboard_seen
            .lock()
            .expect("dashboard_seen lock poisoned") = Some(Instant::now());
    }

    /// Record the dashboard URL this run is serving (see [`Self::dashboard_url`]).
    pub fn set_dashboard_url(&self, url: String) {
        *self
            .dashboard_url
            .lock()
            .expect("dashboard_url lock poisoned") = Some(url);
    }

    /// The dashboard URL this run is serving, if the UI came up.
    pub fn dashboard_url(&self) -> Option<String> {
        self.dashboard_url
            .lock()
            .expect("dashboard_url lock poisoned")
            .clone()
    }

    /// A minimal [`AppState`] for unit tests: default config, no IPC server,
    /// no web server, nothing spawned. Exists because every field here is
    /// private and the only other constructor is [`daemon_main`], which
    /// stands up the whole daemon -- far too much for a test that just needs
    /// something to hand to a service function taking `&Arc<AppState>`. The returned state's
    /// shutdown channel has no receiver driving it, so `request_shutdown`
    /// is a no-op rather than actually stopping anything.
    #[cfg(test)]
    pub fn for_test() -> Arc<Self> {
        let (shutdown, _rx) = watch::channel(false);
        // The receiver is dropped immediately: `watch::Sender::send` tolerates
        // having no receivers, so `request_shutdown` stays harmless in tests.
        Arc::new(Self {
            mcp: Arc::default(),
            mcp_transport: tokio::sync::OnceCell::new(),
            ai_external: Mutex::new(crate::ai::external::Store::default()),
            ai_model_discovery: crate::ai::ModelDiscovery::default(),
            companion: tokio::sync::OnceCell::new(),
            network: crate::network::NetworkControl::for_test(),
            config: std::sync::RwLock::new(Config::default()),
            started_at: Instant::now(),
            shutdown,
            restart: AtomicBool::new(false),
            config_restart: Mutex::new(None),
            config_apply: tokio::sync::Mutex::new(()),
            dashboard_seen: Mutex::new(None),
            dashboard_url: Mutex::new(None),
        })
    }

    /// Whether a dashboard request was seen within the last `window`.
    pub fn dashboard_seen_within(&self, window: Duration) -> bool {
        match *self
            .dashboard_seen
            .lock()
            .expect("dashboard_seen lock poisoned")
        {
            Some(seen) => seen.elapsed() <= window,
            None => false,
        }
    }
}

/// Run the daemon in the foreground until Ctrl-C or a `daemon.stop` request.
/// `host_override`, if set, replaces just the host part of the configured
/// `ui.listen` for this run (e.g. `--host 0.0.0.0` to reach the dashboard
/// from another device on the LAN) without touching the persisted config.
pub fn run_foreground(host_override: Option<String>) -> Result<()> {
    crate::runtime::acquire_daemon_lock()?;
    crate::update::state_format::record();
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(daemon_main(host_override));
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}

async fn daemon_main(host_override: Option<String>) -> Result<()> {
    let config = Config::load()?;
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let state = Arc::new(AppState {
        mcp: Arc::default(),
        mcp_transport: tokio::sync::OnceCell::new(),
        ai_external: Mutex::new(crate::ai::external::Store::load(&config::data_dir()?)?),
        ai_model_discovery: crate::ai::ModelDiscovery::default(),
        companion: tokio::sync::OnceCell::new(),
        network: crate::network::NetworkControl::load(&config::data_dir()?),
        config: std::sync::RwLock::new(config),
        started_at: Instant::now(),
        shutdown: shutdown_tx,
        restart: AtomicBool::new(false),
        config_restart: Mutex::new(None),
        config_apply: tokio::sync::Mutex::new(()),
        dashboard_seen: Mutex::new(None),
        dashboard_url: Mutex::new(None),
    });

    // Membership allowlist must be in place before any room joins.
    // An invalid list refuses startup rather than silently falling open.
    state.config().validate_network()?;
    state.config().network.apply();

    let _ = RUNNING_STATE.set(state.clone());
    crate::auth_state::init(config::data_dir());
    crate::auth_state::start(state.clone()).await;
    let server = ipc::serve(state.clone()).await?;
    info!(port = server.port(), "mistl daemon ready");

    let ui_config = state.config().ui;
    let listen = match &host_override {
        Some(host) => override_listen_host(&ui_config.listen, host),
        None => ui_config.listen.clone(),
    };
    let listen = if state.network.permitted() {
        listen
    } else {
        crate::runtime::offline_listen(&listen)
    };
    let web = if ui_config.enabled {
        match crate::web::serve(state.clone(), &listen).await {
            Ok(web) => {
                // The bind address (`web.url()`) and the URL to actually open
                // differ when bound to a wildcard host (`--host 0.0.0.0`), so
                // report the browsable one -- and print it plainly on stdout,
                // not just as a log line, so `mistl daemon run` in a terminal
                // tells you where the UI is. (In a background start stdout is
                // /dev/null; the `info!` below is what lands in daemon.log,
                // and `daemon.status` carries the URL back to the client.)
                let url = crate::web::dashboard_url(&listen);
                state.set_dashboard_url(url.clone());
                println!("mistl dashboard: {url}");
                info!(url = %crate::web::auth::redact(&url), bind = %web.url(), "web dashboard ready");
                // Restore "the dashboard was open" across restarts: if
                // `ui-state.json` says a tab was open when the previous run
                // shut down, reopen it -- after a grace period that lets an
                // existing tab reconnect first, so a `daemon.restart` (or
                // any fresh start right after one) doesn't pop a duplicate
                // browser tab alongside the one that's already there.
                crate::web::autoreopen::spawn_dashboard_autoreopen(state.clone(), listen.clone());
                Some(web)
            }
            Err(error) => {
                tracing::warn!(%error, "web dashboard failed to start; continuing without it");
                None
            }
        }
    } else {
        None
    };

    // mistl web gateway (loopback only). A busy port is logged, not fatal.
    let web_gateway = if state.config().web.enabled {
        match crate::web_host::gateway::serve(state.clone()).await {
            Ok(gateway) => {
                info!(url = %gateway.base_url(), "mistl web gateway ready");
                Some(gateway)
            }
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "mistl web gateway failed to start; continuing without it");
                None
            }
        }
    } else {
        None
    };

    services::spawn(state.clone());

    let _tray = crate::tray::spawn(state.clone());

    tokio::select! {
        _ = tokio::signal::ctrl_c() => info!("interrupted, shutting down"),
        _ = shutdown_rx.wait_for(|&stop| stop) => info!("stop requested, shutting down"),
    }

    if let Some(web) = web {
        web.close().await;
    }
    if let Some(gateway) = web_gateway {
        gateway.close().await;
    }
    state.mcp.close();
    server.close().await;
    // Guests get an ACPI shutdown; their QEMU processes die with the daemon.
    // With `[vm] keep_on_restart` they stay for the relaunched one instead.
    crate::vm::shutdown_all(state.wants_restart()).await;
    // Close peer connections before a relaunch rejoins under the same node ID.
    crate::net::shutdown().await;
    crate::authz::flush();

    // Persist whether the dashboard was open at shutdown so the next start
    // (in particular, the relaunch below after a `daemon.restart`) knows
    // whether to reopen it -- see `crate::web::autoreopen`. A release
    // dashboard polls `/api/call` every 5s, so "seen within 15s" is a good
    // proxy for "a tab was open just now". Written unconditionally (with the
    // UI disabled there's no activity, so this correctly persists `false`);
    // any failure is logged and never blocks shutdown.
    match config::data_dir() {
        Ok(data_dir) => {
            let ui_state = crate::web::ui_state::UiState {
                dashboard_open: state.dashboard_seen_within(Duration::from_secs(15)),
            };
            if let Err(error) = crate::web::ui_state::write_state(&data_dir, ui_state) {
                tracing::warn!(%error, "failed to persist dashboard UI state");
            }
        }
        Err(error) => tracing::warn!(%error, "failed to resolve data directory for UI state"),
    }

    // A self-update applied with `--restart`, or a `daemon.restart` IPC call,
    // asks us to come back up. The sockets are now released, so relaunch is
    // safe. Forward the same `--host` override this run used -- otherwise a
    // daemon started with `--host 0.0.0.0` for LAN access would come back
    // bound to the configured (typically loopback-only) `ui.listen` host,
    // silently dropping external devices with connection-refused.
    if state.wants_restart() {
        // After a staged update the kept copy of this version starts the new
        // one, so that a crash at startup brings this version back.
        let watched = crate::update::relaunch(host_override.as_deref(), || open_log(true));
        if !watched {
            match spawn_daemon(host_override.as_deref(), true) {
                Ok(_) => info!("relaunched daemon from the same instance"),
                Err(error) => tracing::warn!(%error, "failed to relaunch daemon after update"),
            }
        }
    }
    Ok(())
}

/// Substitutes `host` for the host part of `listen` (a `"host:port"`
/// string), keeping the configured port. Backs `--host`: it overrides only
/// the bind address for this run, not the port, and never touches the
/// persisted `ui.listen` config value.
fn override_listen_host(listen: &str, host: &str) -> String {
    let port = listen
        .rsplit_once(':')
        .map(|(_, port)| port)
        .unwrap_or("6480");
    format!("{host}:{port}")
}

/// Relaunch the daemon from the current executable path, detached. The path
/// is unchanged by a self-update (the bytes at it are swapped in place), so
/// this starts the freshly-updated binary (on Linux `current_exe` would say
/// `mistl (deleted)` by then; [`crate::runtime::current_exe`] strips that).
/// Called from [`daemon_main`] once
/// the IPC/web sockets have been released. `host`, if the daemon that's
/// restarting was itself started with `--host`, is re-forwarded so the
/// relaunched process keeps the same dashboard bind address.
fn spawn_daemon(host: Option<&str>, append: bool) -> Result<std::process::Child> {
    let exe = crate::runtime::current_exe().context("resolving current executable")?;
    spawn_daemon_process(&exe, host, open_log(append)?)
}

/// [`spawn_daemon`] from a given executable, for the update supervisor.
pub(crate) fn spawn_daemon_from(
    exe: &std::path::Path,
    host: Option<&str>,
) -> Result<std::process::Child> {
    spawn_daemon_process(exe, host, open_log(true)?)
}

fn open_log(append: bool) -> Result<std::fs::File> {
    let log_path = config::data_dir()?.join("daemon.log");
    std::fs::OpenOptions::new()
        .create(true)
        .append(append)
        .write(true)
        .truncate(!append)
        .open(&log_path)
        .with_context(|| format!("opening {}", log_path.display()))
}

fn spawn_daemon_process(
    exe: &std::path::Path,
    host: Option<&str>,
    log: std::fs::File,
) -> Result<std::process::Child> {
    let mut command = std::process::Command::new(exe);
    crate::runtime::child_args(&mut command);
    command.args(["daemon", "run"]);
    if let Some(host) = host {
        command.args(["--host", host]);
    }
    detach(&mut command, log);
    command.spawn().context("spawning daemon process")
}

/// Run `command` in the background, independent of this process and terminal.
pub(crate) fn detach(command: &mut std::process::Command, log: std::fs::File) {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
        keep_standard_handles();
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
}

/// A child gets every inheritable handle of this process, not only the ones it
/// is given as its own. If our output is a pipe, a daemon would keep it open and
/// whoever reads it (`$(mistl daemon start)`) would wait until the daemon ends.
/// Children meant to share our output still do: std passes them a duplicate.
#[cfg(windows)]
fn keep_standard_handles() {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for name in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: changes one flag of a handle this process owns. Without such
        // a handle the call fails, and there is nothing to inherit.
        unsafe {
            SetHandleInformation(GetStdHandle(name), HANDLE_FLAG_INHERIT, 0);
        }
    }
}

/// Spawn `mistl daemon run` as a detached background process and wait for it
/// to become reachable, printing its status. `host` is forwarded as
/// `daemon run --host <host>` -- see [`run_foreground`].
pub fn start_background(host: Option<String>) -> Result<()> {
    start_background_impl(false, host.as_deref())
}

/// [`start_background`] without output or a host override, for transparent
/// auto-start on client commands.
pub fn start_background_quiet() -> Result<()> {
    start_background_impl(true, None)
}

fn start_background_impl(quiet: bool, host: Option<&str>) -> Result<()> {
    let mut existing = ipc::client_request("daemon.status", json!({}));
    let mut waited = false;
    // Another daemon of this instance is on its way up or down. A second one
    // started now would only wait for its lock, and empty its log.
    for _ in 0..100 {
        if !existing.as_ref().is_err_and(ipc::is_between) {
            break;
        }
        waited = true;
        std::thread::sleep(std::time::Duration::from_millis(100));
        existing = ipc::client_request("daemon.status", json!({}));
    }
    if let Err(error) = &existing
        && !error.to_string().contains("daemon is not running")
    {
        bail!("{error:#}");
    }
    if let Ok(status) = existing {
        if quiet {
            return Ok(());
        }
        // It came up while we waited: what was asked for, unless the address
        // to listen on was part of it.
        if waited && host.is_none() {
            return print_started(status);
        }
        bail!(
            "daemon already running: {}",
            serde_json::to_string(&status)?
        );
    }

    let log_path = config::data_dir()?.join("daemon.log");
    let child = spawn_daemon(host, false)?;

    // Poll until the daemon answers or we give up.
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if let Ok(status) = ipc::client_request("daemon.status", json!({})) {
            return if quiet { Ok(()) } else { print_started(status) };
        }
    }
    bail!(
        "daemon (pid {}) did not become ready within 5s; check {}",
        child.id(),
        log_path.display()
    );
}

/// Print the status of a daemon that just came up.
fn print_started(status: Value) -> Result<()> {
    // Whether to expect a dashboard URL back from `daemon.status`; a config we
    // can't load is the daemon's problem to report, not ours.
    let ui_enabled = Config::load()
        .map(|config| config.ui.enabled)
        .unwrap_or(false);
    // The IPC socket comes up a moment before the web listener, so a status
    // that answers immediately can still report no dashboard yet -- re-ask
    // briefly rather than print a URL-less status for a UI that is about to be
    // there.
    let status = if ui_enabled {
        await_dashboard_url(status)
    } else {
        status
    };
    println!("{}", serde_json::to_string_pretty(&status)?);
    if let Some(url) = status.get("dashboard").and_then(Value::as_str) {
        println!("dashboard: {url}");
    }
    Ok(())
}

/// Re-poll `daemon.status` for up to ~2s while it reports no dashboard URL,
/// returning the first status that has one (or the last answer if none
/// appears -- a UI that fails to bind reports `"dashboard": null` forever, and
/// that must not stall the start). Only called when the UI is enabled; with
/// `[ui] enabled = false` there is nothing to wait for.
fn await_dashboard_url(status: Value) -> Value {
    if has_dashboard_url(&status) {
        return status;
    }
    let mut latest = status;
    for _ in 0..20 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        match ipc::client_request("daemon.status", json!({})) {
            Ok(status) => {
                latest = status;
                if has_dashboard_url(&latest) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    latest
}

fn has_dashboard_url(status: &Value) -> bool {
    status.get("dashboard").is_some_and(|url| !url.is_null())
}

/// The running daemon's state, used by the local AI API listener.
static RUNNING_STATE: std::sync::OnceLock<Arc<AppState>> = std::sync::OnceLock::new();

pub(crate) fn running_state() -> Option<&'static Arc<AppState>> {
    RUNNING_STATE.get()
}

/// True while external connections are OFF/switching. False when no daemon
/// state is registered (unit tests), so nothing is gated there.
pub fn external_connections_blocked() -> bool {
    running_state().is_some_and(|state| !state.network.permitted())
}

/// Who is issuing a command. Remote dashboard sessions have restricted access
/// to commands that run processes, touch local paths, or change trust.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller {
    /// CLI over the token-gated loopback IPC socket.
    Ipc,
    /// Dashboard HTTP request with locality determined by [`is_local_peer`].
    Http { remote: bool },
    /// Daemon-internal (tray, the dashboard's own upload/download handlers).
    Internal,
}

impl Caller {
    /// The caller for a dashboard HTTP request from `peer`.
    pub fn http_from(peer: std::net::SocketAddr) -> Self {
        Caller::Http {
            remote: !is_local_peer(peer),
        }
    }
}

/// Recognize direct loopback peers, including IPv4-mapped IPv6 addresses.
fn is_local_peer(peer: std::net::SocketAddr) -> bool {
    peer.ip().to_canonical().is_loopback() && !crate::tunnel::origin::is_tunneled(peer)
}

/// `config.set` paths a remote dashboard may not change: they grant code
/// execution, schedule a daemon restart, or redirect where it fetches/pushes/stores data or
/// which peers it trusts. (`set_by_path` only accepts `section.field`, so
/// there is no whole-section form to worry about.)
fn remote_config_denied(path: &str) -> bool {
    // A save must not give remote sessions an indirect daemon.restart.
    if config::applies_when(path) == "auto restart" {
        return true;
    }
    const DENIED_EXACT: &[&str] = &[
        // stdio sessions run `stdio_command` for remote peers.
        "tunnel.stdio_enabled",
        "tunnel.stdio_command",
        // Auto-approve peers / forwards.
        "tunnel.auto_accept",
        "tunnel.allow_peers",
        // Decide which peers are trusted as providers / relay members.
        "ai.trusted_providers",
        "network.membership_allowlist",
        "escrow.replication",
        // Who may publish to the hosted nostr relay.
        "nostr.write_pubkeys",
        // Outbound connections / what gets published to external relays.
        "nostr.upstreams",
        "nostr.upstream_filters",
        "nostr.upstream_publish",
        "nostr.signaling_bridge",
        "nostr.bridge_relays",
        "nostr.mirror_kinds",
        // Local paths.
        "storage.blocks_dir",
        "storage.export_dir",
        // Redirect where credentials or media are sent.
        "ai.providers",
        "ai.upstream_url",
        "ai.upstream_api_key",
        "ai.api_listen",
        // Lets web pages spend the local providers.
        "ai.api_allowed_origins",
        "stream.rtsp_url",
    ];
    // Whole sections: update source/cadence, dashboard bind address, the
    // scheduler (its jobs are shell commands), and AgentNet (joining rooms,
    // which peers may run agent tasks here, and where webhooks may post), and
    // the board (which provider receives post text), and companions (which
    // pages may call their API).
    const DENIED_SECTIONS: &[&str] = &[
        "update.",
        "ui.",
        "scheduler.",
        "vm.",
        "web.",
        "agentnet.",
        "board.",
        "companion.",
    ];
    // Catch-all for future path / listen-address fields.
    let field = path.rsplit('.').next().unwrap_or(path);
    let pathlike = field.ends_with("_dir")
        || field.ends_with("_path")
        || field.ends_with("_listen")
        || field == "listen";
    pathlike || DENIED_EXACT.contains(&path) || DENIED_SECTIONS.iter().any(|p| path.starts_with(p))
}

/// External apply is IPC-only. Other restrictions below apply to remote HTTP
/// callers; their errors name the CLI / a local browser as the way out.
fn authorize(caller: Caller, cmd: &str, args: &Value) -> Result<()> {
    if matches!(
        cmd,
        "key.devices" | "key.next.set" | "key.reopen.request" | "key.protect" | "key.unprotect"
    ) && caller != Caller::Ipc
    {
        bail!("`{cmd}` is available only through the local mistl CLI");
    }
    // The dashboard on this machine may also decide who acts as this identity.
    if (matches!(
        cmd,
        "key.state" | "key.protection" | "key.revoke-device" | "key.leave"
    ) || ["key.next.", "key.succeed", "key.reopen.", "key.join."]
        .iter()
        .any(|prefix| cmd.starts_with(prefix)))
        && !matches!(caller, Caller::Ipc | Caller::Http { remote: false })
    {
        bail!("`{cmd}` requires the mistl CLI or a local dashboard session");
    }
    if cmd == "agentnet.overview" {
        return match caller {
            Caller::Ipc | Caller::Http { remote: false } => Ok(()),
            _ => bail!("AgentNet overview requires a local dashboard session or local IPC"),
        };
    }
    if (cmd.starts_with("board.") || cmd.starts_with("companion.")) && caller != Caller::Ipc {
        bail!("`{cmd}` is available only through the local mistl CLI");
    }
    if cmd.starts_with("mcp.") && caller == (Caller::Http { remote: true }) {
        bail!("`{cmd}` requires a local dashboard session or a Service API management token");
    }
    if caller != Caller::Ipc
        && (cmd.starts_with("agentnet.net.")
            || cmd.starts_with("agentnet.hook.")
            || matches!(
                cmd,
                "agentnet.subscribe" | "agentnet.poll" | "agentnet.agreements"
            )
            || (cmd.starts_with("agentnet.")
                && args
                    .get("net")
                    .is_some_and(|net| !net.is_null() && net != crate::agentnet::GLOBAL)))
    {
        bail!("`{cmd}` is available only through local IPC");
    }
    if cmd == "ai.external.apply" && caller != Caller::Ipc {
        bail!("`ai.external.apply` is available only through the local mistl CLI");
    }
    if cmd == "escrow.replication.membership" && caller != Caller::Ipc {
        bail!("`escrow.replication.membership` is available only through the local mistl CLI");
    }
    if cmd == "escrow.vault.debug" && caller != Caller::Ipc {
        bail!("`{cmd}` is available only through local IPC");
    }
    if cmd.starts_with("escrow.vault.")
        && !matches!(caller, Caller::Ipc | Caller::Http { remote: false })
    {
        bail!("`{cmd}` requires the mistl CLI or a local dashboard session");
    }
    if cmd == "escrow.client.request" && caller != Caller::Ipc {
        bail!("`escrow.client.request` is available only through local IPC");
    }
    if cmd.starts_with("vm.") && caller != Caller::Ipc {
        match cmd {
            "vm.list" | "vm.status" | "vm.doctor" | "vm.templates" | "vm.logs"
            | "vm.checkpoints" | "vm.ha.status" | "vm.pool.status" => {}
            "vm.create" | "vm.start" | "vm.stop" | "vm.rm" | "vm.checkpoint" | "vm.restore"
            | "vm.move" | "vm.protect" | "vm.ha.enable" | "vm.ha.join" | "vm.ha.disable"
            | "vm.disconnect" | "vm.pool.create" | "vm.pool.join" | "vm.pool.leave"
            | "vm.pool.invite" => match caller {
                Caller::Http { remote: false } => {}
                Caller::Http { remote: true } => bail!(
                    "`{cmd}` is not available from a remote dashboard session; \
                         use the mistl CLI or open the dashboard on this machine"
                ),
                _ => bail!("`{cmd}` requires the mistl CLI or a local dashboard session"),
            },
            _ => bail!("`{cmd}` is available only through the local mistl CLI"),
        }
    }
    if cmd.starts_with("web.") && caller != Caller::Ipc {
        match cmd {
            "web.ls" | "web.status" | "web.url" => {}
            "web.publish" | "web.install" | "web.rm" | "web.trust" | "web.untrust" => {
                match caller {
                    Caller::Http { remote: false } => {}
                    Caller::Http { remote: true } => bail!(
                        "`{cmd}` is not available from a remote dashboard session; \
                         use the mistl CLI or open the dashboard on this machine"
                    ),
                    _ => bail!("`{cmd}` requires the mistl CLI or a local dashboard session"),
                }
            }
            _ => bail!("`{cmd}` is available only through the local mistl CLI"),
        }
    }
    // Room shortcuts are configuration writes and must share config.set's policy.
    if matches!(cmd, "escrow.rooms.add" | "escrow.rooms.remove") {
        authorize(caller, "config.set", &json!({"path": "escrow.rooms"}))?;
        if cmd == "escrow.rooms.add" {
            authorize(caller, "config.set", &json!({"path": "escrow.enabled"}))?;
        }
    }
    if caller != (Caller::Http { remote: true }) {
        return Ok(());
    }
    // A key counts as "present" unless absent or JSON null (the UI sends
    // `output` only when the user typed one).
    let has = |key: &str| args.get(key).is_some_and(|v| !v.is_null());
    let denied = match cmd {
        // Scheduler jobs are shell command lines.
        "sched.add" => Some("defines a shell command"),
        "sched.set" if has("command") => Some("defines a shell command"),
        // Reads an arbitrary local file into the store / sandbox.
        "store.put" | "store.put-file" if has("path") => Some("reads an arbitrary local path"),
        "store.sandbox.import" => Some("reads an arbitrary local path"),
        "escrow.import" => Some("reads an arbitrary local path"),
        "web.publish" => Some("reads an arbitrary local path"),
        "store.folder-share" => Some("publishes an arbitrary local directory"),
        // Writes to a caller-chosen local path.
        "escrow.export" => Some("writes to an arbitrary local path"),
        "store.get" | "store.get-file" | "store.fetch-share" | "store.sandbox.export"
            if has("output") =>
        {
            Some("writes to an arbitrary local path")
        }
        // Directory listing of the daemon host's filesystem.
        "store.browse-dirs" if has("path") => Some("lists an arbitrary local directory"),
        "store.folder-sync" if has("dir") => Some("writes to an arbitrary local directory"),
        // Who may use this node's services, API credentials and delegated
        // grants -- the same class as `ai.trusted_providers` /
        // `tunnel.allow_peers` below. Read-only views stay available.
        c if c.starts_with("authz.")
            && !matches!(
                c,
                "authz.show"
                    | "authz.usage"
                    | "authz.peers"
                    | "authz.token.list"
                    | "authz.cap.list"
                    | "authz.cap.verify"
                    | "authz.grant.list"
                    | "authz.events"
            ) =>
        {
            Some("changes who is trusted or issues credentials")
        }
        "config.set"
            if args
                .get("path")
                .and_then(Value::as_str)
                .is_some_and(remote_config_denied) =>
        {
            Some(
                "changes a setting that controls daemon startup, grants code execution, or redirects trust or paths",
            )
        }
        _ => None,
    };
    match denied {
        Some(why) => bail!(
            "`{cmd}` is not available from a remote dashboard session ({why}); \
             use the mistl CLI or open the dashboard on this machine"
        ),
        None => Ok(()),
    }
}

/// Route a request from daemon-internal code (tray, the dashboard's own
/// upload/download handlers). IPC and HTTP use [`dispatch_as`].
pub async fn dispatch(cmd: &str, args: Value, state: &Arc<AppState>) -> Result<Value> {
    dispatch_as(Caller::Internal, cmd, args, state).await
}

/// Route a request, enforcing the per-caller restrictions of [`authorize`].
pub async fn dispatch_as(
    caller: Caller,
    cmd: &str,
    args: Value,
    state: &Arc<AppState>,
) -> Result<Value> {
    // The router's future holds every command's state. Keep it on the heap so
    // callers that embed a dispatch (e.g. the dashboard upload handlers) do
    // not overflow a tokio worker's stack in unoptimized builds.
    let _work = activity::for_command(cmd);
    Box::pin(dispatch_routed(caller, cmd, args, state)).await
}

async fn dispatch_routed(
    caller: Caller,
    cmd: &str,
    args: Value,
    state: &Arc<AppState>,
) -> Result<Value> {
    authorize(caller, cmd, &args)?;
    // An explicit `update.apply` skips the default-repo check inside the
    // updater. Remote sessions must not select a version (which may downgrade)
    // or apply from a non-default `update.repo`.
    if caller == (Caller::Http { remote: true }) && cmd == "update.apply" {
        if args
            .get("version")
            .and_then(Value::as_str)
            .is_some_and(|version| !version.is_empty())
        {
            bail!(
                "`update.apply` with a version is available only locally (CLI or a loopback dashboard session)"
            );
        }
        let repo = state.config().update.repo;
        let repo = repo.trim();
        if !repo.is_empty() && !repo.eq_ignore_ascii_case(crate::update::REPO_DEFAULT) {
            bail!(
                "`update.apply` is not available from a remote dashboard session (update.repo is not the default); use the mistl CLI"
            );
        }
    }
    // Local policy edits work offline; cap delivery / revocation broadcasts
    // simply report that nothing was sent.
    if !state.network.permitted()
        && (!crate::network::offline_command_allowed(cmd)
            // The offline self-test and the local model are for this machine,
            // not remote sessions.
            || (caller == (Caller::Http { remote: true })
                && (cmd == "stream.selftest.start"
                    || crate::network::offline_ai_command(cmd))))
        && !cmd.starts_with("authz.")
        // Stored locally; the parts that need peers or a model check again.
        && !cmd.starts_with("board.")
        && !cmd.starts_with("companion.")
        && !matches!(cmd, "key.state" | "key.devices" | "key.revoke-device" | "key.next.set")
        && !cmd.starts_with("key.next.")
        && !cmd.starts_with("key.succeed")
        && !matches!(cmd, "key.reopen.list" | "key.reopen.approve" | "key.reopen.deny")
        // Local VMs run offline; creating one may download its base image.
        && !(cmd.starts_with("vm.") && (cmd != "vm.create" || args["template"].is_object()))
        && !matches!(
            cmd,
            "escrow.status"
                | "agentnet.status"
                | "agentnet.peers"
                | "agentnet.agreements"
                | "agentnet.hook.add"
                | "agentnet.hook.ls"
                | "agentnet.hook.rm"
                | "agentnet.overview"
                | "agentnet.net.list"
                | "agentnet.net.leave"
                | "agentnet.net.policy"
                | "escrow.auto.slots"
                | "escrow.rooms.list"
                | "escrow.rooms.add"
                | "escrow.rooms.remove"
                | "escrow.export"
                | "escrow.import"
                | "mcp.providers"
                | "mcp.status"
                | "mcp.audit"
                | "mcp.pair.status"
                | "mcp.revoke_all"
        )
    {
        state.network.require_online_for(cmd)?;
    }
    match cmd {
        "mcp.providers" => Ok(state.mcp.providers()),
        "mcp.audit" => Ok(state.mcp.audit()),
        "mcp.status" | "mcp.pair.start" | "mcp.pair.status" | "mcp.pair.approve"
        | "mcp.pair.reject" | "mcp.revoke_all" => {
            crate::mcp::secure::command(cmd, args, state).await
        }
        "network.status" => {
            let mut status = state.network.status();
            crate::net::add_connection_status(&mut status);
            Ok(status)
        }
        "network.set" => {
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .context("network.set requires enabled: boolean")?;
            match state.network.set(enabled) {
                Ok(true) => {
                    if !enabled {
                        state.mcp.close();
                    }
                    let state = state.clone();
                    // Let IPC/HTTP deliver the pending state before stopping this process.
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        state.request_restart();
                    });
                }
                Ok(false) => {}
                Err(error) => {
                    if !enabled {
                        state.mcp.close();
                        let state = state.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            // Do not restart from a previous persisted ON value.
                            state.request_shutdown();
                        });
                    }
                    return Err(error);
                }
            }
            Ok(state.network.status())
        }
        "daemon.status" => Ok(json!({
            "build": crate::runtime::build_info(),
            "network": state.network.status(),
            "rooms": crate::net::room_counts(),
            "peer_relay": crate::peer_relay::status(state, &crate::net::joined_rooms().await),
            "pid": std::process::id(),
            "uptime_secs": state.started_at.elapsed().as_secs(),
            "version": env!("CARGO_PKG_VERSION"),
            // `null` when the UI is disabled or failed to bind.
            "dashboard": state.dashboard_url(),
            "restart_pending": state.config_restart_status(),
        })),
        "daemon.stop" => {
            state.request_shutdown();
            Ok(json!({ "stopping": true }))
        }
        "daemon.restart" => {
            state.request_restart();
            Ok(json!({ "restarting": true }))
        }
        "logs.tail" => {
            let since = args.get("since").and_then(Value::as_u64).unwrap_or(0);
            Ok(json!({ "entries": crate::devlog::tail(since) }))
        }
        "logs.clear" => {
            crate::devlog::clear();
            Ok(json!({ "cleared": true }))
        }
        "config.show" | "config.get" => {
            let mut value = serde_json::to_value(state.config())?;
            // Never hand secrets to clients. Mask the per-provider
            // api_key -- an empty string is left as-is so the dashboard can
            // show "not set" vs. "set", and set_by_path substitutes the
            // real value back in when a masked array round-trips.
            if let Some(providers) = value["ai"]["providers"].as_array_mut() {
                for provider in providers {
                    let is_set = matches!(provider["api_key"].as_str(), Some(k) if !k.is_empty());
                    if is_set {
                        provider["api_key"] = json!("***");
                    }
                }
            }
            // Webhook sink header values and URL credentials/query strings
            // are secrets too; set_by_path restores them on a round trip.
            config::mask_bot_webhook_secrets(&mut value);
            config::mask_turn_credentials(&mut value);
            if cmd == "config.get" {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .context("config.get needs a string `path`")?;
                let mut field = &value;
                for key in path.split('.') {
                    field = field
                        .get(key)
                        .with_context(|| format!("unknown config path {path:?}"))?;
                }
                return Ok(field.clone());
            }
            Ok(value)
        }
        "config.set" => {
            let _apply = state.config_apply.lock().await;
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .context("config.set needs a string `path` (e.g. \"ai.default_ref\")")?;
            let value = args.get("value").cloned().unwrap_or(Value::Null);
            let previous_ai = state.config().ai;
            if path == "nostr.enabled" && value == json!(true) {
                crate::nostr::check_enable(state).await?;
            }
            state.set_config_path(path, value)?;
            if config::applies_when(path) == "auto restart" {
                state.schedule_config_restart();
            } else {
                // Further edits in the same batch also postpone a pending restart.
                state.rearm_config_restart();
            }
            if state.network.permitted() {
                match path {
                    "tunnel.enabled" => {
                        let cmd = if state.config().tunnel.enabled {
                            "tunnel.start"
                        } else {
                            "tunnel.stop"
                        };
                        crate::tunnel::handle(cmd, json!({}), state).await?;
                    }
                    "nostr.enabled" => {
                        let cmd = if state.config().nostr.enabled {
                            "nostr.start"
                        } else {
                            "nostr.stop"
                        };
                        crate::nostr::handle(cmd, json!({}), state).await?;
                    }
                    _ => {}
                }
            }
            if path == "ai.providers" {
                crate::ai::spawn_http_refresh(state.clone(), Some(&previous_ai));
            }
            if path == "network.membership_allowlist" {
                state.config().network.apply();
            }
            if path == "ai.trusted_providers" {
                crate::ai::apply_trusted_providers(state);
            }
            // Finish applying room membership and advertisements before
            // replying so disabled providers cannot accept another request.
            if state.network.permitted()
                && matches!(
                    path,
                    "ai.providers"
                        | "ai.default_ref"
                        | "ai.default_reasoning_effort"
                        | "ai.tts"
                        | "ai.tts.speed"
                        | "ai.stt"
                        | "bot.pipelines"
                )
            {
                crate::ai::reload_provider_if_running(state).await?;
            }
            Ok(json!({ "saved": true, "applies": config::applies_when(path) }))
        }
        "key.state" | "key.devices" | "key.revoke-device" | "key.next.set" => {
            crate::auth_state::handle(cmd, args, state).await
        }
        _ if cmd.starts_with("key.reopen.") => {
            crate::identity::reopen::handle(cmd, args, state).await
        }
        "key.delegate" | "key.pair.start" | "key.pair.status" => {
            let mut result = crate::identity::handle(cmd, args, state).await?;
            if (cmd == "key.pair.start" || result.get("grants").is_some_and(Value::is_array))
                && let (Some(fields), Some(notice)) =
                    (result.as_object_mut(), crate::auth_state::notice())
            {
                fields.insert("notice".into(), json!(notice));
            }
            Ok(result)
        }
        _ => match cmd.split_once('.').map(|(ns, _)| ns) {
            Some("profile") | Some("key") => crate::identity::handle(cmd, args, state).await,
            Some("store") => crate::storage::handle(cmd, args, state).await,
            Some("stream") => crate::stream::handle(cmd, args, state).await,
            Some("chat") => crate::chat_relay::handle(cmd, args, state).await,
            Some("escrow") => crate::escrow::handle(cmd, args, state).await,
            Some("authz") => crate::authz::handle(cmd, args, state).await,
            Some("board") => crate::board::handle(cmd, args, state).await,
            Some("companion") => crate::companion::handle(cmd, args, state).await,
            Some("dm") => crate::dm::handle(cmd, args, state).await,
            Some("agentnet") => {
                let mut args = args;
                if caller != Caller::Ipc && matches!(cmd, "agentnet.status" | "agentnet.peers") {
                    if !args.is_object() {
                        args = json!({});
                    }
                    args["net"] = json!(crate::agentnet::GLOBAL);
                }
                crate::agentnet::handle(cmd, args, state).await
            }
            Some("peers") => crate::net::peer_profile::handle(cmd, args, state).await,
            Some("sched") => crate::scheduler::handle(cmd, args, state).await,
            Some("bot") => crate::bot::handle(cmd, args, state).await,
            Some("consensus") => crate::consensus::handle(cmd, args, state).await,
            Some("topology") => crate::topology::handle(cmd, args, state).await,
            Some("ai") => crate::ai::handle(cmd, args, state).await,
            Some("diag") => crate::diag::handle(cmd, args, state).await,
            Some("tunnel") => crate::tunnel::handle(cmd, args, state).await,
            Some("vm") => crate::vm::handle(cmd, args, state).await,
            Some("web") => crate::web_host::handle(cmd, args, state).await,
            Some("nostr") => crate::nostr::handle(cmd, args, state).await,
            Some("update") => crate::update::handle(cmd, args, state).await,
            Some("install") | Some("autostart") | Some("cli_path") => {
                crate::install::handle(cmd, args, state).await
            }
            _ => bail!("unknown command: {cmd}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dashboard_can_read_ai_effort_and_speed_without_unmasking_secrets() {
        let state = AppState::for_test();
        let config = config::set_by_path(
            &state.config(),
            "ai.tts",
            json!({"provider_id":"http","model":"speech","speed":1.25}),
        )
        .unwrap();
        let config =
            config::set_by_path(&config, "ai.default_reasoning_effort", json!("none")).unwrap();
        state.set_config(config);
        for caller in [LOCAL, REMOTE] {
            let value = dispatch_as(caller, "config.show", json!({}), &state)
                .await
                .unwrap();
            assert_eq!(value["ai"]["default_reasoning_effort"], "none");
            assert_eq!(value["ai"]["tts"]["speed"], 1.25);
            assert_eq!(
                dispatch_as(caller, "config.get", json!({"path":"ai.tts.speed"}), &state)
                    .await
                    .unwrap(),
                json!(1.25)
            );
            assert_eq!(
                dispatch_as(
                    caller,
                    "config.get",
                    json!({"path":"ai.default_reasoning_effort"}),
                    &state
                )
                .await
                .unwrap(),
                json!("none")
            );
            for path in ["ai.default_reasoning_effort", "ai.tts.speed"] {
                authorize(caller, "config.set", &json!({"path":path,"value":null})).unwrap();
            }
        }
    }

    #[test]
    fn external_apply_is_ipc_only_but_get_and_remove_allow_all_dashboard_callers() {
        for caller in [
            Caller::Ipc,
            Caller::Internal,
            Caller::Http { remote: false },
            Caller::Http { remote: true },
        ] {
            assert_eq!(
                authorize(caller, "ai.external.apply", &json!({})).is_ok(),
                caller == Caller::Ipc
            );
            authorize(caller, "ai.external.get", &json!({})).unwrap();
            authorize(caller, "ai.external.remove", &json!({"owner":"app"})).unwrap();
        }
    }

    #[tokio::test]
    async fn config_views_mask_turn_credentials_and_config_set_rejects_the_mask() {
        let state = AppState::for_test();
        let path = "network.ice_servers";
        let servers = json!([
            {"urls": ["stun:stun.example.com:3478"], "username": null, "credential": null},
            {"urls": ["turn:turn.example.com:3478"], "username": "user", "credential": "password"},
        ]);
        state.set_config(config::set_by_path(&state.config(), path, servers.clone()).unwrap());
        let mut masked = servers;
        masked[1]["credential"] = json!("***");

        for caller in [Caller::Ipc, LOCAL, REMOTE] {
            let shown = dispatch_as(caller, "config.show", json!({}), &state)
                .await
                .unwrap();
            assert_eq!(shown["network"]["ice_servers"], masked);
            let value = dispatch_as(caller, "config.get", json!({"path": path}), &state)
                .await
                .unwrap();
            assert_eq!(value, masked);
        }

        let err = dispatch_as(
            Caller::Ipc,
            "config.set",
            json!({"path": path, "value": masked}),
            &state,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("re-enter the real TURN credential")
        );
    }

    #[tokio::test]
    async fn config_show_masks_provider_keys_and_keeps_current_ai_shape() {
        let state = AppState::for_test();
        let mut config = Config::default();
        config.ai.providers.push(config::AiProviderConfig {
            id: "http".into(),
            base_url: "http://local/v1".into(),
            api_key: "secret".into(),
            ..Default::default()
        });
        config.ai.default_ref = Some(config::ModelRef {
            provider_id: "http".into(),
            model: "raw".into(),
        });
        state.set_config(config);
        let shown = dispatch("config.show", json!({}), &state).await.unwrap();
        assert_eq!(
            shown["ai"],
            json!({ "default_ref": { "provider_id": "http", "model": "raw" }, "default_reasoning_effort": null, "tts": null, "stt": null,
            "providers": [{ "id": "http", "label": "", "base_url": "http://local/v1", "api_key": "***",
                "enabled": true, "models": [], "models_fetched_at": null, "provide": false, "shared": [] }],
            "api_listen": "127.0.0.1:6478", "api_allowed_origins": crate::config::DEFAULT_API_ALLOWED_ORIGINS,
            "request_timeout_secs": 120, "trusted_providers": [] })
        );
    }

    const REMOTE: Caller = Caller::Http { remote: true };
    const LOCAL: Caller = Caller::Http { remote: false };
    const MSG: &str = "not available from a remote dashboard session";

    #[test]
    fn remote_http_denies_dangerous_config_keys() {
        for path in [
            "tunnel.stdio_enabled",
            "tunnel.stdio_command",
            "tunnel.auto_accept",
            "tunnel.allow_peers",
            "update.repo",
            "update.auto_check",
            "storage.blocks_dir",
            "storage.export_dir",
            "scheduler.enabled",
            "ui.listen",
            "ai.providers",
            "ai.upstream_url",
            "ai.api_allowed_origins",
            "companion.allowed_origins",
            "stream.rtsp_url",
            "foo.some_dir",
            "foo.bind_listen",
        ] {
            let args = json!({"path": path, "value": null});
            let err = authorize(REMOTE, "config.set", &args)
                .unwrap_err()
                .to_string();
            assert!(err.contains(MSG), "{path}: {err}");
        }
        for path in [
            "ai.default_ref",
            "bot.pipelines",
            "tunnel.room_id",
            "tunnel.rooms",
            "identity.display_name",
        ] {
            authorize(REMOTE, "config.set", &json!({"path": path, "value": 1}))
                .unwrap_or_else(|e| panic!("{path}: {e}"));
        }
    }

    #[test]
    fn auto_restart_config_is_local_only() {
        for path in [
            "network.signaling_relays",
            "network.ice_servers",
            "escrow.enabled",
            "escrow.rooms",
            "escrow.replication",
            "peer_relay.enabled",
            "peer_relay.rooms",
            "chat_relay.enabled",
            "chat_relay.rooms",
            "ai.room_id",
            "stream.room",
            "stream.relay_room",
            "stream.share_room",
        ] {
            assert_eq!(config::applies_when(path), "auto restart");
            let args = json!({"path": path, "value": null});
            assert!(authorize(REMOTE, "config.set", &args).is_err(), "{path}");
            authorize(LOCAL, "config.set", &args).unwrap();
            authorize(Caller::Ipc, "config.set", &args).unwrap();
        }
    }

    #[test]
    fn remote_http_denies_authz_mutations_but_allows_views() {
        for cmd in [
            "authz.mode.set",
            "authz.allow.add",
            "authz.deny.remove",
            "authz.limits.set",
            "authz.api.set",
            "authz.token.create",
            "authz.token.revoke",
            "authz.cap.issue",
            "authz.cap.import",
            "authz.issuer.add",
        ] {
            let err = authorize(REMOTE, cmd, &json!({})).unwrap_err().to_string();
            assert!(err.contains(MSG), "{cmd}: {err}");
            authorize(LOCAL, cmd, &json!({})).unwrap_or_else(|e| panic!("{cmd}: {e}"));
        }
        for cmd in [
            "authz.show",
            "authz.usage",
            "authz.peers",
            "authz.token.list",
            "authz.cap.list",
            "authz.cap.verify",
            "authz.grant.list",
            "authz.events",
        ] {
            authorize(REMOTE, cmd, &json!({})).unwrap_or_else(|e| panic!("{cmd}: {e}"));
        }
    }

    #[test]
    fn agentnet_history_is_ipc_only_and_overview_allows_local_dashboard() {
        let args = json!({"net": "0123456789abcdef0123456789abcdef"});
        authorize(Caller::Ipc, "agentnet.agreements", &args).unwrap();
        assert!(authorize(LOCAL, "agentnet.agreements", &args).is_err());
        assert!(authorize(REMOTE, "agentnet.agreements", &json!({})).is_err());
        authorize(LOCAL, "agentnet.overview", &args).unwrap();
        assert!(authorize(REMOTE, "agentnet.overview", &json!({})).is_err());
    }

    #[test]
    fn agentnet_hooks_require_local_ipc() {
        for cmd in ["agentnet.hook.add", "agentnet.hook.ls", "agentnet.hook.rm"] {
            authorize(Caller::Ipc, cmd, &json!({})).unwrap();
            for caller in [LOCAL, REMOTE, Caller::Internal] {
                assert!(authorize(caller, cmd, &json!({})).is_err(), "{cmd}");
            }
        }
        let opt_in = json!({"path": "agentnet.hook_allow_external", "value": true});
        assert!(authorize(REMOTE, "config.set", &opt_in).is_err());
    }

    #[tokio::test]
    async fn board_is_ipc_only_and_works_offline() {
        for cmd in ["board.ls", "board.post", "board.agent.register"] {
            authorize(Caller::Ipc, cmd, &json!({})).unwrap();
            for caller in [LOCAL, REMOTE, Caller::Internal] {
                assert!(authorize(caller, cmd, &json!({})).is_err(), "{cmd}");
            }
        }
        let model = json!({"path": "board.embedding_model", "value": "m"});
        assert!(authorize(REMOTE, "config.set", &model).is_err());

        let dir = std::env::temp_dir().join(format!("mistl-board-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = AppState::for_test();
        Arc::get_mut(&mut state).unwrap().network = crate::network::NetworkControl::load(&dir);
        assert!(!state.network.permitted());
        // Rejected by the board's argument check, past the offline gate and
        // before it opens any file.
        let error = dispatch_as(Caller::Ipc, "board.ls", json!({"limit": "x"}), &state)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("board arguments"), "{error:#}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn companion_commands_are_ipc_only_and_work_offline() {
        for cmd in [
            "companion.create",
            "companion.ls",
            "companion.pair",
            "companion.unpair",
            "companion.rm",
        ] {
            authorize(Caller::Ipc, cmd, &json!({})).unwrap();
            for caller in [LOCAL, REMOTE, Caller::Internal] {
                assert!(authorize(caller, cmd, &json!({})).is_err(), "{cmd}");
            }
        }
        let f = crate::companion::tests::Fixture::new().await;
        assert!(!f.app.network.permitted());
        let list = dispatch_as(Caller::Ipc, "companion.ls", json!({}), &f.app)
            .await
            .unwrap();
        assert_eq!(list["companions"][0]["id"], f.id);
    }

    #[test]
    fn agentnet_settings_are_not_remote_dashboard_writable() {
        for path in [
            "agentnet.enabled",
            "agentnet.global",
            "agentnet.accept",
            "agentnet.allow",
            "agentnet.caps",
            "agentnet.hook_allow_external",
        ] {
            let set = json!({"path": path, "value": null});
            assert!(authorize(REMOTE, "config.set", &set).is_err(), "{path}");
            authorize(LOCAL, "config.set", &set).unwrap();
            authorize(Caller::Ipc, "config.set", &set).unwrap();
        }
    }

    #[tokio::test]
    async fn agentnet_network_commands_are_refused_while_offline() {
        let dir =
            std::env::temp_dir().join(format!("mistl-agentnet-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = AppState::for_test();
        Arc::get_mut(&mut state).unwrap().network = crate::network::NetworkControl::load(&dir);
        assert!(!state.network.permitted());
        // Commands that join a room or send to peers never reach the handler.
        for cmd in [
            "agentnet.call",
            "agentnet.publish",
            "agentnet.subscribe",
            "agentnet.poll",
            "agentnet.net.create",
            "agentnet.net.join",
            "agentnet.net.invite",
            "agentnet.net.revoke",
        ] {
            let err = dispatch_as(Caller::Ipc, cmd, json!({}), &state)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("external connections are OFF"), "{cmd}: {err}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn escrow_membership_changes_require_local_ipc() {
        let config = json!({"path":"escrow.replication","value":[]});
        assert!(authorize(REMOTE, "config.set", &config).is_err());
        authorize(LOCAL, "config.set", &config).unwrap();
        let args = json!({"room":"room-a","voters":["0123456789abcdef"],"learners":[]});
        authorize(Caller::Ipc, "escrow.replication.membership", &args).unwrap();
        for caller in [LOCAL, REMOTE, Caller::Internal] {
            assert!(authorize(caller, "escrow.replication.membership", &args).is_err());
        }
    }

    #[test]
    fn escrow_client_requests_require_local_ipc() {
        let args = json!({"room":"room-a","peer":"0123456789abcdef",
            "request":{"v":1,"type":"escrow_get","slot":"ab".repeat(16)}});
        authorize(Caller::Ipc, "escrow.client.request", &args).unwrap();
        for caller in [LOCAL, REMOTE, Caller::Internal] {
            assert!(authorize(caller, "escrow.client.request", &args).is_err());
        }
    }

    #[test]
    fn only_vm_views_are_available_from_remote_http() {
        let args = json!({});
        for cmd in [
            "vm.create",
            "vm.protect",
            "vm.start",
            "vm.stop",
            "vm.rm",
            "vm.checkpoint",
            "vm.restore",
            "vm.move",
            "vm.ha.enable",
            "vm.ha.join",
            "vm.ha.disable",
            "vm.disconnect",
            "vm.pool.create",
            "vm.pool.join",
            "vm.pool.leave",
            "vm.pool.invite",
        ] {
            for caller in [Caller::Ipc, LOCAL] {
                authorize(caller, cmd, &args).unwrap();
            }
            let error = authorize(REMOTE, cmd, &args).unwrap_err().to_string();
            assert!(error.contains(MSG), "{cmd}: {error}");
            assert!(error.contains("use the mistl CLI or open the dashboard on this machine"));
            assert!(authorize(Caller::Internal, cmd, &args).is_err(), "{cmd}");
        }
        for cmd in [
            "vm.list",
            "vm.status",
            "vm.doctor",
            "vm.templates",
            "vm.logs",
            "vm.checkpoints",
            "vm.ha.status",
            "vm.pool.status",
        ] {
            for caller in [Caller::Ipc, LOCAL, REMOTE, Caller::Internal] {
                authorize(caller, cmd, &args).unwrap();
            }
        }
    }

    #[test]
    fn only_web_views_are_available_from_remote_http() {
        let args = json!({"site": "a".repeat(32), "path": "/tmp/site"});
        for cmd in [
            "web.publish",
            "web.install",
            "web.rm",
            "web.trust",
            "web.untrust",
        ] {
            for caller in [Caller::Ipc, LOCAL] {
                authorize(caller, cmd, &args).unwrap();
            }
            let error = authorize(REMOTE, cmd, &args).unwrap_err().to_string();
            assert!(error.contains(MSG), "{cmd}: {error}");
            assert!(authorize(Caller::Internal, cmd, &args).is_err(), "{cmd}");
        }
        for cmd in ["web.ls", "web.status", "web.url"] {
            for caller in [Caller::Ipc, LOCAL, REMOTE, Caller::Internal] {
                authorize(caller, cmd, &args).unwrap();
            }
        }
        authorize(Caller::Ipc, "web.future", &args).unwrap();
        assert!(authorize(LOCAL, "web.future", &args).is_err());
        for path in ["web.enabled", "web.listen", "web.max_site_bytes"] {
            let set = json!({"path": path, "value": null});
            assert!(authorize(REMOTE, "config.set", &set).is_err(), "{path}");
            authorize(LOCAL, "config.set", &set).unwrap();
        }
    }

    #[test]
    fn vm_cli_only_commands_require_ipc() {
        let args = json!({});
        for cmd in ["vm.key", "vm.connect", "vm.future", "vm.ha.future"] {
            authorize(Caller::Ipc, cmd, &args).unwrap();
            for caller in [LOCAL, REMOTE, Caller::Internal] {
                let error = authorize(caller, cmd, &args).unwrap_err();
                assert_eq!(
                    error.to_string(),
                    format!("`{cmd}` is available only through the local mistl CLI")
                );
            }
        }
    }

    #[test]
    fn escrow_dashboard_commands_follow_config_policy() {
        for caller in [LOCAL, REMOTE, Caller::Ipc, Caller::Internal] {
            for cmd in ["escrow.status", "escrow.auto.slots", "escrow.rooms.list"] {
                authorize(caller, cmd, &json!({})).unwrap();
            }
            let rooms_allowed =
                authorize(caller, "config.set", &json!({"path": "escrow.rooms"})).is_ok();
            let enabled_allowed =
                authorize(caller, "config.set", &json!({"path": "escrow.enabled"})).is_ok();
            assert_eq!(
                authorize(caller, "escrow.rooms.add", &json!({"room": "tce-test"})).is_ok(),
                rooms_allowed && enabled_allowed
            );
            assert_eq!(
                authorize(caller, "escrow.rooms.remove", &json!({"room": "tce-test"})).is_ok(),
                rooms_allowed
            );
        }
    }

    #[test]
    fn escrow_transfer_paths_require_local_callers() {
        for cmd in ["escrow.export", "escrow.import"] {
            for args in [json!({"path":"/tmp/export.mistl-escrow"}), json!({})] {
                assert!(
                    authorize(REMOTE, cmd, &args)
                        .unwrap_err()
                        .to_string()
                        .contains(MSG)
                );
                for caller in [LOCAL, Caller::Ipc, Caller::Internal] {
                    authorize(caller, cmd, &args).unwrap();
                }
            }
        }
    }

    #[test]
    fn whole_section_config_set_is_rejected_by_set_by_path() {
        // No `section.field` dot -> invalid, so a whole-section set cannot
        // smuggle stdio keys past the per-key denylist.
        let cfg = Config::default();
        assert!(config::set_by_path(&cfg, "tunnel", json!({"stdio_enabled": true})).is_err());
    }

    #[test]
    fn peer_locality() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        for local in ["127.0.0.1", "127.9.9.9", "::1", "::ffff:127.0.0.1"] {
            let peer = std::net::SocketAddr::new(ip(local), 50101);
            assert!(is_local_peer(peer), "{local}");
            assert_eq!(Caller::http_from(peer), LOCAL);
        }
        for remote in ["192.168.1.5", "10.0.0.2", "::ffff:192.168.1.5", "fe80::1"] {
            let peer = std::net::SocketAddr::new(ip(remote), 50101);
            assert!(!is_local_peer(peer), "{remote}");
            assert_eq!(Caller::http_from(peer), REMOTE);
        }
    }

    #[test]
    fn tunneled_loopback_http_is_remote() {
        let local = "127.0.0.4:50102".parse().unwrap();
        let mapped = "[::ffff:127.0.0.4]:50102".parse().unwrap();
        let other = "127.0.0.4:50103".parse().unwrap();
        assert_eq!(Caller::http_from(mapped), LOCAL);
        let registration = crate::tunnel::origin::register(local);
        assert_eq!(Caller::http_from(local), REMOTE);
        let caller = Caller::http_from(mapped);
        assert_eq!(caller, REMOTE);
        assert!(authorize(caller, "vm.stop", &json!({})).is_err());
        assert!(authorize(caller, "config.set", &json!({"path": "vm.max_vms"})).is_err());
        assert_eq!(Caller::http_from(other), LOCAL);
        drop(registration);
        assert_eq!(Caller::http_from(mapped), LOCAL);
    }

    #[test]
    fn remote_http_denies_command_and_path_shapes() {
        let denied = [
            (
                "sched.add",
                json!({"name":"x","schedule":"@daily","command":"id"}),
            ),
            ("sched.set", json!({"id":"a","command":"id"})),
            ("store.put", json!({"path":"/etc/passwd"})),
            ("store.put-file", json!({"path":"/x","passphrase":"p"})),
            ("store.get", json!({"id":"c","output":"/tmp/x"})),
            (
                "store.get-file",
                json!({"cid":"c","passphrase":"p","output":"/x"}),
            ),
            ("store.fetch-share", json!({"url":"u","output":"/x"})),
            ("store.sandbox.export", json!({"path":"a","output":"/x"})),
            ("store.sandbox.import", json!({"path":"/x"})),
            ("store.folder-share", json!({"path":"/","passphrase":"p"})),
            ("store.folder-sync", json!({"url":"u","dir":"/x"})),
            ("store.browse-dirs", json!({"path":"/"})),
            ("web.publish", json!({"path":"/home/user/game"})),
            ("web.install", json!({"site":"a".repeat(32)})),
            ("web.trust", json!({"did":"did:key:z6Mk"})),
        ];
        for (cmd, args) in denied {
            let err = authorize(REMOTE, cmd, &args).unwrap_err().to_string();
            assert!(err.contains(MSG), "{cmd}: {err}");
        }
    }

    #[test]
    fn remote_http_allows_dashboard_shapes() {
        let allowed = [
            ("sched.set", json!({"id":"a","enabled":false})),
            ("sched.run", json!({"id":"a"})),
            ("store.get", json!({"id":"c"})),
            ("store.get", json!({"id":"c","output":null})),
            ("store.put-file", json!({"sandbox":"a","passphrase":"p"})),
            (
                "store.get-file",
                json!({"cid":"c","passphrase":"p","to_sandbox":true}),
            ),
            ("store.sandbox.export", json!({"path":"a"})),
            ("store.folder-sync", json!({"url":"u"})),
            (
                "ai.media.generate",
                json!({"kind":"image","model":"image-model","params":{"prompt":"test"}}),
            ),
            ("ai.media.list", json!({})),
            (
                "ai.media.remove",
                json!({"id":"media_00000000000000000000000000000000"}),
            ),
            ("config.show", json!({})),
        ];
        for (cmd, args) in allowed {
            authorize(REMOTE, cmd, &args).unwrap_or_else(|e| panic!("{cmd}: {e}"));
        }
    }

    #[test]
    fn loopback_http_ipc_and_internal_are_unrestricted() {
        for caller in [LOCAL, Caller::Ipc, Caller::Internal] {
            let stdio = json!({"path":"tunnel.stdio_command","value":["sh"]});
            authorize(caller, "config.set", &stdio).unwrap();
            authorize(caller, "sched.add", &json!({"command":"id"})).unwrap();
            authorize(caller, "store.put", &json!({"path":"/x"})).unwrap();
            authorize(caller, "store.get", &json!({"id":"c","output":"/x"})).unwrap();
        }
    }

    #[tokio::test]
    async fn dispatch_as_remote_http_rejects_before_running() {
        let state = AppState::for_test();
        let err = dispatch_as(
            REMOTE,
            "sched.add",
            json!({"name":"x","schedule":"@daily","command":"id"}),
            &state,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains(MSG), "{err}");
    }

    #[tokio::test]
    async fn encrypted_local_store_round_trips_while_offline() {
        let dir = std::env::temp_dir().join(format!(
            "mistl-offline-store-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = AppState::for_test();
        Arc::get_mut(&mut state).unwrap().network = crate::network::NetworkControl::load(&dir);
        assert!(!state.network.permitted());

        let source = dir.join("secret.txt");
        let original = b"confidential notes kept offline".to_vec();
        std::fs::write(&source, &original).unwrap();
        let put = dispatch_as(
            LOCAL,
            "store.put-file",
            json!({"path": source.to_str().unwrap(), "passphrase": "pw"}),
            &state,
        )
        .await
        .unwrap();
        let cid = put["cid"].as_str().unwrap().to_string();

        let output = dir.join("restored.txt");
        dispatch_as(
            LOCAL,
            "store.get-file",
            json!({"cid": cid, "passphrase": "pw", "output": output.to_str().unwrap()}),
            &state,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), original);

        // A CID that is not in the local store says why it cannot be fetched.
        let err = dispatch_as(
            LOCAL,
            "store.get-file",
            json!({"cid": "bafy-not-stored-locally", "passphrase": "pw"}),
            &state,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("not available locally"), "{err}");
        assert!(err.contains("external connections are OFF"), "{err}");

        // Everything that needs a connection is still refused.
        for (cmd, args) in [
            ("store.fetch-share", json!({"url": "tc-share://x"})),
            ("store.connect", json!({})),
            ("store.folder-get", json!({"url": "tc-share://x"})),
            ("store.folder-sync", json!({"url": "tc-share://x"})),
            ("store.folder-sync.ls", json!({})),
            ("store.folder-sync.stop", json!({"folder_id": "a"})),
        ] {
            let err = dispatch_as(LOCAL, cmd, args, &state)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("external connections are OFF"), "{cmd}: {err}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn offline_keeps_remote_job_definition_denied_and_explains_run_refusal() {
        let dir = std::env::temp_dir().join(format!("mistl-sched-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = AppState::for_test();
        Arc::get_mut(&mut state).unwrap().network = crate::network::NetworkControl::load(&dir);
        assert!(!state.network.permitted());
        // Allowing job management offline must not open it to remote sessions.
        let err = dispatch_as(
            REMOTE,
            "sched.add",
            json!({"name":"x","schedule":"@daily","command":"id"}),
            &state,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains(MSG), "{err}");
        for caller in [Caller::Ipc, LOCAL, REMOTE] {
            let err = dispatch_as(caller, "sched.run", json!({"id":"job-000001"}), &state)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(err, crate::network::SCHED_RUN_OFFLINE);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A loopback port nothing listens on right now.
    fn free_loopback_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    fn set_rtsp_url(state: &AppState, url: String) {
        let mut config = state.config();
        config.stream.rtsp_url = url;
        state.set_config(config);
    }

    /// Waits until nothing listens on `ip:port` (the RTSP accept task is
    /// aborted asynchronously, so its listener closes shortly after stop).
    async fn assert_port_released(ip: &str, port: u16) {
        for _ in 0..100 {
            if std::net::TcpListener::bind((ip, port)).is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("something still listens on {ip}:{port}");
    }

    async fn stream_running(state: &Arc<AppState>) -> bool {
        let status = dispatch_as(Caller::Ipc, "stream.status", json!({}), state)
            .await
            .unwrap();
        status["running"].as_bool().unwrap()
    }

    async fn start_selftest(caller: Caller, args: &Value, state: &Arc<AppState>) -> Result<Value> {
        dispatch_as(caller, "stream.selftest.start", args.clone(), state).await
    }

    // One test owns the process-wide stream pipeline slot, so the cases run in
    // sequence here instead of racing each other in parallel tests.
    #[tokio::test]
    async fn stream_selftest_offline_is_loopback_only_and_stoppable() {
        let dir = std::env::temp_dir().join(format!(
            "mistl-offline-selftest-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut state = AppState::for_test();
        Arc::get_mut(&mut state).unwrap().network = crate::network::NetworkControl::load(&dir);
        assert!(!state.network.permitted());
        let selftest = json!({"audio": "none", "fps": 5});

        // Loopback listeners start, report status and stop while OFF. Names
        // and IPv6 hosts are not IP literals to the binder: they bind 127.0.0.1.
        for host in ["127.0.0.1", "localhost", "[::1]"] {
            let port = free_loopback_port();
            set_rtsp_url(&state, format!("rtsp://{host}:{port}/stream"));
            let started = start_selftest(Caller::Ipc, &selftest, &state)
                .await
                .unwrap_or_else(|error| panic!("{host}: {error:#}"));
            let url = started["rtsp_url"].as_str().unwrap();
            assert!(url.contains(&format!(":{port}/")), "{url}");
            let status = dispatch_as(Caller::Ipc, "stream.status", json!({}), &state)
                .await
                .unwrap();
            assert_eq!(status["running"], true, "{host}");
            assert_eq!(status["backend"], "selftest", "{host}");
            // Allowing it offline does not open it to remote dashboard sessions.
            let err = start_selftest(REMOTE, &selftest, &state)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("external connections are OFF"), "{err}");
            let stopped = dispatch_as(LOCAL, "stream.stop", json!({}), &state)
                .await
                .unwrap();
            assert_eq!(stopped["stopped"], true, "{host}");
            assert!(!stream_running(&state).await);
            assert_port_released("127.0.0.1", port).await;
        }

        // A listener other machines could reach is refused before it binds,
        // and the error says how to fix it.
        for host in ["0.0.0.0", "192.0.2.10"] {
            let port = free_loopback_port();
            set_rtsp_url(&state, format!("rtsp://{host}:{port}/stream"));
            let err = start_selftest(Caller::Ipc, &selftest, &state)
                .await
                .unwrap_err();
            let err = format!("{err:#}");
            let reason = format!("would listen on {host}:{port}");
            assert!(err.contains(&reason), "{err}");
            assert!(err.contains("stream.rtsp_url"), "{err}");
            assert!(err.contains("mistl network on"), "{err}");
            assert!(!err.contains("binding RTSP listener"), "{err}");
            assert!(!stream_running(&state).await);
            assert_port_released("0.0.0.0", port).await;
        }

        // Every other way of starting a stream stays blocked.
        let port = free_loopback_port();
        set_rtsp_url(&state, format!("rtsp://127.0.0.1:{port}/stream"));
        for (cmd, args) in [
            ("stream.start", json!({})),
            ("stream.relay.start", json!({"room": "r"})),
            ("stream.share.start", json!({"room": "r"})),
        ] {
            let err = dispatch_as(Caller::Ipc, cmd, args, &state)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("external connections are OFF"), "{cmd}: {err}");
        }

        // Nothing new starts while the daemon is about to restart.
        assert!(state.network.set(true).unwrap());
        let err = start_selftest(Caller::Ipc, &selftest, &state)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("switching"), "{err}");
        assert!(!stream_running(&state).await);
        let stopped = dispatch_as(Caller::Ipc, "stream.stop", json!({}), &state)
            .await
            .unwrap();
        assert_eq!(stopped["stopped"], false);
        std::fs::remove_dir_all(&dir).unwrap();

        // ON: no loopback rule (an unassigned address fails at bind instead).
        let state = AppState::for_test();
        let port = free_loopback_port();
        set_rtsp_url(&state, format!("rtsp://192.0.2.10:{port}/stream"));
        let err = start_selftest(Caller::Ipc, &selftest, &state)
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("binding RTSP listener"), "{err}");

        // `seconds` ends the whole self-test: the RTSP server stops and status
        // reports it stopped, without `stream stop`.
        let port = free_loopback_port();
        set_rtsp_url(&state, format!("rtsp://127.0.0.1:{port}/stream"));
        let timed = json!({"audio": "none", "fps": 5, "seconds": 1});
        start_selftest(Caller::Ipc, &timed, &state).await.unwrap();
        assert!(stream_running(&state).await);
        let mut running = true;
        for _ in 0..100 {
            running = stream_running(&state).await;
            if !running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!running, "selftest outlived its seconds");
        assert_port_released("127.0.0.1", port).await;
    }

    #[tokio::test]
    async fn update_apply_version_is_local_only() {
        let dir =
            std::env::temp_dir().join(format!("mistl-update-guard-{:016x}", rand::random::<u64>()));
        let mut state = AppState::for_test();
        Arc::get_mut(&mut state).unwrap().network = crate::network::NetworkControl::load(&dir);
        assert!(!state.network.permitted());
        let message = "`update.apply` with a version is available only locally (CLI or a loopback dashboard session)";
        for version in ["1.2.3", "v1.2.3-beta.1", "invalid", " "] {
            let err = dispatch_as(REMOTE, "update.apply", json!({"version": version}), &state)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(err, message);
            for caller in [LOCAL, Caller::Ipc, Caller::Internal] {
                // Test state is offline: local calls pass the guard but stop
                // before any GitHub request or executable replacement.
                let err = dispatch_as(caller, "update.apply", json!({"version": version}), &state)
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(err.contains("external connections are OFF"), "{err}");
            }
        }
        for args in [json!({}), json!({"version": null}), json!({"version": ""})] {
            let err = dispatch_as(REMOTE, "update.apply", args, &state)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("external connections are OFF"), "{err}");
        }
        std::fs::remove_file(dir.join("network-state.json")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
