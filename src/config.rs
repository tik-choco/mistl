use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use anyhow::{Context, Result};
use mistlib_core::config::IceServer;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub identity: IdentityConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub stream: StreamConfig,
    #[serde(default)]
    pub chat_relay: ChatRelayConfig,
    #[serde(default)]
    pub escrow: EscrowConfig,
    /// Legacy `[mailbox]` section, from before the p2p store-and-forward
    /// mail feature was removed and the tc-chat relay became its own
    /// module. Deserializable (so an old config.toml keeps loading, and its
    /// relay settings survive the rename) but never re-serialized --
    /// `Config::load` folds it into `chat_relay` via `migrate_legacy` on
    /// first read, then `save()` drops the section from disk for good. Its
    /// mail-only fields (`room_id`, `serve_as_bot`) are deliberately not
    /// modelled: serde ignores them, which is exactly the intent.
    #[serde(default, skip_serializing)]
    pub mailbox: Option<LegacyMailboxConfig>,
    #[serde(default)]
    pub ai: AiConfig,
    #[serde(default)]
    pub ui: UiConfig,
    #[serde(default)]
    pub update: UpdateConfig,
    #[serde(default)]
    pub scheduler: SchedulerConfig,
    #[serde(default)]
    pub bot: BotConfig,
    #[serde(default, deserialize_with = "TunnelConfig::deserialize_normalized")]
    pub tunnel: TunnelConfig,
    #[serde(default)]
    pub nostr: NostrConfig,
    #[serde(default)]
    pub network: NetworkConfig,
    #[serde(default)]
    pub peer_relay: PeerRelayConfig,
    #[serde(default)]
    pub vm: VmConfig,
    #[serde(default)]
    pub web: WebConfig,
    #[serde(default)]
    pub agentnet: AgentNetConfig,
    #[serde(default)]
    pub board: BoardConfig,
    #[serde(default)]
    pub companion: CompanionConfig,
}

/// Companion API, served on the AI API's listener.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompanionConfig {
    /// Web origins whose pages may call `/companion/` and not the AI API.
    /// Origins of `ai.api_allowed_origins` may call both.
    pub allowed_origins: Vec<String>,
}

impl CompanionConfig {
    fn validate(&self) -> Result<()> {
        for origin in &self.allowed_origins {
            anyhow::ensure!(
                normalize_origin(origin).is_some(),
                "companion.allowed_origins: {origin:?} is not an origin; use http(s)://host[:port] (no path, no wildcard)"
            );
        }
        Ok(())
    }
}

/// Agent bulletin board.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BoardConfig {
    /// Model for semantic search; empty turns it off. Its provider receives
    /// the text of posts.
    pub embedding_model: String,
}

/// Shared agent capabilities and global-network settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentNetConfig {
    pub enabled: bool,
    pub global: bool,
    pub name: String,
    pub max_hops: u8,
    pub direct_publish_max: usize,
    pub hook_allow_external: bool,
    pub accept: AgentNetAccept,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub caps: Vec<AgentNetCapability>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentNetAccept {
    Allowlist,
    Members,
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentNetCapability {
    pub id: String,
    #[serde(default)]
    pub desc: String,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub executor: AgentNetExecutor,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentNetExecutor {
    Agent,
    #[default]
    Echo,
}

impl Default for AgentNetConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            global: true,
            name: "my-agent".into(),
            max_hops: 2,
            direct_publish_max: 8,
            hook_allow_external: false,
            accept: AgentNetAccept::Allowlist,
            allow: Vec::new(),
            deny: Vec::new(),
            caps: Vec::new(),
        }
    }
}

impl AgentNetConfig {
    pub fn validate(&self) -> Result<()> {
        use anyhow::ensure;

        ensure!(
            !self.name.trim().is_empty(),
            "agentnet.name cannot be empty"
        );
        for did in self.allow.iter().chain(&self.deny) {
            ensure!(
                did == "*" || crate::identity::pubkey_from_did(did).is_ok(),
                "agentnet allow and deny rules must be did:key values or *"
            );
        }
        let mut ids = std::collections::HashSet::new();
        for cap in &self.caps {
            ensure!(
                !cap.id.trim().is_empty() && cap.id.len() <= 128 && ids.insert(&cap.id),
                "agentnet capability ids must be distinct and contain 1–128 bytes"
            );
            for tool in &cap.tools {
                ensure!(
                    crate::agent::is_builtin_name(tool),
                    "unknown agentnet tool {tool:?} for capability {:?}",
                    cap.id
                );
            }
        }
        Ok(())
    }
}

/// mistl web (`crate::web_host`): static sites served by a loopback-only
/// gateway at `http://<siteId>.localhost:<port>/`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebConfig {
    /// Host sites (join `mistl-web-v1`, serve installed blocks, gateway).
    pub enabled: bool,
    /// Gateway address; must be a loopback IP. Keep the port stable: it is
    /// part of every site's origin (saves live in that origin's storage).
    pub listen: String,
    /// Largest site this node publishes or installs, in bytes.
    pub max_site_bytes: u64,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            listen: "127.0.0.1:6490".into(),
            max_site_bytes: crate::web_host::site::MAX_SITE_BYTES,
        }
    }
}

impl WebConfig {
    pub fn validate(&self) -> Result<()> {
        let addr: std::net::SocketAddr = self
            .listen
            .parse()
            .with_context(|| format!("web.listen: {:?} is not an ip:port address", self.listen))?;
        if !addr.ip().is_loopback() {
            anyhow::bail!("web.listen must be a loopback address (e.g. 127.0.0.1:6490)");
        }
        if addr.port() == 0 {
            anyhow::bail!("web.listen must use a nonzero port");
        }
        let max = crate::web_host::site::MAX_SITE_BYTES;
        if !(1..=max).contains(&self.max_site_bytes) {
            anyhow::bail!("web.max_site_bytes must be between 1 and {max}");
        }
        Ok(())
    }
}

/// Shared mistlib transport settings and peer-authentication policy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkConfig {
    /// Allow mistlib to negotiate ICE+QUIC with capable native peers.
    pub ice_quic: bool,
    /// Explicit WebSocket signaling relays, replacing the public list.
    /// Read when the process-wide mistlib engine starts.
    pub signaling_relays: Vec<String>,
    /// STUN/TURN servers. Unset uses mistlib's defaults; an empty list disables them.
    pub ice_servers: Option<Vec<IceServer>>,
    /// did:key identities allowed to be "members" for the modules that
    /// consult `peer_auth::admitted` (e.g. consensus). Empty (the default)
    /// means open: any DID-verified peer is admitted. Applied live by
    /// `config.set` and at daemon startup.
    pub membership_allowlist: Vec<String>,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            ice_quic: true,
            signaling_relays: Vec::new(),
            ice_servers: None,
            membership_allowlist: Vec::new(),
        }
    }
}

impl NetworkConfig {
    /// Validates signaling relay URLs and the membership allowlist.
    pub fn validate(&self) -> Result<()> {
        self.validate_signaling_relays()?;
        for did in &self.membership_allowlist {
            if did.len() != 56 || !did.starts_with("did:key:z6Mk") {
                anyhow::bail!(
                    "network.membership_allowlist: {did:?} is not a valid Ed25519 did:key (expected 56 chars starting with \"did:key:z6Mk\")"
                );
            }
        }
        Ok(())
    }

    fn validate_signaling_relays(&self) -> Result<()> {
        const MAX_RELAYS: usize = 16;
        if self.signaling_relays.len() > MAX_RELAYS {
            anyhow::bail!("network.signaling_relays: at most {MAX_RELAYS} entries");
        }
        for (index, relay) in self.signaling_relays.iter().enumerate() {
            if !valid_signaling_relay(relay) {
                anyhow::bail!(
                    "network.signaling_relays[{index}]: expected a ws:// or wss:// URL with a host, without credentials or a fragment"
                );
            }
        }
        Ok(())
    }

    /// Pushes the allowlist into the peer-auth layer: empty -> open.
    pub fn apply(&self) {
        crate::net::peer_auth::set_membership_allowlist(if self.membership_allowlist.is_empty() {
            None
        } else {
            Some(self.membership_allowlist.clone())
        });
    }
}

/// Relaying between room members that cannot connect to each other (see
/// `crate::peer_relay`). All settings require a daemon restart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerRelayConfig {
    /// Off by default: relaying spends this machine's bandwidth on others.
    pub enabled: bool,
    /// Rooms to stay in for relaying. Rooms joined by other features are
    /// relayed too while `enabled`.
    pub rooms: Vec<String>,
    /// Pairs of members relayed at the same time, in total and per member.
    pub max_circuits: u32,
    pub max_circuits_per_peer: u32,
    /// Forwarded bytes per second in each room, in total and per sender.
    pub max_bytes_per_second: u32,
    pub max_bytes_per_second_per_peer: u32,
    /// Accept browsers on this machine that have no WebRTC. A page may name
    /// any room; the engine joins it for as long as a page uses it.
    pub local_link: bool,
    /// Loopback `address:port` for them. Apps need to know it, so the default
    /// is fixed and no other port is tried when it is taken.
    pub local_listen: String,
    /// Web origins whose pages may connect there. Empty: none.
    pub local_origins: Vec<String>,
}

impl Default for PeerRelayConfig {
    fn default() -> Self {
        let engine = mistlib_core::config::PeerRelayConfig::default();
        Self {
            enabled: false,
            rooms: Vec::new(),
            max_circuits: engine.max_circuits,
            max_circuits_per_peer: engine.max_circuits_per_peer,
            max_bytes_per_second: engine.max_bytes_per_second,
            max_bytes_per_second_per_peer: engine.max_bytes_per_second_per_peer,
            local_link: false,
            local_listen: "127.0.0.1:6491".into(),
            local_origins: DEFAULT_API_ALLOWED_ORIGINS.map(String::from).to_vec(),
        }
    }
}

impl PeerRelayConfig {
    pub fn validate(&self) -> Result<()> {
        const MAX_ROOMS: usize = 16;
        if self.rooms.len() > MAX_ROOMS {
            anyhow::bail!("peer_relay.rooms: at most {MAX_ROOMS} rooms");
        }
        for (index, room) in self.rooms.iter().enumerate() {
            if room.is_empty() || room.len() > 256 || room.trim() != room {
                anyhow::bail!(
                    "peer_relay.rooms[{index}]: expected 1-256 bytes without surrounding spaces"
                );
            }
            if self.rooms[..index].contains(room) {
                anyhow::bail!("peer_relay.rooms[{index}]: {room:?} is listed twice");
            }
        }
        for (name, value) in [
            ("max_circuits", self.max_circuits),
            ("max_circuits_per_peer", self.max_circuits_per_peer),
            ("max_bytes_per_second", self.max_bytes_per_second),
            (
                "max_bytes_per_second_per_peer",
                self.max_bytes_per_second_per_peer,
            ),
        ] {
            if value == 0 {
                anyhow::bail!("peer_relay.{name} must be greater than zero");
            }
        }
        let loopback = |listen: &str| {
            listen
                .parse::<std::net::SocketAddr>()
                .is_ok_and(|addr| addr.ip().is_loopback() && addr.port() != 0)
        };
        if !loopback(&self.local_listen) {
            anyhow::bail!(
                "peer_relay.local_listen: expected a loopback address and port such as 127.0.0.1:6491"
            );
        }
        if let Some(bad) = self
            .local_origins
            .iter()
            .find(|origin| normalize_origin(origin).is_none())
        {
            anyhow::bail!(
                "peer_relay.local_origins: {bad:?} is not an origin; use http(s)://host[:port] (no path, no wildcard)"
            );
        }
        Ok(())
    }
}

/// Syntax only; parsing a relay URL must not involve DNS or a connection.
pub(crate) fn valid_signaling_relay(relay: &str) -> bool {
    let Some(authority) = relay
        .strip_prefix("ws://")
        .or_else(|| relay.strip_prefix("wss://"))
        .and_then(|rest| rest.split(['/', '?', '#']).next())
    else {
        return false;
    };
    !authority.is_empty()
        && !authority.contains('@')
        && relay.len() <= 2048
        && !relay.contains(char::is_whitespace)
        && !relay.contains('\\')
        && !relay.contains(char::is_control)
        && url::Url::parse(relay).is_ok_and(|url| {
            url.host().is_some() && url.port() != Some(0) && url.fragment().is_none()
        })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateConfig {
    /// Periodically check GitHub Releases for a newer version.
    pub auto_check: bool,
    /// When a newer version is found, download + verify it and swap the
    /// on-disk binary in place. Restart behaviour is controlled by auto_restart.
    pub auto_apply: bool,
    /// After an automatic update is staged, restart the daemon into it once
    /// nothing a restart would cut off is in use (see docs/updates.md).
    pub auto_restart: bool,
    /// Hours between background update checks.
    pub check_interval_hours: u64,
    /// GitHub repository (owner/name) releases are published to.
    pub repo: String,
    /// Include pre-releases when checking for updates.
    pub prerelease: bool,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            auto_check: true,
            auto_apply: true,
            auto_restart: true,
            check_interval_hours: 6,
            repo: "tik-choco/mistl".into(),
            prerelease: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Serve the embedded web dashboard from the daemon.
    pub enabled: bool,
    /// Dashboard listen address. The dashboard has no auth beyond a
    /// same-origin check, so keep it on loopback.
    pub listen: String,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            listen: "127.0.0.1:6480".into(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IdentityConfig {
    /// Display name shown to peers.
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    /// Directory for content-addressed blocks. Defaults to `<data_dir>/blocks`.
    pub blocks_dir: Option<PathBuf>,
    /// Maximum store size in bytes before LRU eviction of remote blocks.
    pub capacity_bytes: u64,
    /// tc-chat rooms the store joins for peer block exchange. Independent of
    /// `[chat_relay] rooms`/`[ai] room_id`/`[stream] room` for the same reason
    /// those are independent of each other -- the p2p
    /// transport supports multiple simultaneous rooms per process, and here
    /// it's taken further: the store joins *all* listed rooms simultaneously
    /// (mistlib supports multiple rooms per process; see `net::ensure_started`).
    /// Empty by default: the store stays purely local (no network join) until
    /// at least one room is configured. Unlike the other room settings, this
    /// one can be changed at any time -- `storage::store` re-resolves the
    /// whole list on every call, joining newly-added rooms and leaving
    /// removed ones, with no daemon restart required. Accepts either a TOML
    /// array (`room_ids = ["a", "b"]`) or, for back-compat, the old single
    /// `room_id = "a"` string form (also aliased under this field name).
    #[serde(alias = "room_id", deserialize_with = "deserialize_room_ids")]
    pub room_ids: Vec<String>,
    /// Destination directory `store.sandbox.export` writes to when no
    /// explicit `output` is given -- the "extract from the sandbox" default,
    /// used by continuous folder syncs (which materialize into a managed
    /// sandbox subdirectory rather than a user-chosen one; see
    /// `folder_sync`) to get files out onto the real filesystem. Unset by
    /// default, in which case export falls back to `<data_dir>/downloads`.
    /// Read live on every `store.sandbox.export` call, like `room_ids` above,
    /// so this can be changed (or cleared, via `config.set` with a null/empty
    /// value) at any time without a daemon restart.
    pub export_dir: Option<PathBuf>,
    /// Escape hatch restoring the legacy behaviour of answering every valid
    /// folder-access request (anyone holding a share link) with the folder
    /// passphrase, without owner approval. Off by default: requests from
    /// requesters not on the folder's allowlist wait for approval
    /// (`store.folder-access.approve`). Read live.
    pub folder_auto_grant: bool,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            blocks_dir: None,
            capacity_bytes: 10 * 1024 * 1024 * 1024, // 10 GiB
            room_ids: Vec::new(),
            export_dir: None,
            folder_auto_grant: false,
        }
    }
}

/// Accepts either a single room-id string (the pre-multi-room config shape,
/// `room_id = "my-room"`) or a sequence of strings (`room_ids = ["a", "b"]`)
/// and normalizes both to a `Vec<String>`. A blank/whitespace-only single
/// string parses as an empty list, matching the old field's `None` meaning
/// "purely local, no room joined".
fn deserialize_room_ids<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct RoomIdsVisitor;

    impl<'de> serde::de::Visitor<'de> for RoomIdsVisitor {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a room id string or an array of room id strings")
        }

        fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            if value.trim().is_empty() {
                Ok(Vec::new())
            } else {
                Ok(vec![value.to_string()])
            }
        }

        fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut rooms = Vec::new();
            while let Some(room) = seq.next_element::<String>()? {
                rooms.push(room);
            }
            Ok(rooms)
        }
    }

    deserializer.deserialize_any(RoomIdsVisitor)
}

/// Native screen-capture encoder selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamEncoder {
    #[default]
    Auto,
    Hardware,
    Software,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamConfig {
    /// RTSP listen URL served to VRChat video players.
    pub rtsp_url: String,
    /// Capture frame rate.
    pub frame_rate: u32,
    /// Capture audio alongside video.
    pub audio_capture: bool,
    /// Capture backend: "native" (built-in capture/encode, no external tools)
    /// or "ffmpeg" (spawns ffmpeg, the pre-v0.2 pipeline).
    pub capture_backend: String,
    /// Native encoder: auto (hardware with software fallback), hardware, or software.
    pub encoder: StreamEncoder,
    /// Native backend only: downscale captured frames wider than this.
    pub max_width: u32,
    /// Room joined by both `stream relay` (to receive a tc-chat screen
    /// share) and `stream share` (to publish this machine's own capture,
    /// see `stream::share`'s module doc) -- unified into one setting since
    /// a relay and a share pointed at different rooms would never see each
    /// other; the common case is one room shared by every participant.
    /// Independent of `[chat_relay] rooms` and `[ai] room_id` -- the p2p
    /// transport supports multiple simultaneous rooms per process, so this
    /// can still name its own room, or reuse one of theirs.
    pub room: Option<String>,
    /// Legacy pre-unification field name for `room` (used by `stream
    /// relay`). Deserializable so old config.toml files keep loading,
    /// merged into `room` by `migrate_legacy` on first read, then dropped
    /// from disk for good by `#[serde(skip_serializing)]`.
    #[serde(skip_serializing)]
    pub relay_room: Option<String>,
    /// Legacy pre-unification field name for `room` (used by `stream
    /// share`). See `relay_room`.
    #[serde(skip_serializing)]
    pub share_room: Option<String>,
    /// Audio codec served over RTSP for relayed shares: "aac" (transcoded
    /// from Opus; what AVPro reliably plays) or "opus" (passthrough).
    pub audio_codec: String,
    /// Cascade distribution for `stream relay`: relay nodes in the room run
    /// a Raft control plane (`crate::consensus`) to elect a leader, which
    /// re-publishes the sharer's tracks into the room so followers relay
    /// from it instead of the sharer directly. When `false` -- or when the
    /// control plane fails to start -- falls back to the pre-cascade
    /// behavior of locking onto the first video track from anyone, with a
    /// WARN log.
    pub cascade: bool,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            rtsp_url: "rtsp://127.0.0.1:8554/stream".into(),
            frame_rate: 30,
            audio_capture: false,
            capture_backend: "native".into(),
            encoder: StreamEncoder::Auto,
            max_width: 1920,
            room: None,
            relay_room: None,
            share_room: None,
            audio_codec: "aac".into(),
            cascade: true,
        }
    }
}

/// The two `[mailbox]` fields that outlived the mailbox module: the tc-chat
/// relay's room list and master switch, now `[chat_relay] rooms`/`enabled`.
/// See `Config::mailbox`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LegacyMailboxConfig {
    pub chat_rooms: Vec<String>,
    pub chat_relay: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatRelayConfig {
    /// Master switch for the tc-chat relay described by `rooms`. Kept
    /// separate from `rooms` being non-empty so a configured room list can
    /// be temporarily disabled without clearing it. Requires a daemon
    /// restart to take effect.
    pub enabled: bool,
    /// tc-chat rooms to relay (join server-lessly on the user's behalf,
    /// verify + persist signed `tc-chat:*` wires, and answer other peers'
    /// `tc-chat:history-request` replays) -- see `crate::chat_relay`.
    /// Empty (the default) means the relay never joins anything, regardless
    /// of `enabled`. Joined once at daemon start; requires a daemon restart
    /// to take effect.
    pub rooms: Vec<String>,
}

/// Durable encrypted checkpoint escrow. All settings require a daemon restart.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EscrowConfig {
    pub enabled: bool,
    pub rooms: Vec<String>,
    pub replication: Vec<EscrowReplication>,
    pub max_blob_bytes: u64,
    pub max_total_bytes: u64,
    pub max_slots_per_room: usize,
    /// Target copies of each slot kept automatically across the providers
    /// sharing a room (rooms without Raft replication). 1 keeps only the
    /// local copy and turns automatic replication off.
    pub auto_replicas: usize,
    /// A provider unseen this long is replaced in automatic placement.
    pub dead_after_secs: u64,
}

impl Default for EscrowConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            rooms: Vec::new(),
            replication: Vec::new(),
            max_blob_bytes: 32 * 1024 * 1024,
            max_total_bytes: 1024 * 1024 * 1024,
            max_slots_per_room: 1024,
            auto_replicas: 3,
            dead_after_secs: 24 * 60 * 60,
        }
    }
}

impl EscrowConfig {
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(self.rooms.len() <= 64, "escrow.rooms: at most 64 rooms");
        let mut unique = std::collections::HashSet::new();
        for room in &self.rooms {
            anyhow::ensure!(
                crate::escrow::valid_room(room),
                "escrow.rooms: invalid room id"
            );
            anyhow::ensure!(unique.insert(room), "escrow.rooms: duplicate room id");
        }
        let mut replicated = std::collections::HashSet::new();
        for cluster in &self.replication {
            anyhow::ensure!(
                self.rooms.contains(&cluster.room),
                "escrow.replication: room must be configured"
            );
            anyhow::ensure!(
                replicated.insert(&cluster.room),
                "escrow.replication: duplicate room"
            );
            anyhow::ensure!(
                (1..=9).contains(&cluster.voters.len()),
                "escrow.replication: expected 1..9 genesis voters"
            );
            let mut voters = std::collections::HashSet::new();
            for voter in &cluster.voters {
                anyhow::ensure!(
                    crate::escrow::valid_voter(voter) && voters.insert(voter),
                    "escrow.replication: invalid or duplicate voter node id"
                );
            }
            anyhow::ensure!(
                cluster.learners.len() <= 9,
                "escrow.replication: at most 9 initial learners"
            );
            for learner in &cluster.learners {
                anyhow::ensure!(
                    crate::escrow::valid_voter(learner) && voters.insert(learner),
                    "escrow.replication: invalid, duplicate or voting learner node id"
                );
            }
            anyhow::ensure!(
                cluster
                    .migration_seed
                    .as_ref()
                    .is_none_or(|seed| cluster.voters.contains(seed)),
                "escrow.replication: migration seed must be a genesis voter"
            );
        }
        anyhow::ensure!(
            (1..=1024 * 1024 * 1024).contains(&self.max_blob_bytes),
            "escrow.max_blob_bytes: expected 1..1073741824"
        );
        anyhow::ensure!(
            (1..=1u64 << 40).contains(&self.max_total_bytes),
            "escrow.max_total_bytes: expected 1..1099511627776"
        );
        anyhow::ensure!(
            (1..=65536).contains(&self.max_slots_per_room),
            "escrow.max_slots_per_room: expected 1..65536"
        );
        anyhow::ensure!(
            (1..=8).contains(&self.auto_replicas),
            "escrow.auto_replicas: expected 1..8"
        );
        anyhow::ensure!(
            self.dead_after_secs >= 60,
            "escrow.dead_after_secs: expected at least 60"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EscrowReplication {
    pub room: String,
    /// Immutable genesis voters define the cluster identity.
    pub voters: Vec<String>,
    #[serde(default)]
    pub learners: Vec<String>,
    #[serde(default)]
    pub migration_seed: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelInfo {
    /// What the model produces; `None` = unknown (treated like before).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Using the model may incur charges for the provider (cloud API).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub metered: bool,
}

const MAX_PROVIDER_MODEL_INFO: usize = 1024;

pub(crate) fn valid_model_info_key(model: &str) -> bool {
    !model.is_empty() && model.len() <= 512
}

pub(crate) fn valid_model_kind(kind: &str) -> bool {
    (1..=32).contains(&kind.len())
        && kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// HTTP endpoint or Room provider, including discovery cache and per-room sharing.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AiProviderConfig {
    pub id: String,
    pub label: String,
    pub base_url: String,
    pub api_key: String,
    pub enabled: bool,
    pub models: Vec<String>,
    pub models_fetched_at: Option<String>,
    pub provide: bool,
    pub shared: Vec<ModelRef>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_info: BTreeMap<String, ModelInfo>,
}

impl Default for AiProviderConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            label: String::new(),
            base_url: String::new(),
            api_key: String::new(),
            enabled: true,
            models: Vec::new(),
            models_fetched_at: None,
            provide: false,
            shared: Vec::new(),
            model_info: BTreeMap::new(),
        }
    }
}

impl AiProviderConfig {
    pub fn room(&self) -> Option<&str> {
        self.base_url
            .strip_prefix("mist-network://")
            .filter(|r| !r.trim().is_empty())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRef {
    pub provider_id: String,
    pub model: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    pub provider_id: String,
    pub model: String,
    pub voice: Option<String>,
    pub lang_voices: HashMap<String, String>,
    pub speed: Option<f64>,
}

impl VoiceConfig {
    pub fn model_ref(&self) -> ModelRef {
        ModelRef {
            provider_id: self.provider_id.clone(),
            model: self.model.clone(),
        }
    }
}

/// Deserialize-only legacy preset, retained solely for Config::load migration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AiPresetConfig {
    pub id: String,
    pub label: String,
    pub provider_id: String,
    pub model: String,
    pub temperature: Option<f64>,
    pub reasoning_effort: Option<String>,
    pub voice: Option<String>,
    pub lang_voices: HashMap<String, String>,
    pub kind: String,
}

/// Normalizes a base URL for provider-equality comparisons during legacy
/// migration (trim, then strip trailing `/`s). Mirrors the web contract's
/// `normalizeBaseUrl` (`protocol/docs/data-contracts/reference/llmConfig.ts`).
fn normalize_base_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

/// Finds an unused provider id starting from `base`: `base` itself if free,
/// else `base-2`, `base-3`, ... Used by legacy migration so it never
/// clobbers an existing provider that happens to already use the id it
/// wants for the newly-migrated one.
fn unique_provider_id(providers: &[AiProviderConfig], base: &str) -> String {
    if providers.iter().all(|p| p.id != base) {
        return base.to_string();
    }
    let mut n = 2;
    loop {
        let candidate = format!("{base}-{n}");
        if providers.iter().all(|p| p.id != candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// Connection and model resolved without modifying the stored reference.
#[derive(Debug, Clone)]
pub struct ResolvedModel {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub reasoning_effort: Option<String>,
    pub voice: Option<String>,
    pub lang_voices: HashMap<String, String>,
}

/// Exact resolution for sharing: never borrow another provider or model.
pub fn resolve_ref_exact(ai: &AiConfig, reference: &ModelRef) -> Option<ResolvedModel> {
    let provider = ai
        .providers
        .iter()
        .find(|p| p.id == reference.provider_id && p.enabled)?;
    if reference.model.trim().is_empty() {
        return None;
    }
    Some(ResolvedModel {
        base_url: provider.base_url.clone(),
        api_key: provider.api_key.clone(),
        model: reference.model.clone(),
        reasoning_effort: None,
        voice: None,
        lang_voices: HashMap::new(),
    })
}

/// Tasks may fall back to the configured default when their provider is disabled.
/// Missing references/providers are errors; no first-provider/model guessing.
pub fn effective_ref<'a>(
    ai: &'a AiConfig,
    reference: Option<&'a ModelRef>,
) -> Option<&'a ModelRef> {
    let reference = reference.or(ai.default_ref.as_ref())?;
    let provider = ai
        .providers
        .iter()
        .find(|p| p.id == reference.provider_id)?;
    if !provider.enabled {
        let default = ai.default_ref.as_ref()?;
        resolve_ref_exact(ai, default)?;
        return Some(default);
    }
    Some(reference)
}

pub fn resolve_ref(ai: &AiConfig, reference: Option<&ModelRef>) -> Option<ResolvedModel> {
    let reference = effective_ref(ai, reference)?;
    resolve_ref_exact(ai, reference)
}

pub fn resolve_voice(ai: &AiConfig, voice: Option<&VoiceConfig>) -> Option<ResolvedModel> {
    let voice = voice?;
    let mut resolved = resolve_ref(ai, Some(&voice.model_ref()))?;
    resolved.voice = voice.voice.clone();
    resolved.lang_voices = voice.lang_voices.clone();
    Some(resolved)
}

/// The project's own web apps, allowed to call the local API out of the box.
pub const DEFAULT_API_ALLOWED_ORIGINS: [&str; 2] =
    ["https://tik-choco.github.io", "https://app.tik-choco.com"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AiConfig {
    pub default_ref: Option<ModelRef>,
    pub default_reasoning_effort: Option<String>,
    pub tts: Option<VoiceConfig>,
    pub stt: Option<ModelRef>,
    pub providers: Vec<AiProviderConfig>,
    pub api_listen: String,
    /// Web and browser extension origins allowed to call the local
    /// API cross-origin (CORS). Empty: only native clients and same-origin.
    /// Defaults to [`DEFAULT_API_ALLOWED_ORIGINS`].
    pub api_allowed_origins: Vec<String>,
    pub request_timeout_secs: u64,
    pub trusted_providers: Vec<String>,
    // Deserialize-only fields, consumed by Config::load's migration.
    #[serde(skip_serializing)]
    pub room_id: Option<String>,
    #[serde(skip_serializing)]
    pub upstream_url: Option<String>,
    #[serde(skip_serializing)]
    pub upstream_api_key: Option<String>,
    #[serde(skip_serializing)]
    pub default_model: Option<String>,
    #[serde(skip_serializing)]
    pub temperature: Option<f64>,
    #[serde(skip_serializing)]
    pub advertised_models: Vec<String>,
    #[serde(skip_serializing)]
    pub default_preset_id: String,
    #[serde(skip_serializing)]
    pub tts_preset_id: String,
    #[serde(skip_serializing)]
    pub stt_preset_id: String,
    #[serde(skip_serializing)]
    pub presets: Vec<AiPresetConfig>,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            default_ref: None,
            default_reasoning_effort: None,
            tts: None,
            stt: None,
            providers: Vec::new(),
            api_listen: "127.0.0.1:6478".into(),
            api_allowed_origins: DEFAULT_API_ALLOWED_ORIGINS.map(String::from).to_vec(),
            request_timeout_secs: 120,
            trusted_providers: Vec::new(),
            room_id: None,
            upstream_url: None,
            upstream_api_key: None,
            default_model: None,
            temperature: None,
            advertised_models: Vec::new(),
            default_preset_id: String::new(),
            tts_preset_id: String::new(),
            stt_preset_id: String::new(),
            presets: Vec::new(),
        }
    }
}

pub fn valid_reasoning_effort(value: &str) -> bool {
    matches!(
        value,
        "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
    )
}

/// The serialized form browsers send in `Origin`, or `None` for an invalid
/// origin. HTTP(S) origins are lower-cased, with default ports dropped and
/// a single trailing `/` tolerated so a copied site URL works. Browser
/// extension origins must already be in their exact serialized form.
pub fn normalize_origin(value: &str) -> Option<String> {
    if let Some(id) = value.strip_prefix("chrome-extension://") {
        return (id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b)))
            .then(|| value.to_owned());
    }
    if let Some(id) = value.strip_prefix("moz-extension://") {
        let uuid = uuid::Uuid::parse_str(id).ok()?;
        return (uuid.hyphenated().to_string() == id).then(|| value.to_owned());
    }

    let value = value.trim();
    let value = value.strip_suffix('/').unwrap_or(value);
    let (scheme, authority) = value.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    if authority.is_empty()
        || !authority
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-.:[]".contains(&b))
    {
        return None;
    }
    let authority = authority.to_ascii_lowercase();
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (addr, after) = rest.split_once(']')?;
        if addr.is_empty() || addr.contains('[') {
            return None;
        }
        let port = match after {
            "" => None,
            p => Some(p.strip_prefix(':')?),
        };
        (format!("[{addr}]"), port)
    } else {
        let (host, port) = match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority.as_str(), None),
        };
        if host.is_empty() || host.contains(['[', ']']) {
            return None;
        }
        (host.to_string(), port)
    };
    let port = match port {
        None => None,
        Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            Some(p.parse::<u16>().ok()?).filter(|&p| p != default_port)
        }
        Some(_) => return None,
    };
    Some(match port {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

pub fn valid_tts_speed(value: f64) -> bool {
    value.is_finite() && (0.25..=4.0).contains(&value)
}

impl AiConfig {
    fn validate(&self) -> Result<()> {
        if self
            .default_reasoning_effort
            .as_deref()
            .is_some_and(|v| !valid_reasoning_effort(v))
        {
            anyhow::bail!(
                "ai.default_reasoning_effort must be none, minimal, low, medium, high, xhigh or max (null clears it)"
            );
        }
        if self
            .tts
            .as_ref()
            .and_then(|v| v.speed)
            .is_some_and(|v| !valid_tts_speed(v))
        {
            anyhow::bail!(
                "ai.tts.speed must be a finite number between 0.25 and 4.0 (null clears it)"
            );
        }
        if let Some(bad) = self
            .api_allowed_origins
            .iter()
            .find(|v| normalize_origin(v).is_none())
        {
            anyhow::bail!(
                "ai.api_allowed_origins: {bad:?} is not an origin; use http(s)://host[:port], chrome-extension://<extension-id> or moz-extension://<canonical-uuid> (no path, no wildcard)"
            );
        }
        for provider in &self.providers {
            anyhow::ensure!(
                provider.model_info.len() <= MAX_PROVIDER_MODEL_INFO,
                "ai.providers[].model_info: expected at most {MAX_PROVIDER_MODEL_INFO} entries"
            );
            for (model, info) in &provider.model_info {
                anyhow::ensure!(
                    valid_model_info_key(model),
                    "ai.providers[].model_info: model id must be 1..512 bytes"
                );
                anyhow::ensure!(
                    info.kind.as_deref().is_none_or(valid_model_kind),
                    "ai.providers[].model_info: kind must match ^[a-z0-9_]{{1,32}}$"
                );
            }
        }
        Ok(())
    }

    fn discard_invalid_options(&mut self) {
        if self
            .default_reasoning_effort
            .as_deref()
            .is_some_and(|v| !valid_reasoning_effort(v))
        {
            tracing::warn!("ai: ignoring invalid ai.default_reasoning_effort");
            self.default_reasoning_effort = None;
        }
        if let Some(tts) = &mut self.tts
            && tts.speed.is_some_and(|v| !valid_tts_speed(v))
        {
            tracing::warn!("ai: ignoring invalid ai.tts.speed");
            tts.speed = None;
        }
        self.api_allowed_origins.retain(|v| {
            let ok = normalize_origin(v).is_some();
            if !ok {
                tracing::warn!("ai: ignoring invalid ai.api_allowed_origins entry {v:?}");
            }
            ok
        });
        for provider in &mut self.providers {
            let mut kept = 0;
            provider.model_info.retain(|model, info| {
                let ok = valid_model_info_key(model)
                    && info.kind.as_deref().is_none_or(valid_model_kind)
                    && kept < MAX_PROVIDER_MODEL_INFO;
                if ok {
                    kept += 1;
                } else {
                    tracing::warn!("ai: ignoring invalid ai.providers[].model_info entry");
                }
                ok
            });
        }
    }
}

/// Personal Linux VMs (`crate::vm`): QEMU guests run on this node and reached
/// over SSH, locally or through the tunnel (stage 1 of
/// `docs/vmhost-feasibility.md`). The `max_*` fields are the host owner's
/// limits across all VMs on this node.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VmConfig {
    /// Room used by VM replication groups.
    #[serde(deserialize_with = "deserialize_vm_room")]
    pub room: String,
    /// Start VMs marked `autostart` when the daemon starts.
    pub enabled: bool,
    /// Path to `qemu-system-x86_64` (or the directory holding it). Empty =
    /// search PATH and the platform's usual install locations.
    pub qemu: String,
    /// `auto`, `kvm`, `whpx`, `hvf` or `tcg`.
    pub accel: String,
    /// `auto` (passt when available, else user-mode NAT), `passt`, `slirp`,
    /// or `isolated` (no guest egress at all).
    pub network: String,
    /// Base cloud image; verified against `image_sha256`, or against the
    /// `SHA256SUMS` file next to it when the pin is empty.
    pub image_url: String,
    pub image_sha256: String,
    pub default_memory_mb: u32,
    pub default_cpus: u32,
    pub default_disk_gb: u32,
    pub max_vms: u32,
    pub max_memory_mb: u32,
    pub max_cpus: u32,
    pub max_disk_gb: u32,
    /// Linux: let guests started from now on outlive the daemon when it
    /// restarts or crashes. The next daemon takes them over.
    pub keep_on_restart: bool,
    /// First loopback port tried for guest SSH forwards.
    pub ssh_port_base: u16,
    /// Maximum number of checkpoints retained per VM (1 through 16).
    #[serde(deserialize_with = "deserialize_checkpoint_keep")]
    pub checkpoint_keep: usize,
}

fn deserialize_vm_room<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<String, D::Error> {
    let room = String::deserialize(d)?;
    if !room.is_empty() && !crate::escrow::valid_room(&room) {
        return Err(serde::de::Error::custom("invalid VM room"));
    }
    Ok(room)
}

fn deserialize_checkpoint_keep<'de, D>(deserializer: D) -> std::result::Result<usize, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let keep = usize::deserialize(deserializer)?;
    if !(1..=16).contains(&keep) {
        return Err(serde::de::Error::custom(
            "checkpoint_keep must be between 1 and 16",
        ));
    }
    Ok(keep)
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            room: String::new(),
            enabled: true,
            qemu: String::new(),
            accel: "auto".into(),
            network: "auto".into(),
            image_url:
                "https://cloud-images.ubuntu.com/noble/current/noble-server-cloudimg-amd64.img"
                    .into(),
            image_sha256: String::new(),
            default_memory_mb: 2048,
            default_cpus: 2,
            default_disk_gb: 20,
            max_vms: 4,
            max_memory_mb: 8192,
            max_cpus: 4,
            max_disk_gb: 200,
            keep_on_restart: false,
            ssh_port_base: 22200,
            checkpoint_keep: 3,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SchedulerConfig {
    /// Master switch for the background tick loop that fires due jobs.
    /// Manual `sched.*` commands (including "run now") work regardless --
    /// this only gates the automatic scheduling.
    pub enabled: bool,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Bot pipeline engine: source -> transform(s) -> sink(s) automation runs
/// (see `crate::bot` and `tc-docs/drafts/bot-pipeline-v1.md`). Mirrors
/// `[scheduler]`'s shape -- a master switch plus a list of user-defined
/// entries. Both the switch and pipelines are read live on every tick.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BotConfig {
    /// Master switch for the background tick loop that fires due pipelines.
    /// Manual `bot.run` still works regardless -- only the automatic
    /// scheduling is gated. Changes apply on the next tick, like
    /// `SchedulerConfig::enabled`, and do not cancel an in-flight run.
    pub enabled: bool,
    pub pipelines: Vec<PipelineConfig>,
}

impl Default for BotConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            pipelines: Vec::new(),
        }
    }
}

/// One bot pipeline definition. Field order matters for the `toml` crate's
/// serializer: scalars (`id`/`enabled`/`schedule`) must precede table-typed
/// fields (`source`, then the array-of-tables `transforms`/`sinks`) or
/// `toml::to_string_pretty` errors ("values must be emitted before
/// tables").
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineConfig {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Schedule expression, same grammar as `[[sched]]` jobs -- parsed by
    /// `crate::scheduler::schedule::parse`.
    pub schedule: String,
    pub source: SourceConfig,
    #[serde(default)]
    pub transforms: Vec<TransformConfig>,
    #[serde(default)]
    pub sinks: Vec<SinkConfig>,
}

fn default_true() -> bool {
    true
}

/// Where a pipeline reads new content from. An internally-tagged enum
/// (`kind` field) -- verified to round-trip through the `toml` crate the
/// same as a hand-written flat struct would (see `config::tests::
/// bot_pipeline_config_round_trips_through_toml`), so this keeps the config
/// schema self-documenting without a `kind: String` + a pile of
/// all-optional fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum SourceConfig {
    /// Subscribes to a `tc-news`-compatible signed article room (see
    /// `crate::bot::source`). `rooms` defaults to the well-known
    /// `tc-global-articles` room when empty.
    GlobalArticles {
        #[serde(default)]
        rooms: Vec<String>,
        /// `NewsArticle.lang` allowlist; empty means every language.
        #[serde(default)]
        langs: Vec<String>,
        /// Author allowlist: signer DIDs (`did:key:...`) and/or node ids
        /// (16 hex chars = first 8 bytes of `sha256(did)`, or `k1` and 32
        /// lowercase hex chars derived from the key). Matched only
        /// against the wire's *signature-verified* `fromId`. Empty means
        /// every author is accepted (the historical behaviour).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        trusted_authors: Vec<String>,
    },
    /// Subscribes to a tc-chat room's signed `tc-chat:post` text posts (see
    /// `crate::bot::source`). Posts published by this bot's own DID are
    /// skipped, so a pipeline can read from and write to the same room
    /// without feeding on itself.
    ChatRoom {
        #[serde(default)]
        room: String,
        /// Same semantics as `GlobalArticles::trusted_authors`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        trusted_authors: Vec<String>,
    },
}

/// One step of a pipeline's transform chain, applied in list order.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum TransformConfig {
    Summarize {
        #[serde(default)]
        model: Option<ModelRef>,
        /// Instructions for the model. `None`/blank keeps the built-in prompt
        /// (a Japanese read-aloud script), which older configs rely on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        #[serde(default)]
        reasoning_effort: Option<String>,
        #[serde(default, skip_serializing)]
        preset_id: String,
    },
    Tts {
        #[serde(default)]
        model: Option<ModelRef>,
        #[serde(default)]
        voice: Option<String>,
        #[serde(default, skip_serializing)]
        preset_id: String,
        #[serde(default)]
        format: Option<String>,
        #[serde(default)]
        speed: Option<f64>,
    },
    Translate {
        #[serde(default)]
        model: Option<ModelRef>,
        #[serde(default)]
        reasoning_effort: Option<String>,
        #[serde(default, skip_serializing)]
        preset_id: String,
        #[serde(default)]
        target_lang: String,
    },
}

/// One delivery target for a pipeline's output, run independently of the
/// others -- a sink failure never blocks its siblings (see `crate::bot`'s
/// module doc for the fatal-vs-non-fatal error split).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum SinkConfig {
    /// Publishes a `tc-chat:post` (text, then media) into a tc-chat room.
    ChatPost {
        #[serde(default)]
        room: String,
    },
    /// `POST`s a signed JSON delivery notice to an arbitrary HTTP endpoint.
    ///
    /// By default (`body_template` unset/blank) the body is the legacy
    /// `tc-bot:delivery` envelope, signed via `crate::wiresign::sign_wire`
    /// (unless `sign` is `false`) -- see `WIRE_WEBHOOK_DELIVERY_WIRE` in
    /// `src/wiresign.rs`, which pins that default payload's exact bytes when
    /// every field below is left at its default. When `body_template` is set
    /// it is rendered (`{{var}}` substitution -- see
    /// `bot::sink::render_webhook_template`) and sent raw instead; templated
    /// bodies are never wiresigned, and `include_audio`/`max_audio_bytes`
    /// (which only inline base64 audio into the *default* body's
    /// `item.audio.b64`) are ignored in that mode.
    Webhook {
        #[serde(default)]
        url: String,
        #[serde(default)]
        include_audio: bool,
        #[serde(default)]
        max_audio_bytes: Option<u64>,
        /// HTTP method: `"POST"` (default)|`"PUT"`|`"PATCH"`, case-insensitive.
        /// Anything else is treated as `POST` with a validation warning.
        #[serde(default)]
        method: Option<String>,
        /// Raw body template (`{{var}}` substitution); `None`/blank means
        /// "use the legacy default signed JSON body" -- see the variant doc.
        #[serde(default)]
        body_template: Option<String>,
        /// Whether the default body is wiresigned (`X-Mistl-Signature`).
        /// Only meaningful when `body_template` is unset -- templated bodies
        /// are never signed regardless of this flag.
        #[serde(default = "default_true")]
        sign: bool,
        /// When `true`, the default body's `item` gains a `"body"` field
        /// (`article.body`). Ignored in template mode (use `{{body}}`
        /// there instead).
        #[serde(default)]
        include_body: bool,
        /// Custom headers, applied after the default headers so a custom
        /// `Content-Type` overrides `application/json`. Must be last: the
        /// `toml` serializer requires scalar fields before array-of-tables
        /// fields within a variant.
        #[serde(default)]
        headers: Vec<WebhookHeader>,
    },
    /// Publishes the item as a signed `tc-news:article` wire (body stored by
    /// CID) into a global-articles-compatible room -- the producing mirror
    /// of `SourceConfig::GlobalArticles`, letting a pipeline feed tc-news
    /// readers (e.g. translate-and-republish, chat digest -> news).
    ArticlePublish {
        #[serde(default)]
        room: String,
    },
}

/// A single custom HTTP header for `SinkConfig::Webhook`. Applied after the
/// sink's default headers, so a custom `Content-Type` (or any other) wins.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookHeader {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub value: String,
}

/// P2P WebRTC tunnel: TCP/UDP port forwarding and stdio bridging over a
/// mistlib room, ported from the standalone `p2p` tool (see `crate::tunnel`).
/// Mirrors `[scheduler]`/`[bot]`'s "master switch plus the rest is read live
/// on demand" shape: `enabled` only gates whether the daemon auto-joins at
/// startup (`crate::tunnel::spawn_background`) -- `mistl tunnel start` (and
/// every other `tunnel.*` command) works regardless, exactly like manual
/// `sched.*`/`bot.run` calls work regardless of their own `enabled` flags.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TunnelConfig {
    /// Master switch: when `true`, `crate::tunnel::spawn_background` joins
    /// the primary and additional rooms at daemon
    /// startup and restores any forwards saved under
    /// `<data_dir>/tunnel/forwards.json`. `false` (the default) means
    /// nothing auto-joins. `tunnel.start` (`mistl tunnel start`, the
    /// dashboard's connect) sets it and `tunnel.stop` clears it, so a restart
    /// resumes the last explicitly chosen state.
    pub enabled: bool,
    /// Primary tunnel room. Blank (the default) means
    /// "generate one on first start (`mistl tunnel start`/`tunnel room`) and
    /// persist it here" -- see `crate::tunnel`'s `tunnel.room.set` handler.
    pub room_id: String,
    /// Additional tunnel rooms, in join order. Ignore blanks, duplicates
    /// and the primary room. At most eight rooms including the primary.
    pub rooms: Vec<String>,
    /// Auto-approve every inbound connection authorization request (the
    /// per-connection "a peer wants to reach target X through this node"
    /// prompt raised by an active `serve` forward -- see `crate::tunnel::auth`).
    /// `false` (the default) means an unknown peer is denied unless
    /// `allow_peers` names it or a prior trust decision already allows it.
    pub auto_accept: bool,
    /// Peer node ids auto-approved for connection authorization regardless
    /// of `auto_accept` -- mirrors the upstream `p2p serve --allow-peer` flag.
    pub allow_peers: Vec<String>,
    /// Whether this node accepts an incoming stdio-bridge session (remote
    /// command execution over the tunnel) at all. Defaults to **false**:
    /// unlike TCP/UDP forwarding (which only ever reaches addresses this
    /// node's own forward config explicitly names), a stdio session runs an
    /// arbitrary local command (`stdio_command`) on a remote peer's behalf,
    /// so it stays opt-in. Even when enabled, stdio ignores `auto_accept`:
    /// only an explicit trust decision or `allow_peers` admits the peer.
    pub stdio_enabled: bool,
    /// Command (argv; first element is the executable) run for an accepted
    /// stdio session. Empty by default; meaningless while `stdio_enabled` is
    /// `false`.
    pub stdio_command: Vec<String>,
}

impl TunnelConfig {
    pub const MAX_ROOMS: usize = 8;

    // Both TOML loading and config.set deserialize the full section.
    fn deserialize_normalized<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let mut cfg = Self::deserialize(de)?;
        cfg.room_id = cfg.room_id.trim().to_owned();
        let mut seen = std::collections::HashSet::new();
        cfg.rooms = cfg
            .rooms
            .into_iter()
            .map(|room| room.trim().to_owned())
            .filter(|room| !room.is_empty() && room != &cfg.room_id && seen.insert(room.clone()))
            .take(Self::MAX_ROOMS - 1)
            .collect();
        Ok(cfg)
    }

    pub fn saved_rooms(&self) -> Vec<String> {
        std::iter::once(&self.room_id)
            .chain(&self.rooms)
            .filter(|room| !room.is_empty())
            .cloned()
            .collect()
    }
}

impl Default for TunnelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            room_id: String::new(),
            rooms: Vec::new(),
            auto_accept: false,
            allow_peers: Vec::new(),
            stdio_enabled: false,
            stdio_command: Vec::new(),
        }
    }
}

/// Nostr relay (NIP-01 over WebSocket, plain `ws://` by default) hosted by the
/// daemon, optionally clustered with other mistl nodes in `rooms`
/// (see `crate::nostr`). Everything is read when the relay starts, so
/// changes apply on the next `nostr.start`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NostrConfig {
    /// Start the relay at daemon startup. `nostr.start` sets it and
    /// `nostr.stop` clears it, so a restart resumes the last chosen state.
    pub enabled: bool,
    /// `host:port` the relay listens on. Loopback by default; use
    /// `0.0.0.0:<port>` to accept clients from other machines.
    pub listen: String,
    /// Serve `wss://` (TLS). Off by default: the relay listens on loopback,
    /// where plain `ws://` is what local clients expect; turn it on (or put
    /// a TLS-terminating reverse proxy in front) when listening publicly.
    pub tls: bool,
    /// PEM certificate chain / private key. Both empty means a self-signed
    /// certificate generated under `<data_dir>/nostr/tls/` (fine for local
    /// clients that pin or accept it; public clients need a real one).
    pub cert_path: String,
    pub key_path: String,
    /// Extra DNS names / IPs for the self-signed certificate's SANs
    /// (`localhost`, `127.0.0.1` and `::1` are always included).
    pub tls_hosts: Vec<String>,
    /// mistl rooms whose nostr relays form a cluster with this one. Each
    /// room elects a Raft leader; events reach the leader and the leader
    /// re-distributes them to every relay in the room, so all converge.
    /// New configurations name the open common room, joined only after
    /// `nostr.start` is told to. Empty, or missing from a saved `[nostr]`
    /// section (which may already be enabled), means a standalone relay.
    #[serde(default)]
    pub rooms: Vec<String>,
    /// Route signaling and discovery directly when every room peer supports it.
    pub origin_routing: bool,
    /// Find the connections a new event concerns through a subscription index
    /// instead of offering every event to every connection. Experimental: it
    /// uses more memory per subscription, see `docs/nostr-live-delivery.md`.
    pub live_index: bool,
    /// External (non-mistl) relays, `ws://` or `wss://` URLs. Only the
    /// cluster leader connects to them (a standalone relay always does);
    /// the other nodes get those events through the cluster.
    pub upstreams: Vec<String>,
    /// NIP-01 filters (JSON objects as text) the gateway subscribes with on
    /// every upstream. Empty means publish-only: nothing is pulled in.
    pub upstream_filters: Vec<String>,
    /// Publish events accepted by this cluster to the upstreams.
    pub upstream_publish: bool,
    /// Bridge mistlib signaling for the cluster: the gateway connects to
    /// `bridge_relays`, subscribes with exactly what the cluster's clients
    /// subscribe to in `mirror_kinds`, and publishes only those kinds.
    /// mistlib's `nostr_auto` signaling prefers a loopback relay, so without
    /// the bridge, nodes behind a local relay would not find peers on other
    /// machines. Connections open only while there is such interest.
    pub signaling_bridge: bool,
    /// Relays the signaling bridge uses. Empty means mistlib's default relay
    /// list (fetched, loopback relays excluded).
    pub bridge_relays: Vec<String>,
    /// Event kinds mirrored through the bridge (mistlib's signaling
    /// discovery and message kinds by default).
    pub mirror_kinds: Vec<u32>,
    /// Hex pubkeys allowed to publish (from clients and from the mesh).
    /// Empty means anyone may publish.
    pub write_pubkeys: Vec<String>,
    /// NIP-11 relay information document fields.
    pub name: String,
    pub description: String,
    pub contact: String,
    /// Stored events kept; the oldest are evicted beyond this.
    pub max_events: usize,
    /// Largest accepted client message / event JSON, in bytes.
    pub max_event_bytes: usize,
    pub max_connections: usize,
    /// Open subscriptions per connection.
    pub max_subscriptions: usize,
    /// Filters per REQ / COUNT.
    pub max_filters: usize,
    /// Cap on events returned for one REQ before EOSE.
    pub max_limit: usize,
    /// How far back (days) a peer sync asks for when a mesh peer connects.
    pub sync_days: u64,
}

impl Default for NostrConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: "127.0.0.1:7447".to_string(),
            tls: false,
            cert_path: String::new(),
            key_path: String::new(),
            tls_hosts: Vec::new(),
            rooms: vec![crate::nostr::COMMON_ROOM.to_string()],
            origin_routing: true,
            live_index: false,
            upstreams: Vec::new(),
            upstream_filters: Vec::new(),
            upstream_publish: true,
            signaling_bridge: true,
            bridge_relays: Vec::new(),
            mirror_kinds: vec![25049, 25050],
            write_pubkeys: Vec::new(),
            name: "mistl relay".to_string(),
            description: "Nostr relay hosted by a mistl node".to_string(),
            contact: String::new(),
            max_events: 50_000,
            max_event_bytes: 64 * 1024,
            max_connections: 256,
            max_subscriptions: 32,
            max_filters: 16,
            max_limit: 500,
            sync_days: 7,
        }
    }
}

/// Per-user data directory (daemon state, keys, blocks, relay wirelogs).
pub fn data_dir() -> Result<PathBuf> {
    crate::runtime::dirs(false)
}

/// Per-user config directory.
pub fn config_dir() -> Result<PathBuf> {
    crate::runtime::dirs(true)
}

pub fn config_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.toml"))
}

/// `set_by_path("ai.providers", ...)` support: `config.show` masks every
/// non-empty provider `api_key` to `"***"` before handing the config to a
/// client, so a client that reads-then-writes the whole `ai.providers`
/// array back unmodified would otherwise clobber real keys with the
/// literal string `"***"`. Substitutes each masked entry's `api_key` with
/// the current config's real value for the provider sharing that `id`.
/// Errors if a masked entry's `id` doesn't match any currently configured
/// provider -- there would be nothing to substitute from.
fn substitute_masked_provider_keys(
    config: &Config,
    mut value: serde_json::Value,
) -> Result<serde_json::Value> {
    let Some(entries) = value.as_array_mut() else {
        return Ok(value);
    };
    for entry in entries.iter_mut() {
        let masked = entry.get("api_key").and_then(serde_json::Value::as_str) == Some("***");
        if !masked {
            continue;
        }
        let id = entry
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let real = config
            .ai
            .providers
            .iter()
            .find(|p| p.id == id)
            .with_context(|| {
                format!("ai.providers: masked api_key for unknown provider id {id:?}")
            })?;
        // Only restore while the destination is unchanged: a masked key
        // paired with a new base_url would ship the real key to that host.
        let submitted_url = entry
            .get("base_url")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(&real.base_url);
        if url_origin(submitted_url) != url_origin(&real.base_url) {
            anyhow::bail!(
                "ai.providers: provider {id:?} base_url changed to a different host; re-enter its api_key instead of reusing the masked \"***\""
            );
        }
        entry["api_key"] = serde_json::Value::String(real.api_key.clone());
    }
    Ok(value)
}

const MASK: &str = "***";

/// Masks configured TURN credentials for `config.show` and `config.get`.
pub fn mask_turn_credentials(value: &mut serde_json::Value) {
    if let Some(servers) = value["network"]["ice_servers"].as_array_mut() {
        for server in servers {
            if matches!(server["credential"].as_str(), Some(c) if !c.is_empty()) {
                server["credential"] = serde_json::Value::String(MASK.into());
            }
        }
    }
}

/// `scheme://host:port` of a URL, lowercased, with userinfo/path/query
/// dropped. A masked secret may only be restored when this is unchanged --
/// otherwise a client (or an attacker driving `config.set`) could re-point a
/// destination and have the daemon attach the stored credential to it.
fn url_origin(url: &str) -> String {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    format!(
        "{}://{}",
        scheme.to_ascii_lowercase(),
        host.to_ascii_lowercase()
    )
}

/// Masks a webhook URL for `config.show`: userinfo becomes `***@`, path
/// segments of at least 16 characters become `***`, and a query or fragment
/// becomes `?***`. A URL with nothing to mask is returned unchanged, so the
/// mask is deterministic and [`substitute_masked_webhook_secrets`] can
/// recognise a round-tripped one.
pub fn mask_webhook_url(url: &str) -> String {
    let (scheme, rest) = match url.split_once("://") {
        Some((scheme, rest)) => (format!("{scheme}://"), rest),
        None => (String::new(), url),
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let (userinfo, host) = match authority.rsplit_once('@') {
        Some((_, host)) => (true, host),
        None => (false, authority),
    };
    let (path, query) = match tail.find(['?', '#']) {
        Some(i) => (&tail[..i], true),
        None => (tail, false),
    };
    let path = path
        .split('/')
        .map(|segment| {
            if segment.chars().count() >= 16 {
                MASK
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/");
    format!(
        "{scheme}{}{host}{path}{}",
        if userinfo { "***@" } else { "" },
        if query { "?***" } else { "" }
    )
}

/// `config.show` support: masks secrets inside `bot.pipelines[].sinks[]`
/// webhook sinks -- every non-empty header value becomes `"***"` and the
/// URL's userinfo, long path segments, query and fragment are hidden (see
/// [`mask_webhook_url`]). Empty header values stay as-is so a client can tell
/// "set" from "not set".
pub fn mask_bot_webhook_secrets(value: &mut serde_json::Value) {
    let Some(pipelines) = value["bot"]["pipelines"].as_array_mut() else {
        return;
    };
    for pipeline in pipelines {
        let Some(sinks) = pipeline["sinks"].as_array_mut() else {
            continue;
        };
        for sink in sinks {
            if sink["kind"] != "webhook" {
                continue;
            }
            if let Some(url) = sink["url"].as_str() {
                sink["url"] = serde_json::Value::String(mask_webhook_url(url));
            }
            if let Some(headers) = sink["headers"].as_array_mut() {
                for header in headers {
                    if matches!(header["value"].as_str(), Some(v) if !v.is_empty()) {
                        header["value"] = serde_json::Value::String(MASK.into());
                    }
                }
            }
        }
    }
}

/// `set_by_path("bot.pipelines", ...)` support, mirroring
/// [`substitute_masked_provider_keys`]: a webhook sink whose `url` equals the
/// masked form of the current sink's URL (same pipeline id, same sink
/// index) gets the real URL back, and a header value of `"***"` gets the
/// real value of the same-named header of that sink. URL masks include
/// userinfo, path segments and query placeholders. A mask with nothing to
/// substitute from is an error -- the placeholder is never stored.
fn substitute_masked_webhook_secrets(
    config: &Config,
    mut value: serde_json::Value,
) -> Result<serde_json::Value> {
    let Some(pipelines) = value.as_array_mut() else {
        return Ok(value);
    };
    for pipeline in pipelines.iter_mut() {
        let pid = pipeline
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let current = config.bot.pipelines.iter().find(|p| p.id == pid);
        let Some(sinks) = pipeline.get_mut("sinks").and_then(|s| s.as_array_mut()) else {
            continue;
        };
        for (index, sink) in sinks.iter_mut().enumerate() {
            if sink.get("kind").and_then(serde_json::Value::as_str) != Some("webhook") {
                continue;
            }
            let current_sink = current.and_then(|p| match p.sinks.get(index) {
                Some(SinkConfig::Webhook { url, headers, .. }) => Some((url, headers)),
                _ => None,
            });
            if let Some(submitted) = sink.get("url").and_then(serde_json::Value::as_str) {
                let rest = submitted
                    .split_once("://")
                    .map_or(submitted, |(_, rest)| rest);
                let path_start = rest.find(['/', '?', '#']).unwrap_or(rest.len());
                let path = rest[path_start..]
                    .split(['?', '#'])
                    .next()
                    .unwrap_or_default();
                let masked_path = path.split('/').any(|segment| segment == MASK);
                match current_sink {
                    Some((real, _)) if submitted == mask_webhook_url(real) => {
                        sink["url"] = serde_json::Value::String(real.clone());
                    }
                    _ if submitted.contains("?***")
                        || submitted.contains("***@")
                        || masked_path =>
                    {
                        anyhow::bail!(
                            "bot.pipelines: masked webhook url for pipeline {pid:?} sink {index} has nothing to restore it from (re-enter the real url)"
                        );
                    }
                    _ => {}
                }
            }
            // The (possibly just-restored) submitted URL must still point at
            // the same origin as the stored one before any header secret is
            // restored, or a masked `Authorization` would follow a changed
            // URL to a new host.
            let same_origin = match (
                sink.get("url").and_then(serde_json::Value::as_str),
                current_sink,
            ) {
                (Some(submitted), Some((real, _))) => url_origin(submitted) == url_origin(real),
                (None, Some(_)) => true,
                _ => false,
            };
            let Some(headers) = sink.get_mut("headers").and_then(|h| h.as_array_mut()) else {
                continue;
            };
            for header in headers.iter_mut() {
                if header.get("value").and_then(serde_json::Value::as_str) != Some(MASK) {
                    continue;
                }
                if !same_origin {
                    anyhow::bail!(
                        "bot.pipelines: webhook url for pipeline {pid:?} sink {index} changed to a different host; re-enter its masked header values instead of reusing \"***\""
                    );
                }
                let name = header
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let real = current_sink
                    .and_then(|(_, hs)| hs.iter().find(|h| h.name == name))
                    .with_context(|| {
                        format!(
                            "bot.pipelines: masked header {name:?} for pipeline {pid:?} sink {index} has nothing to restore it from"
                        )
                    })?;
                header["value"] = serde_json::Value::String(real.value.clone());
            }
        }
    }
    Ok(value)
}

/// Set one config field addressed as `section.field` (e.g.
/// "ai.default_ref"), returning the updated config. Values round-trip
/// through serde so types are validated against the real Config shape;
/// `null` clears optional fields.
pub fn set_by_path(config: &Config, path: &str, value: serde_json::Value) -> Result<Config> {
    // Only this nested setting is writable; whole-section writes remain forbidden.
    if path == "ai.tts.speed" {
        if !value.is_null() && !value.as_f64().is_some_and(valid_tts_speed) {
            anyhow::bail!(
                "ai.tts.speed must be a finite number between 0.25 and 4.0 (null clears it)"
            );
        }
        let mut updated = config.clone();
        let voice = updated
            .ai
            .tts
            .as_mut()
            .context("configure ai.tts before setting ai.tts.speed")?;
        voice.speed = value.as_f64();
        updated.ai.validate()?;
        updated.network.validate()?;
        return Ok(updated);
    }
    // `ai.providers` gets special handling for masked api_keys before the
    // generic "***" rejection below -- see `substitute_masked_provider_keys`.
    let value = if path == "ai.providers" {
        substitute_masked_provider_keys(config, value)?
    } else if path == "bot.pipelines" {
        substitute_masked_webhook_secrets(config, value)?
    } else {
        value
    };
    if value == serde_json::Value::String("***".into()) {
        anyhow::bail!("refusing to store the masked placeholder \"***\" (re-enter the real value)");
    }
    if path == "network.ice_servers"
        && value.as_array().is_some_and(|servers| {
            servers
                .iter()
                .any(|server| server["credential"].as_str() == Some(MASK))
        })
    {
        anyhow::bail!("network.ice_servers: re-enter the real TURN credential instead of \"***\"");
    }
    // Legacy alias: `storage.room_id` used to be the field name (a single
    // `Option<String>`). Rewrite both the path and the value shape so
    // `mistl config set storage.room_id foo` keeps working against the new
    // `storage.room_ids: Vec<String>` field -- a non-empty string becomes a
    // one-element array, null/empty becomes an empty array.
    let (path, value) = if path == "storage.room_id" {
        let rooms = match value.as_str() {
            Some(s) if !s.trim().is_empty() => serde_json::json!([s]),
            _ => serde_json::json!([]),
        };
        ("storage.room_ids", rooms)
    } else if path == "stream.relay_room" || path == "stream.share_room" {
        // Legacy alias: `stream.relay_room`/`stream.share_room` used to be
        // two separate fields, unified into `stream.room` since a relay and
        // a share pointed at different rooms would never see each other.
        // Same value shape (`Option<String>`), so just rewrite the path.
        ("stream.room", value)
    } else {
        (path, value)
    };
    let (section, field) = path
        .split_once('.')
        .with_context(|| format!("invalid config path {path:?}; expected \"section.field\""))?;
    if field.is_empty() || field.contains('.') {
        anyhow::bail!("invalid config path {path:?}; expected \"section.field\"");
    }

    let mut tree = serde_json::to_value(config).context("serializing config")?;
    let section_value = tree
        .get_mut(section)
        .with_context(|| format!("unknown config section {section:?}"))?;
    let slot = section_value
        .get_mut(field)
        .with_context(|| format!("unknown config field {section}.{field}"))?;
    *slot = value;

    let updated: Config = serde_json::from_value(tree)
        .with_context(|| format!("invalid value for {section}.{field}"))?;
    updated.network.validate()?;
    updated.peer_relay.validate()?;
    // Only here: a saved value must not keep an older build from starting.
    if path == "peer_relay.local_link" && updated.peer_relay.local_link {
        anyhow::ensure!(
            crate::peer_relay::local_link_supported(),
            "peer_relay.local_link: the mistlib in this build has no local link"
        );
    }
    updated.ai.validate()?;
    updated.escrow.validate()?;
    updated.web.validate()?;
    updated.agentnet.validate()?;
    updated.companion.validate()?;
    Ok(updated)
}

/// When a change to `path` actually takes effect, shown to users by the CLI
/// and dashboard. This is also the dispatcher's source of truth for scheduling
/// a debounced, idle-only self-restart. Live settings are read each tick or
/// applied by config.set; remaining service settings are read on next start.
/// Engine transport settings and the dashboard listener take effect after a daemon restart.
pub fn applies_when(path: &str) -> &'static str {
    match path {
        "ui.enabled" | "ui.listen" | "network.ice_quic" => "daemon restart",
        // Relay and ICE settings redirect outbound connections and are read once
        // per engine lifetime; use the idle-only restart path, local-only.
        "network.signaling_relays" | "network.ice_servers" => "auto restart",
        path if path.starts_with("escrow.") || path.starts_with("peer_relay.") => "auto restart",
        // The web host is a process-lifetime OnceCell (state, room, port).
        "web.enabled" | "web.listen" => "auto restart",
        // Read at every publish / install.
        "web.max_site_bytes" => "applied immediately",
        // Chat's OnceCell cannot be reset, and AI/stream legacy room paths
        // lack a safe service-only restart preserving in-flight operations.
        // Storage resolves its rooms on each call and keeps the default below.
        "chat_relay.rooms" | "chat_relay.enabled" | "ai.room_id" | "stream.room"
        | "stream.relay_room" | "stream.share_room" => "auto restart",
        // Daemon-lifetime loops re-read their switches/cadence every tick.
        "scheduler.enabled"
        | "bot.enabled"
        | "update.auto_check"
        | "update.check_interval_hours" => "applied immediately",
        // Start/stop in-process on save, persisting the same intent as the
        // corresponding manual commands. Offline mode still prevents starts.
        "tunnel.enabled" | "nostr.enabled" => "applied immediately",
        // These feed the running AI provider's upstream/model resolution.
        // `daemon::dispatch`'s `config.set` handler reloads it live right
        // after a save (see `ai::reload_provider_if_running`) when one is
        // already running, so -- unlike the "next service start" paths
        // below, which need an explicit stop/start of *something* -- there
        // is nothing left for the user to do at all.
        "network.membership_allowlist" | "ai.trusted_providers" => "applied immediately",
        // The API server reads it on every request.
        "ai.api_allowed_origins" | "companion.allowed_origins" => "applied immediately",
        "ai.providers"
        | "ai.default_ref"
        | "ai.default_reasoning_effort"
        | "ai.tts"
        | "ai.tts.speed"
        | "ai.stt" => "applied immediately",
        path if path.starts_with("agentnet.") => "auto restart",
        // Read by every semantic search.
        "board.embedding_model" => "applied immediately",
        _ => "next service start",
    }
}

impl Config {
    /// Validates what the shared engine starts with: `[network]` and `[peer_relay]`.
    pub fn validate_network(&self) -> Result<()> {
        self.network.validate()?;
        self.peer_relay.validate()
    }

    /// Read an existing config with the usual migrations, without changing it.
    pub(crate) fn read_only(path: &std::path::Path) -> Result<Option<Self>> {
        let Some(bytes) = crate::statefile::read_optional_file(path)? else {
            return Ok(None);
        };
        std::str::from_utf8(&bytes)
            .map_err(anyhow::Error::from)
            .and_then(Self::parse_loaded)
            .map(|(config, _)| Some(config))
            .with_context(|| format!("parsing {}", path.display()))
    }

    /// Load config from disk, writing defaults on first run. Runs the
    /// legacy `[ai]` migration (see `migrate_legacy`) and persists it when
    /// it changed anything, so callers always see the current shape.
    pub fn load() -> Result<Self> {
        let path = config_path()?;
        if !path.exists() {
            let mut config = Self::default();
            config.ui.listen = format!("127.0.0.1:{}", crate::runtime::initial_ui_port()?);
            if !crate::runtime::legacy_default() {
                let api = std::net::TcpListener::bind("127.0.0.1:0")?;
                let rtsp = std::net::TcpListener::bind("127.0.0.1:0")?;
                // Dev instances must not take the stable gateway's port.
                let web = std::net::TcpListener::bind("127.0.0.1:0")?;
                config.web.listen = web.local_addr()?.to_string();
                // Keep development events out of the common relay cluster.
                config.nostr.rooms.clear();
                config.ai.api_listen = api.local_addr()?.to_string();
                config.stream.rtsp_url = format!("rtsp://{}/stream", rtsp.local_addr()?);
                let room = format!("mistl-dev-{}", crate::runtime::context().instance);
                config.ai.providers.push(AiProviderConfig {
                    id: "room".into(),
                    label: room.clone(),
                    base_url: format!("mist-network://{room}"),
                    ..Default::default()
                });
                config.update.auto_check = false;
                config.update.auto_apply = false;
                config.update.auto_restart = false;
            }
            config.save()?;
            return Ok(config);
        }
        crate::statefile::restrict_existing(&path);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let (mut config, mut migrated) =
            Self::parse_loaded(&text).with_context(|| format!("parsing {}", path.display()))?;
        if crate::runtime::CHANNEL == "dev" && !Self::has_web_listen(&text)? {
            let web = std::net::TcpListener::bind("127.0.0.1:0")?;
            config.web.listen = web.local_addr()?.to_string();
            migrated = true;
        }
        if migrated {
            config.save()?;
        }
        Ok(config)
    }

    fn has_web_listen(text: &str) -> Result<bool> {
        let tree: toml::Value = toml::from_str(text)?;
        Ok(tree.get("web").and_then(|web| web.get("listen")).is_some())
    }

    /// Parse, validate, and migrate the TOML in memory. The flag tells
    /// `load` whether to persist the result.
    fn parse_loaded(text: &str) -> Result<(Self, bool)> {
        let mut tree: toml::Value = toml::from_str(text)?;
        if let Some(ai) = tree.get_mut("ai").and_then(toml::Value::as_table_mut) {
            // Wrong scalar types must not prevent the rest of the config loading.
            // Value validation also runs after migration so inherited options
            // receive the same checks as the current configuration.
            if ai
                .get("default_reasoning_effort")
                .is_some_and(|v| v.as_str().is_none())
            {
                tracing::warn!("ai: ignoring invalid ai.default_reasoning_effort");
                ai.remove("default_reasoning_effort");
            }
            if let Some(tts) = ai.get_mut("tts").and_then(toml::Value::as_table_mut)
                && tts
                    .get("speed")
                    .is_some_and(|v| v.as_float().is_none() && v.as_integer().is_none())
            {
                tracing::warn!("ai: ignoring invalid ai.tts.speed");
                tts.remove("speed");
            }
            if let Some(providers) = ai.get_mut("providers").and_then(toml::Value::as_array_mut) {
                for provider in providers.iter_mut().filter_map(toml::Value::as_table_mut) {
                    if let Some(info) = provider.get_mut("model_info") {
                        if let Some(entries) = info.as_table_mut() {
                            entries.retain(|_, value| {
                                let ok = value.is_table()
                                    && value.clone().try_into::<ModelInfo>().is_ok();
                                if !ok {
                                    tracing::warn!(
                                        "ai: ignoring invalid ai.providers[].model_info entry"
                                    );
                                }
                                ok
                            });
                        } else {
                            tracing::warn!("ai: ignoring invalid ai.providers[].model_info");
                            provider.remove("model_info");
                        }
                    }
                }
            }
        }
        let mut config: Self = tree.try_into()?;
        config.network.validate_signaling_relays()?;
        config.escrow.validate()?;
        config.web.validate()?;
        config.agentnet.validate()?;
        config.ai.discard_invalid_options();
        let migrated = config.migrate_legacy();
        config.ai.discard_invalid_options();
        Ok((config, migrated))
    }

    pub fn save(&self) -> Result<()> {
        let path = config_path()?;
        // config.toml holds API keys and webhook credentials: owner-only and
        // atomically replaced.
        crate::statefile::write_private(&path, toml::to_string_pretty(self)?.as_bytes())
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }

    /// Runs every legacy field migration (`[ai]`'s and `[stream]`'s, below)
    /// and reports whether either changed anything requiring a save.
    pub fn migrate_legacy(&mut self) -> bool {
        let ai_changed = self.migrate_legacy_ai();
        // Runs after `migrate_legacy_ai` so a config that predates both the
        // provider/preset split *and* the advertised-name contract (raw
        // `upstream_url`/`default_model` fields only) gets its freshly
        // synthesized "default" preset in place before this tries to match
        // `advertised_models` entries against `presets`.
        let advertised_changed = self.migrate_model_refs();
        let stream_changed = self.migrate_legacy_stream_room();
        let mailbox_changed = self.migrate_legacy_mailbox();
        ai_changed || advertised_changed || stream_changed || mailbox_changed
    }

    /// Folds a legacy `[mailbox]` section's `chat_rooms`/`chat_relay` into
    /// `[chat_relay] rooms`/`enabled`, so a daemon that was relaying tc-chat
    /// rooms before the rename keeps relaying them after it. Only applies to
    /// an untouched `[chat_relay]` section: once the new section says
    /// anything at all, it wins outright rather than being merged field by
    /// field. Returns `true` whenever a legacy section was present, even if
    /// nothing moved -- saving is what drops it from disk for good, the same
    /// contract as `migrate_legacy_ai`/`migrate_legacy_stream_room`.
    fn migrate_legacy_mailbox(&mut self) -> bool {
        let Some(legacy) = self.mailbox.take() else {
            return false;
        };
        if self.chat_relay.rooms.is_empty() && !self.chat_relay.enabled {
            self.chat_relay.rooms = legacy.chat_rooms;
            self.chat_relay.enabled = legacy.chat_relay;
        }
        true
    }

    /// Merges legacy `[ai]` fields (`upstream_url`/`upstream_api_key`/
    /// `default_model`/`temperature`) into the `providers`/`presets` shape,
    /// mirroring the shared LLM config contract's migration rule
    /// (merge-never-delete, idempotent -- see llm-config.md's
    /// "マイグレーション規則"). Never overwrites an existing provider,
    /// preset, or a non-empty `default_preset_id`. A no-op on a config that
    /// never had `upstream_url` set, including one already migrated and
    /// saved -- `save()` drops the legacy fields from disk for good via
    /// `#[serde(skip_serializing)]`, so a subsequent `load()` sees no
    /// legacy `upstream_url` to migrate.
    ///
    /// Returns whether the caller should persist: `true` whenever a
    /// non-blank legacy `upstream_url` was present, even if the
    /// provider/preset it maps to already existed -- persisting is still
    /// needed to drop the now-redundant legacy fields from disk.
    fn migrate_legacy_ai(&mut self) -> bool {
        let Some(upstream_url) = self
            .ai
            .upstream_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return false;
        };

        let normalized = normalize_base_url(upstream_url);
        let legacy_key = self.ai.upstream_api_key.clone().unwrap_or_default();
        let provider_id = match self
            .ai
            .providers
            .iter()
            .find(|p| normalize_base_url(&p.base_url) == normalized && p.api_key == legacy_key)
        {
            Some(existing) => existing.id.clone(),
            None => {
                let id = unique_provider_id(&self.ai.providers, "default");
                self.ai.providers.push(AiProviderConfig {
                    id: id.clone(),
                    label: "Default".to_string(),
                    base_url: upstream_url.to_string(),
                    api_key: legacy_key,
                    ..Default::default()
                });
                id
            }
        };

        if !self.ai.presets.iter().any(|p| p.id == "default") {
            self.ai.presets.push(AiPresetConfig {
                id: "default".to_string(),
                label: "Default".to_string(),
                provider_id,
                model: self.ai.default_model.clone().unwrap_or_default(),
                temperature: self.ai.temperature,
                reasoning_effort: None,
                voice: None,
                lang_voices: HashMap::new(),
                kind: "chat".to_string(),
            });
        }

        if self.ai.default_preset_id.trim().is_empty() {
            self.ai.default_preset_id = "default".to_string();
        }

        true
    }

    /// One-time preset and room migration. New fields always win.
    fn migrate_model_refs(&mut self) -> bool {
        let ai = &mut self.ai;
        let mut changed = ai.room_id.is_some()
            || !ai.presets.is_empty()
            || !ai.default_preset_id.is_empty()
            || !ai.tts_preset_id.is_empty()
            || !ai.stt_preset_id.is_empty()
            || !ai.advertised_models.is_empty()
            || ai.upstream_url.is_some()
            || ai.upstream_api_key.is_some()
            || ai.default_model.is_some()
            || ai.temperature.is_some();
        let model_ref = |p: &AiPresetConfig| ModelRef {
            provider_id: p.provider_id.clone(),
            model: p.model.clone(),
        };
        if ai.default_reasoning_effort.is_none() {
            ai.default_reasoning_effort = ai
                .presets
                .iter()
                .find(|p| p.id == ai.default_preset_id)
                .and_then(|p| p.reasoning_effort.clone());
        }
        if ai.default_ref.is_none() {
            ai.default_ref = ai
                .presets
                .iter()
                .find(|p| p.id == ai.default_preset_id)
                .map(model_ref);
        }
        if ai.tts.is_none() {
            ai.tts = ai
                .presets
                .iter()
                .find(|p| p.id == ai.tts_preset_id)
                .map(|p| VoiceConfig {
                    provider_id: p.provider_id.clone(),
                    model: p.model.clone(),
                    voice: p.voice.clone(),
                    lang_voices: p.lang_voices.clone(),
                    speed: None,
                });
        }
        if ai.stt.is_none() {
            ai.stt = ai
                .presets
                .iter()
                .find(|p| p.id == ai.stt_preset_id)
                .map(model_ref);
        }
        for pipeline in &mut self.bot.pipelines {
            for transform in &mut pipeline.transforms {
                let (model, preset_id, effort, voice) = match transform {
                    TransformConfig::Summarize {
                        model,
                        preset_id,
                        reasoning_effort,
                        ..
                    }
                    | TransformConfig::Translate {
                        model,
                        preset_id,
                        reasoning_effort,
                        ..
                    } => (model, preset_id, Some(reasoning_effort), None),
                    TransformConfig::Tts {
                        model,
                        preset_id,
                        voice,
                        ..
                    } => (model, preset_id, None, Some(voice)),
                };
                if !preset_id.is_empty() {
                    changed = true;
                    if let Some(preset) = ai.presets.iter().find(|p| &p.id == preset_id) {
                        if model.is_none() {
                            *model = Some(model_ref(preset));
                        }
                        if let Some(effort) = effort {
                            if effort.is_none() {
                                *effort = preset.reasoning_effort.clone();
                            }
                        }
                        if let Some(voice) = voice {
                            if voice.is_none() {
                                *voice = preset.voice.clone();
                            }
                        }
                    } else {
                        // Preserve a visibly unusable assignment instead of adopting the default.
                        if model.is_none() {
                            *model = Some(ModelRef {
                                provider_id: String::new(),
                                model: preset_id.clone(),
                            });
                        }
                    }
                    preset_id.clear();
                }
            }
        }
        let legacy_room = ai.room_id.take().filter(|r| !r.trim().is_empty());
        let advertised = std::mem::take(&mut ai.advertised_models);
        if legacy_room.is_some() || !advertised.is_empty() {
            let room = legacy_room.unwrap_or_else(|| crate::net::DEFAULT_ROOM.to_string());
            let url = format!("mist-network://{room}");
            let index = if let Some(index) = ai.providers.iter().position(|p| p.base_url == url) {
                index
            } else {
                let id = unique_provider_id(&ai.providers, "room");
                ai.providers.push(AiProviderConfig {
                    id,
                    label: room,
                    base_url: url,
                    ..Default::default()
                });
                ai.providers.len() - 1
            };
            let shared: Vec<_> = advertised
                .iter()
                .filter_map(|id| {
                    let preset = ai
                        .presets
                        .iter()
                        .find(|p| &p.id == id)
                        .or_else(|| ai.presets.iter().find(|p| &p.model == id))?;
                    let provider = ai.providers.iter().find(|p| p.id == preset.provider_id)?;
                    if provider.room().is_some() {
                        return None;
                    }
                    Some(model_ref(preset))
                })
                .collect();
            if ai.providers[index].shared.is_empty() {
                ai.providers[index].shared = shared;
            }
            if !advertised.is_empty() {
                ai.providers[index].provide = true;
            }
        }
        ai.presets.clear();
        ai.default_preset_id.clear();
        ai.tts_preset_id.clear();
        ai.stt_preset_id.clear();
        ai.upstream_url = None;
        ai.upstream_api_key = None;
        ai.default_model = None;
        ai.temperature = None;
        changed
    }

    /// Merges legacy `[stream]` fields `relay_room`/`share_room` into the
    /// unified `room` field: never overwrites an existing `room`, and
    /// prefers `relay_room` over `share_room` when both are set (an
    /// arbitrary but stable tie-break for the rare config that had them
    /// pointed at different rooms). See `migrate_legacy_ai`'s doc for why
    /// this returns `true` (and thus triggers a re-save) whenever either
    /// legacy field was non-blank, even if `room` was already set: saving
    /// is what drops the now-redundant legacy fields from disk for good.
    fn migrate_legacy_stream_room(&mut self) -> bool {
        let relay_room = self
            .stream
            .relay_room
            .take()
            .filter(|s| !s.trim().is_empty());
        let share_room = self
            .stream
            .share_room
            .take()
            .filter(|s| !s.trim().is_empty());
        let Some(legacy_room) = relay_room.or(share_room) else {
            return false;
        };

        if self.stream.room.is_none() {
            self.stream.room = Some(legacy_room);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn model_info_roundtrips_toml_and_json_config_set() {
        let (config, _) = Config::parse_loaded(
            r#"
            [[ai.providers]]
            id = "http"
            base_url = "http://local/v1"
            [ai.providers.model_info."video-model"]
            kind = "video"
            metered = true
            [ai.providers.model_info."image-model"]
            kind = "image"
            [ai.providers.model_info."music-model"]
            metered = true
            [ai.providers.model_info."unknown-model"]
            "#,
        )
        .unwrap();
        let expected = json!({
            "video-model": {"kind":"video", "metered":true},
            "image-model": {"kind":"image"},
            "music-model": {"metered":true},
            "unknown-model": {}
        });
        let shown = serde_json::to_value(&config).unwrap();
        assert_eq!(shown["ai"]["providers"][0]["model_info"], expected);
        let updated =
            set_by_path(&config, "ai.providers", shown["ai"]["providers"].clone()).unwrap();
        let (reloaded, _) =
            Config::parse_loaded(&toml::to_string_pretty(&updated).unwrap()).unwrap();
        assert_eq!(
            reloaded.ai.providers[0].model_info,
            config.ai.providers[0].model_info
        );
    }

    #[test]
    fn model_info_validates_on_config_set() {
        let config = Config::default();
        let set_info = |info: serde_json::Value| {
            set_by_path(
                &config,
                "ai.providers",
                json!([{"id":"http", "model_info":info}]),
            )
        };
        for info in [
            json!({"": {}}),
            json!({("a".repeat(513)): {}}),
            json!({("é".repeat(257)): {}}),
            json!({"video-model": {"kind":""}}),
            json!({"video-model": {"kind":"Video"}}),
            json!({"video-model": {"kind":"video-model"}}),
            json!({"video-model": {"kind":"a".repeat(33)}}),
            json!({"video-model": {"kind":42}}),
            json!({"video-model": {"metered":"true"}}),
            json!({"video-model": false}),
        ] {
            assert!(set_info(info.clone()).is_err(), "{info}");
        }
        assert!(set_info(json!({("a".repeat(512)): {"kind":"a".repeat(32)}})).is_ok());
        assert!(set_info(json!({"video-model": {"kind":"future_kind_2"}})).is_ok());
        let mut many = (0..1024)
            .map(|i| (format!("model-{i:04}"), json!({})))
            .collect::<serde_json::Map<_, _>>();
        assert!(set_info(json!(&many)).is_ok());
        many.insert("extra-model".into(), json!({}));
        assert!(set_info(json!(many)).is_err());
    }

    #[test]
    fn model_info_load_discards_invalid_entries_and_limits_count() {
        let (mut config, _) = Config::parse_loaded(
            r#"
            [[ai.providers]]
            id = "http"
            model_info = { "" = {}, "video-model" = { kind = "video", metered = true }, "bad-kind" = { kind = "Invalid" }, "bad-type" = { kind = 42 }, "bad-metered" = { metered = "yes" }, "bad-entry" = 3 }
            [[ai.providers]]
            id = "bad-map"
            model_info = "invalid"
            "#,
        ).unwrap();
        assert_eq!(
            config.ai.providers[0].model_info,
            BTreeMap::from([(
                "video-model".into(),
                ModelInfo {
                    kind: Some("video".into()),
                    metered: true
                }
            )])
        );
        assert!(config.ai.providers[1].model_info.is_empty());
        config.ai.providers[0]
            .model_info
            .insert("a".repeat(513), ModelInfo::default());
        config.ai.providers[0]
            .model_info
            .extend((0..1030).map(|i| (format!("model-{i:04}"), ModelInfo::default())));
        let (loaded, _) = Config::parse_loaded(&toml::to_string_pretty(&config).unwrap()).unwrap();
        assert_eq!(loaded.ai.providers[0].model_info.len(), 1024);
        assert!(
            !loaded.ai.providers[0]
                .model_info
                .contains_key(&"a".repeat(513))
        );
        loaded.ai.validate().unwrap();
    }

    #[test]
    fn ai_effort_and_speed_config_roundtrip_and_validation() {
        let mut config = Config::default();
        config = set_by_path(&config, "ai.tts", serde_json::json!({
            "provider_id":"http", "model":"speech", "voice":"speaker", "lang_voices":{"ja":"ja-speaker"}
        })).unwrap();
        for effort in ["none", "minimal", "low", "medium", "high", "xhigh", "max"] {
            config = set_by_path(
                &config,
                "ai.default_reasoning_effort",
                serde_json::json!(effort),
            )
            .unwrap();
            for speed in [0.25, 1.25, 4.0] {
                config = set_by_path(&config, "ai.tts.speed", serde_json::json!(speed)).unwrap();
                let loaded: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
                assert_eq!(loaded.ai.default_reasoning_effort.as_deref(), Some(effort));
                assert_eq!(loaded.ai.tts.as_ref().unwrap().speed, Some(speed));
                let json = serde_json::to_value(loaded).unwrap();
                assert_eq!(json["ai"]["default_reasoning_effort"], effort);
                assert_eq!(json["ai"]["tts"]["speed"], speed);
                assert_eq!(json["ai"]["tts"]["voice"], "speaker");
                assert_eq!(json["ai"]["tts"]["lang_voices"]["ja"], "ja-speaker");
            }
        }
        for effort in [
            serde_json::json!("invalid"),
            serde_json::json!("HIGH"),
            serde_json::json!(1),
        ] {
            assert!(set_by_path(&config, "ai.default_reasoning_effort", effort).is_err());
        }
        for speed in [
            serde_json::json!(0.24),
            serde_json::json!(4.01),
            serde_json::json!("1.0"),
        ] {
            assert!(set_by_path(&config, "ai.tts.speed", speed.clone()).is_err());
            assert!(
                set_by_path(
                    &config,
                    "ai.tts",
                    serde_json::json!({"provider_id":"http","model":"speech","speed":speed})
                )
                .is_err()
            );
        }
        config = set_by_path(
            &config,
            "ai.default_reasoning_effort",
            serde_json::Value::Null,
        )
        .unwrap();
        config = set_by_path(&config, "ai.tts.speed", serde_json::Value::Null).unwrap();
        assert!(config.ai.default_reasoning_effort.is_none());
        assert!(config.ai.tts.unwrap().speed.is_none());
        let ai: AiConfig = toml::from_str("").unwrap();
        assert!(ai.default_reasoning_effort.is_none());
        assert!(
            toml::from_str::<VoiceConfig>("provider_id = 'http'\nmodel = 'speech'")
                .unwrap()
                .speed
                .is_none()
        );
        assert!(set_by_path(&Config::default(), "ai.tts.speed", serde_json::json!(1)).is_err());
    }

    #[test]
    fn default_preset_effort_migrates_once_and_new_value_wins() {
        for (new, expected) in [(None, "high"), (Some("none"), "none")] {
            let mut config: Config = toml::from_str(
                r#"
                [ai]
                default_preset_id = "chat"
                [[ai.presets]]
                id = "other"
                reasoning_effort = "low"
                [[ai.presets]]
                id = "chat"
                provider_id = "http"
                model = "raw"
                reasoning_effort = "high"
            "#,
            )
            .unwrap();
            config.ai.default_reasoning_effort = new.map(String::from);
            assert!(config.migrate_legacy());
            assert_eq!(
                config.ai.default_reasoning_effort.as_deref(),
                Some(expected)
            );
            assert!(!config.migrate_legacy());
            let loaded: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
            assert_eq!(
                loaded.ai.default_reasoning_effort.as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn invalid_loaded_ai_options_are_ignored_after_migration() {
        let mut config: Config = toml::from_str(
            r#"
            [ai]
            default_preset_id = "old"
            tts = {provider_id="http",model="speech",speed=inf}
            [[ai.presets]]
            id = "old"
            reasoning_effort = "future-effort"
        "#,
        )
        .unwrap();
        config.migrate_legacy();
        config.ai.discard_invalid_options();
        assert!(config.ai.default_reasoning_effort.is_none());
        assert!(config.ai.tts.unwrap().speed.is_none());
        let mut ai: AiConfig = toml::from_str("default_reasoning_effort = 'bad'").unwrap();
        ai.discard_invalid_options();
        assert!(ai.default_reasoning_effort.is_none());
        let (config, migrated) = Config::parse_loaded(
            r#"
            [ai]
            default_reasoning_effort = 42
            tts = {provider_id="http",model="speech",speed="fast"}
        "#,
        )
        .unwrap();
        assert!(!migrated);
        assert!(config.ai.default_reasoning_effort.is_none());
        assert!(config.ai.tts.unwrap().speed.is_none());
        let (config, migrated) = Config::parse_loaded(
            r#"
            [ai]
            default_reasoning_effort = "invalid"
            default_preset_id = "old"
            [[ai.presets]]
            id = "old"
            reasoning_effort = "low"
        "#,
        )
        .unwrap();
        assert!(migrated);
        assert_eq!(config.ai.default_reasoning_effort.as_deref(), Some("low"));
    }

    #[test]
    fn set_by_path_legacy_stream_relay_room_and_share_room_alias_to_room() {
        let config = Config::default();
        let updated = set_by_path(&config, "stream.relay_room", json!("my-room")).unwrap();
        assert_eq!(updated.stream.room, Some("my-room".to_string()));

        let updated = set_by_path(&config, "stream.share_room", json!("my-room")).unwrap();
        assert_eq!(updated.stream.room, Some("my-room".to_string()));
    }

    #[test]
    fn stream_encoder_defaults_and_validates() {
        assert_eq!(StreamConfig::default().encoder, StreamEncoder::Auto);
        assert_eq!(
            toml::from_str::<StreamConfig>("").unwrap().encoder,
            StreamEncoder::Auto
        );
        for (name, expected) in [
            ("auto", StreamEncoder::Auto),
            ("hardware", StreamEncoder::Hardware),
            ("software", StreamEncoder::Software),
        ] {
            let config = set_by_path(&Config::default(), "stream.encoder", json!(name)).unwrap();
            assert_eq!(config.stream.encoder, expected);
            assert_eq!(
                serde_json::to_value(&config.stream).unwrap()["encoder"],
                name
            );
        }
        assert!(set_by_path(&Config::default(), "stream.encoder", json!("unknown")).is_err());
    }

    #[test]
    fn set_by_path_rejects_wrong_type_and_unknown_fields() {
        let config = Config::default();
        assert!(set_by_path(&config, "stream.frame_rate", json!("fast")).is_err());
        assert!(set_by_path(&config, "stream.nope", json!(1)).is_err());
        assert!(set_by_path(&config, "nope.field", json!(1)).is_err());
        assert!(set_by_path(&config, "noseparator", json!(1)).is_err());
        assert!(set_by_path(&config, "ai.upstream_api_key", json!("***")).is_err());
    }

    #[test]
    fn update_auto_restart_defaults_on_and_round_trips() {
        let config: Config = toml::from_str("[update]\nauto_apply = true\n").unwrap();
        assert!(config.update.auto_restart);
        let updated = set_by_path(&config, "update.auto_restart", json!(false)).unwrap();
        let reloaded: Config = toml::from_str(&toml::to_string(&updated).unwrap()).unwrap();
        assert!(!reloaded.update.auto_restart);
    }

    /// The real risk the six deleted per-field `set_by_path` tests only
    /// half-covered: a struct field rename silently breaking a path string
    /// the dashboard or CLI still sends, since `set_by_path` is generic
    /// serde-reflection over `Config` with no compile-time link to these
    /// path strings. One entry per path actually referenced from
    /// `src/web/assets/index.html`'s `SETTINGS_SCHEMA`/AI "what to
    /// provide"/bot-pipeline editor, `src/cli.rs`, and the `applies_when`
    /// match arms below -- at least one path per `Config` section (except
    /// the legacy, never-written `[mailbox]` section).
    #[test]
    fn set_by_path_accepts_every_path_the_cli_and_dashboard_send() {
        let config = Config::default();
        let cases: &[(&str, serde_json::Value)] = &[
            ("identity.display_name", json!("Someone")),
            ("storage.capacity_bytes", json!(1_073_741_824u64)),
            ("storage.room_ids", json!(["room-a"])),
            ("storage.blocks_dir", json!("C:\\blocks")),
            ("storage.export_dir", json!("C:\\exports")),
            ("stream.rtsp_url", json!("rtsp://127.0.0.1:8554/stream")),
            ("stream.frame_rate", json!(30)),
            ("stream.capture_backend", json!("ffmpeg")),
            ("stream.encoder", json!("hardware")),
            ("stream.max_width", json!(1920)),
            ("stream.room", json!("room-a")),
            ("stream.audio_codec", json!("opus")),
            ("stream.audio_capture", json!(true)),
            ("stream.cascade", json!(true)),
            ("chat_relay.rooms", json!(["room-a"])),
            ("chat_relay.enabled", json!(true)),
            ("peer_relay.rooms", json!(["room-a"])),
            ("peer_relay.enabled", json!(true)),
            ("peer_relay.max_circuits", json!(8)),
            ("peer_relay.local_link", json!(false)),
            ("peer_relay.local_listen", json!("127.0.0.1:6500")),
            ("peer_relay.local_origins", json!(["https://a.example"])),
            ("ai.request_timeout_secs", json!(30)),
            ("ai.api_listen", json!("127.0.0.1:6480")),
            (
                "ai.default_ref",
                json!({ "provider_id": "p", "model": "m" }),
            ),
            ("ai.tts", json!({ "provider_id": "p", "model": "speech" })),
            ("ai.stt", json!(null)),
            ("ai.providers", json!([])),
            ("scheduler.enabled", json!(true)),
            ("bot.enabled", json!(true)),
            ("bot.pipelines", json!([])),
            ("update.auto_check", json!(true)),
            ("update.auto_apply", json!(true)),
            ("update.auto_restart", json!(false)),
            ("update.check_interval_hours", json!(12)),
            ("update.prerelease", json!(true)),
            ("update.repo", json!("tik-choco/mistl")),
            ("ui.listen", json!("127.0.0.1:6480")),
            ("ui.enabled", json!(true)),
            ("tunnel.enabled", json!(true)),
            ("tunnel.room_id", json!("abc12345")),
            ("tunnel.rooms", json!(["second"])),
            ("tunnel.auto_accept", json!(true)),
            ("tunnel.allow_peers", json!(["peer-a"])),
            ("tunnel.stdio_enabled", json!(true)),
            ("tunnel.stdio_command", json!(["bash", "-lc"])),
        ];
        for (path, value) in cases {
            let result = set_by_path(&config, path, value.clone());
            assert!(result.is_ok(), "path {path:?} failed: {:?}", result.err());
        }
    }

    fn legacy_ai_config() -> Config {
        toml::from_str(r#"
            [ai]
            room_id = "legacy-room"
            default_preset_id = "chat"
            tts_preset_id = "speech"
            stt_preset_id = "listen"
            advertised_models = ["chat", "raw", "network", "missing"]
            [[ai.providers]]
            id = "http"
            base_url = "http://local/v1"
            api_key = "secret"
            [[ai.providers]]
            id = "network"
            base_url = "mist-network://other"
            [[ai.presets]]
            id = "chat"
            label = "Friendly label"
            provider_id = "http"
            model = "raw"
            reasoning_effort = "high"
            [[ai.presets]]
            id = "speech"
            provider_id = "http"
            model = "speech-raw"
            voice = "speaker"
            lang_voices = { en = "english" }
            [[ai.presets]]
            id = "listen"
            provider_id = "http"
            model = "listen-raw"
            [[ai.presets]]
            id = "network"
            provider_id = "network"
            model = "remote"
            [[bot.pipelines]]
            id = "task"
            schedule = "@every 1h"
            source = { kind = "chat-room", room = "chat" }
            transforms = [ { kind = "summarize", preset_id = "chat" },
                { kind = "translate", preset_id = "chat", target_lang = "en", reasoning_effort = "low" },
                { kind = "tts", preset_id = "speech" } ]
        "#).unwrap()
    }

    #[test]
    fn legacy_presets_become_refs_and_room_shared_raw_ids() {
        let mut config = legacy_ai_config();
        assert!(config.migrate_legacy());
        assert_eq!(
            config.ai.default_ref,
            Some(ModelRef {
                provider_id: "http".into(),
                model: "raw".into()
            })
        );
        assert_eq!(
            config.ai.tts.as_ref().unwrap().voice.as_deref(),
            Some("speaker")
        );
        assert_eq!(config.ai.tts.as_ref().unwrap().lang_voices["en"], "english");
        assert_eq!(config.ai.stt.as_ref().unwrap().model, "listen-raw");
        let room = config
            .ai
            .providers
            .iter()
            .find(|p| p.room() == Some("legacy-room"))
            .unwrap();
        assert!(room.provide);
        assert_eq!(room.shared.len(), 2);
        assert_eq!(room.shared[0].model, "raw");
        assert!(room.shared.iter().all(|r| r.provider_id == "http"));
        assert!(config.ai.presets.is_empty());
        assert!(!config.migrate_legacy());
        let text = toml::to_string_pretty(&config).unwrap();
        let ai = serde_json::to_value(&config.ai).unwrap();
        for field in ["presets", "advertised_models", "room_id", "temperature"] {
            assert!(ai.get(field).is_none(), "{field}: {ai}");
        }
        assert!(!text.contains("preset_id"));
        let mut reloaded: Config = toml::from_str(&text).unwrap();
        assert!(!reloaded.migrate_legacy());
    }

    #[test]
    fn task_migration_keeps_effort_and_voice() {
        let mut config = legacy_ai_config();
        config.migrate_legacy();
        match &config.bot.pipelines[0].transforms[0] {
            TransformConfig::Summarize {
                model,
                reasoning_effort,
                ..
            } => {
                assert_eq!(model.as_ref().unwrap().model, "raw");
                assert_eq!(reasoning_effort.as_deref(), Some("high"));
            }
            _ => panic!("summarize"),
        }
        match &config.bot.pipelines[0].transforms[1] {
            TransformConfig::Translate {
                reasoning_effort, ..
            } => assert_eq!(reasoning_effort.as_deref(), Some("low")),
            _ => panic!("translate"),
        }
        match &config.bot.pipelines[0].transforms[2] {
            TransformConfig::Tts { voice, .. } => assert_eq!(voice.as_deref(), Some("speaker")),
            _ => panic!("tts"),
        }
    }

    #[test]
    fn migration_keeps_new_assignments_and_existing_room_provider() {
        let mut config = legacy_ai_config();
        config.ai.default_ref = Some(ModelRef {
            provider_id: "network".into(),
            model: "kept".into(),
        });
        config.ai.providers.push(AiProviderConfig {
            id: "existing-room".into(),
            label: "Kept".into(),
            base_url: "mist-network://legacy-room".into(),
            ..Default::default()
        });
        config.migrate_legacy();
        assert_eq!(config.ai.default_ref.as_ref().unwrap().model, "kept");
        assert_eq!(
            config
                .ai
                .providers
                .iter()
                .filter(|p| p.room() == Some("legacy-room"))
                .count(),
            1
        );
        assert_eq!(config.ai.providers.last().unwrap().label, "Kept");
    }

    #[test]
    fn oldest_upstream_migration_uses_default_room_and_is_idempotent() {
        let mut config: Config = toml::from_str(
            r#"[ai]
            upstream_url = "http://local/v1"
            upstream_api_key = "key"
            default_model = "raw"
            temperature = 0.5
            advertised_models = ["raw"]"#,
        )
        .unwrap();
        assert!(config.migrate_legacy());
        assert!(!config.migrate_legacy());
        assert_eq!(config.ai.default_ref.as_ref().unwrap().model, "raw");
        let room = config
            .ai
            .providers
            .iter()
            .find(|p| p.room() == Some(crate::net::DEFAULT_ROOM))
            .unwrap();
        assert!(room.provide);
        assert_eq!(room.shared[0].model, "raw");
    }

    #[test]
    fn disabled_ref_uses_default_without_rewriting_config() {
        let mut config = legacy_ai_config();
        config.migrate_legacy();
        config.ai.providers.push(AiProviderConfig {
            id: "disabled".into(),
            enabled: false,
            ..Default::default()
        });
        let reference = ModelRef {
            provider_id: "disabled".into(),
            model: "kept".into(),
        };
        assert_eq!(
            resolve_ref(&config.ai, Some(&reference)).unwrap().model,
            "raw"
        );
        assert_eq!(reference.model, "kept");
        assert!(resolve_ref_exact(&config.ai, &reference).is_none());
        config.ai.providers[0].enabled = false;
        assert!(resolve_ref(&config.ai, Some(&reference)).is_none());
        assert_eq!(config.ai.default_ref.as_ref().unwrap().provider_id, "http");
    }

    #[test]
    fn missing_ref_does_not_adopt_default_or_first_provider() {
        let mut config = legacy_ai_config();
        config.migrate_legacy();
        let reference = ModelRef {
            provider_id: "missing".into(),
            model: "kept".into(),
        };
        assert!(resolve_ref(&config.ai, Some(&reference)).is_none());
    }

    #[test]
    fn legacy_ai_fields_are_deserialize_only_and_not_settable() {
        let config = Config::default();
        for field in [
            "room_id",
            "presets",
            "default_preset_id",
            "tts_preset_id",
            "stt_preset_id",
            "advertised_models",
        ] {
            assert!(set_by_path(&config, &format!("ai.{field}"), json!(null)).is_err());
            assert!(
                serde_json::to_value(&config.ai)
                    .unwrap()
                    .get(field)
                    .is_none()
            );
        }
    }

    #[test]
    fn provider_new_fields_and_optional_voice_round_trip() {
        let config = Config::default();
        let config = set_by_path(&config, "ai.providers", json!([{ "id": "room", "base_url": "mist-network://room",
            "enabled": false, "models": ["raw"], "models_fetched_at": "2026-10-01T00:00:00Z", "provide": true,
            "shared": [{ "provider_id": "http", "model": "raw" }] }])).unwrap();
        let config = set_by_path(
            &config,
            "ai.default_ref",
            json!({ "provider_id": "room", "model": "raw" }),
        )
        .unwrap();
        let config = set_by_path(&config, "ai.tts", json!({ "provider_id": "http", "model": "speech", "voice": "speaker", "lang_voices": { "en": "english" } })).unwrap();
        let reloaded: Config = toml::from_str(&toml::to_string_pretty(&config).unwrap()).unwrap();
        assert!(!reloaded.ai.providers[0].enabled);
        assert!(reloaded.ai.providers[0].provide);
        assert_eq!(reloaded.ai.providers[0].shared[0].model, "raw");
        assert_eq!(
            reloaded.ai.tts.as_ref().unwrap().lang_voices["en"],
            "english"
        );
        assert!(
            set_by_path(&reloaded, "ai.tts", json!(null))
                .unwrap()
                .ai
                .tts
                .is_none()
        );
        assert!(AiProviderConfig::default().enabled);
    }

    #[test]
    fn ai_json_contract_contains_only_current_fields() {
        let mut config = Config::default();
        config.ai.providers.push(AiProviderConfig {
            id: "http".into(),
            base_url: "http://local/v1".into(),
            ..Default::default()
        });
        assert_eq!(
            serde_json::to_value(&config.ai).unwrap(),
            json!({
                "default_ref": null, "default_reasoning_effort": null, "tts": null, "stt": null,
                "providers": [{ "id": "http", "label": "", "base_url": "http://local/v1", "api_key": "",
                    "enabled": true, "models": [], "models_fetched_at": null, "provide": false, "shared": [] }],
                "api_listen": "127.0.0.1:6478", "api_allowed_origins": DEFAULT_API_ALLOWED_ORIGINS, "request_timeout_secs": 120, "trusted_providers": []
            })
        );
    }

    #[test]
    fn migrate_legacy_merges_stream_relay_room_into_room() {
        let mut config = Config::default();
        config.stream.relay_room = Some("my-room".into());
        assert!(config.migrate_legacy());
        assert_eq!(config.stream.room, Some("my-room".to_string()));
        // Legacy field is cleared once merged.
        assert_eq!(config.stream.relay_room, None);
        // Idempotent: re-running finds nothing left to migrate.
        assert!(!config.migrate_legacy());
    }

    #[test]
    fn migrate_legacy_merges_stream_share_room_into_room_when_relay_room_unset() {
        let mut config = Config::default();
        config.stream.share_room = Some("my-room".into());
        assert!(config.migrate_legacy());
        assert_eq!(config.stream.room, Some("my-room".to_string()));
    }

    #[test]
    fn migrate_legacy_stream_room_prefers_relay_room_over_share_room() {
        let mut config = Config::default();
        config.stream.relay_room = Some("relay-room".into());
        config.stream.share_room = Some("share-room".into());
        assert!(config.migrate_legacy());
        assert_eq!(config.stream.room, Some("relay-room".to_string()));
    }

    #[test]
    fn migrate_legacy_never_overwrites_an_existing_stream_room() {
        let mut config = Config::default();
        config.stream.room = Some("kept".into());
        config.stream.relay_room = Some("legacy".into());
        // Still reports a change so the legacy field gets dropped from disk.
        assert!(config.migrate_legacy());
        assert_eq!(config.stream.room, Some("kept".to_string()));
    }

    #[test]
    fn set_by_path_ai_providers_substitutes_masked_api_key_from_current_config() {
        let mut config = Config::default();
        config.ai.providers.push(AiProviderConfig {
            id: "p1".to_string(),
            label: "P1".to_string(),
            base_url: "http://x/v1".to_string(),
            api_key: "real-secret".to_string(),
            ..Default::default()
        });

        let updated = set_by_path(
            &config,
            "ai.providers",
            json!([{ "id": "p1", "label": "P1 renamed", "base_url": "http://x/v1", "api_key": "***" }]),
        )
        .unwrap();

        assert_eq!(updated.ai.providers[0].api_key, "real-secret");
        assert_eq!(updated.ai.providers[0].label, "P1 renamed");
    }

    #[test]
    fn set_by_path_ai_providers_masked_api_key_for_unknown_id_errors() {
        let config = Config::default();
        let err = set_by_path(
            &config,
            "ai.providers",
            json!([{ "id": "ghost", "label": "Ghost", "base_url": "http://x/v1", "api_key": "***" }]),
        )
        .expect_err("masked api_key for an unknown provider id should error");
        assert!(err.to_string().contains("ghost"));
    }

    #[test]
    fn migrate_legacy_mailbox_moves_relay_settings_into_chat_relay() {
        let mut config: Config = toml::from_str(
            "[mailbox]\nroom_id = \"old-room\"\nserve_as_bot = true\nchat_rooms = [\"room-a\"]\nchat_relay = true\n",
        )
        .unwrap();
        assert!(config.migrate_legacy());
        assert_eq!(config.chat_relay.rooms, vec!["room-a"]);
        assert!(config.chat_relay.enabled);
        // Taken, so `save()` writes no `[mailbox]` section at all.
        assert!(config.mailbox.is_none());
        assert!(!toml::to_string_pretty(&config).unwrap().contains("mailbox"));
    }

    #[test]
    fn migrate_legacy_mailbox_never_overrides_a_configured_chat_relay() {
        let mut config: Config = toml::from_str(
            "[mailbox]\nchat_rooms = [\"old-room\"]\nchat_relay = true\n\n[chat_relay]\nrooms = [\"new-room\"]\nenabled = false\n",
        )
        .unwrap();
        assert!(config.migrate_legacy());
        assert_eq!(config.chat_relay.rooms, vec!["new-room"]);
        assert!(!config.chat_relay.enabled);
    }

    #[test]
    fn scheduler_defaults_enabled_and_set_by_path_toggles_it() {
        let config = Config::default();
        assert!(config.scheduler.enabled);
        let updated = set_by_path(&config, "scheduler.enabled", json!(false)).unwrap();
        assert!(!updated.scheduler.enabled);
        assert_eq!(applies_when("scheduler.enabled"), "applied immediately");
    }

    #[test]
    fn peer_relay_rejects_unusable_rooms_and_limits() {
        let config = Config::default();
        for (path, value) in [
            ("peer_relay.rooms", json!([""])),
            ("peer_relay.rooms", json!([" room"])),
            ("peer_relay.rooms", json!(["room", "room"])),
            ("peer_relay.rooms", json!(vec!["r"; 17])),
            ("peer_relay.max_circuits", json!(0)),
            ("peer_relay.max_bytes_per_second", json!(0)),
            ("peer_relay.local_listen", json!("0.0.0.0:6491")),
            ("peer_relay.local_listen", json!("127.0.0.1:0")),
            ("peer_relay.local_listen", json!("6491")),
            ("peer_relay.local_listen", json!("")),
            ("peer_relay.local_origins", json!(["*"])),
            ("peer_relay.local_origins", json!(["https://a.example/app"])),
        ] {
            assert!(
                set_by_path(&config, path, value.clone()).is_err(),
                "{path} = {value}"
            );
        }
    }

    #[test]
    fn peer_relay_local_link_needs_an_engine_that_has_it() {
        let result = set_by_path(&Config::default(), "peer_relay.local_link", json!(true));
        assert_eq!(result.is_ok(), crate::peer_relay::local_link_supported());
        // A file saved by a build that has it still loads.
        let config: Config = toml::from_str("[peer_relay]\nlocal_link = true\n").unwrap();
        config.validate_network().unwrap();
    }

    /// The `applies_when` table has one genuinely non-obvious answer worth
    /// pinning: `storage.room_ids` (and its legacy alias `storage.room_id`)
    /// answers "next service start", legacy room settings schedule an automatic
    /// restart, and live switches/provider settings apply immediately.
    #[test]
    fn applies_when_answers_the_documented_table() {
        // Unlike chat_relay/ai/stream room settings, storage's rooms are
        // re-resolved live on every `store.*` call (see `storage::store`),
        // so changing them should never tell the user to restart the daemon.
        // Both the current field name and its legacy alias answer the same.
        let next_service_start = [
            "storage.room_ids",
            "storage.room_id",
            "tunnel.room_id",
            "tunnel.rooms",
        ];
        let auto_restart = [
            "network.ice_servers",
            "chat_relay.rooms",
            "chat_relay.enabled",
            "ai.room_id",
            "stream.room",
            "stream.relay_room",
            "stream.share_room",
            "escrow.enabled",
            "escrow.rooms",
            "escrow.replication",
            "peer_relay.enabled",
            "peer_relay.rooms",
            "web.enabled",
            "web.listen",
        ];
        let applied_immediately = [
            "web.max_site_bytes",
            "ai.providers",
            "ai.default_ref",
            "ai.tts",
            "ai.stt",
            "scheduler.enabled",
            "bot.enabled",
            "tunnel.enabled",
            "nostr.enabled",
            "update.auto_check",
            "update.check_interval_hours",
        ];
        for path in next_service_start {
            assert_eq!(applies_when(path), "next service start", "path: {path}");
        }
        for path in ["ui.enabled", "ui.listen", "network.ice_quic"] {
            assert_eq!(applies_when(path), "daemon restart", "path: {path}");
        }
        for path in auto_restart {
            assert_eq!(applies_when(path), "auto restart", "path: {path}");
        }
        for path in applied_immediately {
            assert_eq!(applies_when(path), "applied immediately", "path: {path}");
        }
    }

    #[test]
    fn web_config_defaults_and_loopback_only_listen() {
        let cfg = Config::default();
        assert!(cfg.web.enabled);
        assert_eq!(cfg.web.listen, "127.0.0.1:6490");
        cfg.web.validate().unwrap();
        for ok in ["127.0.0.1:7000", "[::1]:6490", "127.5.5.5:1"] {
            set_by_path(&cfg, "web.listen", serde_json::json!(ok)).unwrap();
        }
        for bad in [
            "0.0.0.0:6490",
            "192.168.1.2:6490",
            "localhost:6490",
            "6490",
            "127.0.0.1:0",
            "[::1]:0",
        ] {
            assert!(
                set_by_path(&cfg, "web.listen", serde_json::json!(bad)).is_err(),
                "{bad}"
            );
        }
        assert!(set_by_path(&cfg, "web.max_site_bytes", serde_json::json!(0)).is_err());
        let over = crate::web_host::site::MAX_SITE_BYTES + 1;
        assert!(set_by_path(&cfg, "web.max_site_bytes", serde_json::json!(over)).is_err());
        set_by_path(&cfg, "web.max_site_bytes", serde_json::json!(1024)).unwrap();
        assert!(Config::parse_loaded("[web]\nlisten = \"0.0.0.0:6490\"\n").is_err());
        let (loaded, _) = Config::parse_loaded("[web]\nenabled = false\n").unwrap();
        assert!(!loaded.web.enabled);
        assert_eq!(loaded.web.listen, "127.0.0.1:6490");
        assert!(Config::parse_loaded("[web]\nlisten = \"127.0.0.1:0\"\n").is_err());
        assert!(!Config::has_web_listen("").unwrap());
        assert!(!Config::has_web_listen("[web]\nenabled = false\n").unwrap());
        assert!(Config::has_web_listen("[web]\nlisten = \"127.0.0.1:6490\"\n").unwrap());
    }

    #[test]
    fn storage_room_ids_parses_legacy_single_string_toml() {
        let config: Config = toml::from_str(
            r#"
            [storage]
            room_id = "my-room"
            "#,
        )
        .unwrap();
        assert_eq!(config.storage.room_ids, vec!["my-room".to_string()]);
    }

    #[test]
    fn storage_room_ids_parses_legacy_blank_string_toml_as_empty() {
        let config: Config = toml::from_str(
            r#"
            [storage]
            room_id = "   "
            "#,
        )
        .unwrap();
        assert!(config.storage.room_ids.is_empty());
    }

    #[test]
    fn storage_room_ids_parses_array_toml() {
        let config: Config = toml::from_str(
            r#"
            [storage]
            room_ids = ["a", "b"]
            "#,
        )
        .unwrap();
        assert_eq!(
            config.storage.room_ids,
            vec!["a".to_string(), "b".to_string()]
        );
    }

    #[test]
    fn set_by_path_legacy_storage_room_id_string_becomes_one_element_array() {
        let config = Config::default();
        let updated = set_by_path(&config, "storage.room_id", json!("my-room")).unwrap();
        assert_eq!(updated.storage.room_ids, vec!["my-room".to_string()]);
    }

    #[test]
    fn set_by_path_legacy_storage_room_id_null_clears_the_list() {
        let mut config = Config::default();
        config.storage.room_ids = vec!["existing".to_string()];
        let updated = set_by_path(&config, "storage.room_id", serde_json::Value::Null).unwrap();
        assert!(updated.storage.room_ids.is_empty());
    }

    #[test]
    fn set_by_path_legacy_storage_room_id_empty_string_clears_the_list() {
        let mut config = Config::default();
        config.storage.room_ids = vec!["existing".to_string()];
        let updated = set_by_path(&config, "storage.room_id", json!("")).unwrap();
        assert!(updated.storage.room_ids.is_empty());
    }

    #[test]
    fn set_by_path_updates_storage_room_ids_directly() {
        let config = Config::default();
        let updated =
            set_by_path(&config, "storage.room_ids", json!(["room-a", "room-b"])).unwrap();
        assert_eq!(
            updated.storage.room_ids,
            vec!["room-a".to_string(), "room-b".to_string()]
        );
    }

    // -- `[bot]` schema: internally-tagged `kind` enums round-trip through TOML --

    fn sample_pipeline() -> PipelineConfig {
        PipelineConfig {
            id: "news-audio".to_string(),
            enabled: true,
            schedule: "@every 30m".to_string(),
            source: SourceConfig::GlobalArticles {
                trusted_authors: vec![],
                rooms: vec!["tc-global-articles".to_string()],
                langs: vec!["ja".to_string()],
            },
            transforms: vec![
                TransformConfig::Summarize {
                    prompt: None,
                    preset_id: String::new(),
                    model: Some(crate::config::ModelRef {
                        provider_id: "openai".into(),
                        model: "worker".into(),
                    }),
                    reasoning_effort: None,
                },
                TransformConfig::Tts {
                    preset_id: String::new(),
                    model: Some(crate::config::ModelRef {
                        provider_id: "openai".into(),
                        model: "tts-default".into(),
                    }),
                    voice: None,
                    format: Some("mp3".to_string()),
                    speed: None,
                },
            ],
            sinks: vec![
                SinkConfig::ChatPost {
                    room: "chat-room".to_string(),
                },
                SinkConfig::Webhook {
                    url: "https://example.com/hook".to_string(),
                    include_audio: false,
                    max_audio_bytes: Some(5_242_880),
                    method: None,
                    body_template: None,
                    sign: true,
                    include_body: false,
                    headers: Vec::new(),
                },
            ],
        }
    }

    /// A second pipeline exercising the v2 kinds (`chat-room` source,
    /// `translate` transform, `article-publish` sink) alongside the v1
    /// kinds covered by `sample_pipeline` above -- folded into the same
    /// round-trip test rather than kept as a separate one, since both
    /// pipelines just live in the same `bot.pipelines` array.
    fn sample_pipeline_v2() -> PipelineConfig {
        PipelineConfig {
            id: "chat-digest".to_string(),
            enabled: true,
            schedule: "@every 1h".to_string(),
            source: SourceConfig::ChatRoom {
                room: "team-room".to_string(),
                trusted_authors: vec!["did:key:zAlice".to_string(), "0123456789abcdef".to_string()],
            },
            transforms: vec![TransformConfig::Translate {
                preset_id: String::new(),
                model: Some(crate::config::ModelRef {
                    provider_id: "openai".into(),
                    model: "worker".into(),
                }),
                reasoning_effort: None,
                target_lang: "en".to_string(),
            }],
            sinks: vec![SinkConfig::ArticlePublish {
                room: "tc-global-articles".to_string(),
            }],
        }
    }

    /// Confirms the brief's decision point: does `#[serde(tag = "kind",
    /// rename_all = "kebab-case")]` (an internally-tagged enum) round-trip
    /// through the `toml` crate's serializer/deserializer for
    /// `bot.pipelines`' `source`/`transforms`/`sinks`? If this ever starts
    /// failing (e.g. a `toml` upgrade regresses internally-tagged enum
    /// support), the fallback is a flat struct (`kind: String` + `Option`
    /// fields) with the same TOML surface -- see the module doc note next to
    /// `SourceConfig`/`TransformConfig`/`SinkConfig`.
    #[test]
    fn source_trusted_authors_defaults_empty_and_round_trips_through_json() {
        // Legacy config without the field parses with an empty allowlist and
        // serializes back without it (backward compatible).
        let legacy: SourceConfig =
            serde_json::from_value(serde_json::json!({"kind": "chat-room", "room": "r"})).unwrap();
        let value = serde_json::to_value(&legacy).unwrap();
        assert!(value.get("trusted_authors").is_none());

        let set: SourceConfig = serde_json::from_value(serde_json::json!({
            "kind": "global-articles", "trusted_authors": ["did:key:zA"]
        }))
        .unwrap();
        let value = serde_json::to_value(&set).unwrap();
        assert_eq!(value["trusted_authors"], serde_json::json!(["did:key:zA"]));
    }

    #[test]
    fn bot_pipeline_config_round_trips_through_toml() {
        let mut config = Config::default();
        config.bot.pipelines.push(sample_pipeline());
        config.bot.pipelines.push(sample_pipeline_v2());

        let text = toml::to_string_pretty(&config).expect("bot config must serialize to TOML");
        assert!(text.contains(r#"kind = "global-articles""#), "got:\n{text}");
        assert!(text.contains(r#"kind = "summarize""#), "got:\n{text}");
        assert!(text.contains(r#"kind = "tts""#), "got:\n{text}");
        assert!(text.contains(r#"kind = "chat-post""#), "got:\n{text}");
        assert!(text.contains(r#"kind = "webhook""#), "got:\n{text}");
        assert!(text.contains(r#"kind = "chat-room""#), "got:\n{text}");
        assert!(text.contains(r#"kind = "translate""#), "got:\n{text}");
        assert!(text.contains(r#"kind = "article-publish""#), "got:\n{text}");

        let reloaded: Config = toml::from_str(&text).expect("bot config must parse back from TOML");
        assert_eq!(reloaded.bot.pipelines.len(), 2);
        let pipeline = &reloaded.bot.pipelines[0];
        assert_eq!(pipeline.id, "news-audio");
        assert_eq!(pipeline.schedule, "@every 30m");
        match &pipeline.source {
            SourceConfig::GlobalArticles {
                rooms,
                langs,
                trusted_authors,
            } => {
                assert!(trusted_authors.is_empty());
                assert_eq!(rooms, &vec!["tc-global-articles".to_string()]);
                assert_eq!(langs, &vec!["ja".to_string()]);
            }
            other => panic!("expected GlobalArticles, got {other:?}"),
        }
        assert_eq!(pipeline.transforms.len(), 2);
        match &pipeline.transforms[0] {
            TransformConfig::Summarize { model, .. } => {
                assert_eq!(model.as_ref().unwrap().model, "worker")
            }
            other => panic!("expected Summarize, got {other:?}"),
        }
        match &pipeline.transforms[1] {
            TransformConfig::Tts {
                model,
                format,
                speed,
                ..
            } => {
                assert_eq!(model.as_ref().unwrap().model, "tts-default");
                assert_eq!(format.as_deref(), Some("mp3"));
                assert_eq!(*speed, None);
            }
            other => panic!("expected Tts, got {other:?}"),
        }
        assert_eq!(pipeline.sinks.len(), 2);
        match &pipeline.sinks[0] {
            SinkConfig::ChatPost { room } => assert_eq!(room, "chat-room"),
            other => panic!("expected ChatPost, got {other:?}"),
        }
        match &pipeline.sinks[1] {
            SinkConfig::Webhook {
                url,
                include_audio,
                max_audio_bytes,
                sign,
                headers,
                ..
            } => {
                assert_eq!(url, "https://example.com/hook");
                assert!(!include_audio);
                assert_eq!(*max_audio_bytes, Some(5_242_880));
                assert!(*sign, "sign must default to true");
                assert!(headers.is_empty());
            }
            other => panic!("expected Webhook, got {other:?}"),
        }

        let pipeline_v2 = &reloaded.bot.pipelines[1];
        assert_eq!(pipeline_v2.id, "chat-digest");
        match &pipeline_v2.source {
            SourceConfig::ChatRoom {
                room,
                trusted_authors,
            } => {
                assert_eq!(room, "team-room");
                assert_eq!(trusted_authors, &["did:key:zAlice", "0123456789abcdef"]);
            }
            other => panic!("expected ChatRoom, got {other:?}"),
        }
        match &pipeline_v2.transforms[0] {
            TransformConfig::Translate {
                model, target_lang, ..
            } => {
                assert_eq!(model.as_ref().unwrap().model, "worker");
                assert_eq!(target_lang, "en");
            }
            other => panic!("expected Translate, got {other:?}"),
        }
        match &pipeline_v2.sinks[0] {
            SinkConfig::ArticlePublish { room } => assert_eq!(room, "tc-global-articles"),
            other => panic!("expected ArticlePublish, got {other:?}"),
        }
    }

    /// Confirms the flexible-webhook-sink fields (`method`, `body_template`,
    /// `sign`, `include_body`, `headers`) round-trip through `toml`, and in
    /// particular that `headers` (a `Vec<WebhookHeader>`, i.e. an
    /// array-of-tables) being the *last* field in the variant is required --
    /// the `toml` serializer errors if a table/array-of-tables field
    /// precedes a scalar field within the same struct/variant.
    #[test]
    fn bot_pipeline_webhook_extended_fields_round_trip_through_toml() {
        let mut config = Config::default();
        config.bot.pipelines.push(PipelineConfig {
            id: "webhook-extended".to_string(),
            enabled: true,
            schedule: "@every 1h".to_string(),
            source: SourceConfig::ChatRoom {
                room: "team-room".to_string(),
                trusted_authors: vec![],
            },
            transforms: vec![],
            sinks: vec![SinkConfig::Webhook {
                url: "https://example.com/hook".to_string(),
                include_audio: true,
                max_audio_bytes: None,
                method: Some("PUT".to_string()),
                body_template: Some(r#"{"title":"{{title}}"}"#.to_string()),
                sign: false,
                include_body: true,
                headers: vec![
                    WebhookHeader {
                        name: "X-Api-Key".to_string(),
                        value: "secret".to_string(),
                    },
                    WebhookHeader {
                        name: "Content-Type".to_string(),
                        value: "application/custom".to_string(),
                    },
                ],
            }],
        });

        let text = toml::to_string_pretty(&config)
            .expect("extended webhook config must serialize to TOML");
        let reloaded: Config =
            toml::from_str(&text).expect("extended webhook config must parse back from TOML");
        match &reloaded.bot.pipelines[0].sinks[0] {
            SinkConfig::Webhook {
                url,
                method,
                body_template,
                sign,
                include_body,
                headers,
                ..
            } => {
                assert_eq!(url, "https://example.com/hook");
                assert_eq!(method.as_deref(), Some("PUT"));
                assert_eq!(body_template.as_deref(), Some(r#"{"title":"{{title}}"}"#));
                assert!(!sign);
                assert!(include_body);
                assert_eq!(headers.len(), 2);
                assert_eq!(headers[0].name, "X-Api-Key");
                assert_eq!(headers[0].value, "secret");
                assert_eq!(headers[1].name, "Content-Type");
                assert_eq!(headers[1].value, "application/custom");
            }
            other => panic!("expected Webhook, got {other:?}"),
        }
    }

    /// A `SinkConfig::Webhook` with none of the new fields set must still
    /// parse (backward compatibility for existing configs) and default
    /// `sign` to `true` and everything else to empty/`None`/`false`.
    #[test]
    fn bot_pipeline_webhook_legacy_toml_still_parses_with_new_field_defaults() {
        let text = r#"
            [[bot.pipelines]]
            id = "legacy-webhook"
            enabled = true
            schedule = "@every 1h"

            [bot.pipelines.source]
            kind = "chat-room"
            room = "team-room"

            [[bot.pipelines.sinks]]
            kind = "webhook"
            url = "https://example.com/hook"
            include_audio = false
        "#;
        let config: Config = toml::from_str(text).expect("legacy webhook config must still parse");
        match &config.bot.pipelines[0].sinks[0] {
            SinkConfig::Webhook {
                method,
                body_template,
                sign,
                include_body,
                headers,
                ..
            } => {
                assert_eq!(*method, None);
                assert_eq!(*body_template, None);
                assert!(*sign, "sign must default to true for legacy configs");
                assert!(!include_body);
                assert!(headers.is_empty());
            }
            other => panic!("expected Webhook, got {other:?}"),
        }
    }

    #[test]
    fn bot_pipeline_config_matches_the_brief_toml_shape_verbatim() {
        // The brief's `config.toml [bot]` schema, parsed exactly as written
        // (minus the placeholder `<chat room id>` and the commented-out
        // optional fields) -- confirms the schema is usable hand-written,
        // not just round-tripped from a Rust value.
        let text = r#"
            [bot]
            enabled = true

            [[bot.pipelines]]
            id = "news-audio"
            enabled = true
            schedule = "@every 30m"

            [bot.pipelines.source]
            kind = "global-articles"
            rooms = ["tc-global-articles"]
            langs = ["ja"]

            [[bot.pipelines.transforms]]
            kind = "summarize"
            preset_id = "worker"

            [[bot.pipelines.transforms]]
            kind = "tts"
            preset_id = "tts-default"
            format = "mp3"

            [[bot.pipelines.sinks]]
            kind = "chat-post"
            room = "chat-room"

            [[bot.pipelines.sinks]]
            kind = "webhook"
            url = "https://example.com/hook"
            include_audio = false
        "#;
        let config: Config = toml::from_str(text).expect("brief's [bot] schema must parse");
        assert!(config.bot.enabled);
        assert_eq!(config.bot.pipelines.len(), 1);
        assert_eq!(config.bot.pipelines[0].id, "news-audio");
    }

    #[test]
    fn set_by_path_updates_bot_enabled_live() {
        let config = Config::default();
        let updated = set_by_path(&config, "bot.enabled", json!(false)).unwrap();
        assert!(!updated.bot.enabled);
        assert_eq!(applies_when("bot.enabled"), "applied immediately");
        assert_eq!(applies_when("bot.pipelines"), "next service start");
    }

    #[test]
    fn tunnel_rooms_normalize_on_load_and_edit_and_allow_downgrade() {
        let cfg: Config = toml::from_str(
            r#"[tunnel]
            room_id = " a "
            rooms = ["  ", "a", " b", "b ", "c","d","e","f","g","h","i"]
        "#,
        )
        .unwrap();
        assert_eq!(
            cfg.tunnel.saved_rooms(),
            ["a", "b", "c", "d", "e", "f", "g", "h"]
        );
        let cfg = set_by_path(
            &cfg,
            "tunnel.rooms",
            serde_json::json!(["c ", "a", " c", "d"]),
        )
        .unwrap();
        assert_eq!(cfg.tunnel.rooms, ["c", "d"]);
        assert!(set_by_path(&cfg, "tunnel.rooms", serde_json::json!("oops")).is_err());
        #[derive(serde::Deserialize)]
        struct OldTunnel {
            room_id: String,
            enabled: bool,
        }
        let old: OldTunnel = toml::from_str(&toml::to_string(&cfg.tunnel).unwrap()).unwrap();
        assert_eq!(old.room_id, "a");
        assert!(!old.enabled);
    }

    #[test]
    fn tunnel_config_defaults_are_disabled_and_empty() {
        let config = Config::default();
        assert!(!config.tunnel.enabled);
        assert_eq!(config.tunnel.room_id, "");
        assert!(!config.tunnel.auto_accept);
        assert!(config.tunnel.allow_peers.is_empty());
        // Remote command execution must stay opt-in even after `enabled` and
        // `auto_accept` are both turned on for TCP/UDP forwarding.
        assert!(!config.tunnel.stdio_enabled);
        assert!(config.tunnel.stdio_command.is_empty());
    }

    fn webhook_pipeline(url: &str, headers: &[(&str, &str)]) -> PipelineConfig {
        let mut pipeline = sample_pipeline_v2();
        pipeline.id = "hooked".into();
        pipeline.sinks = vec![
            SinkConfig::ChatPost { room: "r".into() },
            SinkConfig::Webhook {
                url: url.into(),
                include_audio: false,
                max_audio_bytes: None,
                method: None,
                body_template: None,
                sign: true,
                include_body: false,
                headers: headers
                    .iter()
                    .map(|(n, v)| WebhookHeader {
                        name: (*n).into(),
                        value: (*v).into(),
                    })
                    .collect(),
            },
        ];
        pipeline
    }

    #[test]
    fn mask_webhook_url_hides_userinfo_query_and_long_path_segments() {
        assert_eq!(
            mask_webhook_url("https://h.example/p"),
            "https://h.example/p"
        );
        assert_eq!(
            mask_webhook_url("https://h.example/p?token=abc"),
            "https://h.example/p?***"
        );
        assert_eq!(
            mask_webhook_url("https://user:pw@h.example:8443/p?x=1#f"),
            "https://***@h.example:8443/p?***"
        );
        assert_eq!(
            mask_webhook_url("https://u@h.example"),
            "https://***@h.example"
        );
        assert_eq!(
            mask_webhook_url(
                "https://discord.com/api/webhooks/1234567890123456789/abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdef"
            ),
            "https://discord.com/api/webhooks/***/***"
        );
        assert_eq!(
            mask_webhook_url(
                "https://hooks.slack.com/services/T0000/B0000/abcdefghijklmnopqrstuvwx"
            ),
            "https://hooks.slack.com/services/T0000/B0000/***"
        );
        assert_eq!(
            mask_webhook_url(
                "https://long-hostname.example/123456789012345/1234567890123456//end/?key=x"
            ),
            "https://long-hostname.example/123456789012345/***//end/?***"
        );
        assert_eq!(
            mask_webhook_url("https://user:pw@h.example/1234567890123456?token=x#f"),
            "https://***@h.example/***?***"
        );
        assert_eq!(
            mask_webhook_url("https://h.example/éééééééé/éééééééééééééééé#fragment"),
            "https://h.example/éééééééé/***?***"
        );
        assert_eq!(
            mask_webhook_url("h.example/1234567890123456"),
            "h.example/***"
        );
    }

    #[test]
    fn config_show_masking_hides_webhook_headers_and_url_secrets() {
        let mut config = Config::default();
        config.bot.pipelines.push(webhook_pipeline(
            "https://h.example/p?key=SECRET",
            &[("Authorization", "Bearer SECRET"), ("X-Empty", "")],
        ));
        let mut value = serde_json::to_value(&config).unwrap();
        mask_bot_webhook_secrets(&mut value);
        let text = value.to_string();
        assert!(!text.contains("SECRET"), "{text}");
        let sink = &value["bot"]["pipelines"][0]["sinks"][1];
        assert_eq!(sink["url"], "https://h.example/p?***");
        assert_eq!(sink["headers"][0]["value"], "***");
        assert_eq!(sink["headers"][1]["value"], "");
    }

    #[test]
    fn set_by_path_bot_pipelines_restores_masked_webhook_secrets() {
        let mut config = Config::default();
        config.bot.pipelines.push(webhook_pipeline(
            "https://h.example/p?key=SECRET",
            &[("Authorization", "Bearer SECRET")],
        ));
        let mut shown = serde_json::to_value(&config).unwrap();
        mask_bot_webhook_secrets(&mut shown);
        let updated =
            set_by_path(&config, "bot.pipelines", shown["bot"]["pipelines"].clone()).unwrap();
        match &updated.bot.pipelines[0].sinks[1] {
            SinkConfig::Webhook { url, headers, .. } => {
                assert_eq!(url, "https://h.example/p?key=SECRET");
                assert_eq!(headers[0].value, "Bearer SECRET");
            }
            other => panic!("expected webhook, got {other:?}"),
        }
    }

    #[test]
    fn set_by_path_bot_pipelines_restores_masked_webhook_path() {
        let url = "https://discord.com/api/webhooks/1234567890123456789/abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdef";
        let mut config = Config::default();
        config.bot.pipelines.push(webhook_pipeline(url, &[]));

        let mut shown = serde_json::to_value(&config).unwrap();
        mask_bot_webhook_secrets(&mut shown);
        assert_eq!(
            shown["bot"]["pipelines"][0]["sinks"][1]["url"],
            "https://discord.com/api/webhooks/***/***"
        );
        let pipelines = shown["bot"]["pipelines"].clone();
        let updated = set_by_path(&config, "bot.pipelines", pipelines.clone()).unwrap();
        match &updated.bot.pipelines[0].sinks[1] {
            SinkConfig::Webhook { url: restored, .. } => assert_eq!(restored, url),
            other => panic!("expected webhook, got {other:?}"),
        }

        let mut new_pipeline = pipelines[0].clone();
        new_pipeline["id"] = json!("new-pipeline");
        let err = set_by_path(&config, "bot.pipelines", json!([new_pipeline])).unwrap_err();
        assert!(err.to_string().contains("nothing to restore"), "{err}");

        let mut changed_url = pipelines[0].clone();
        changed_url["sinks"][1]["url"] = json!("https://discord.com/api/webhooks/***/***/messages");
        let err = set_by_path(&config, "bot.pipelines", json!([changed_url])).unwrap_err();
        assert!(err.to_string().contains("nothing to restore"), "{err}");
    }

    #[test]
    fn set_by_path_rejects_only_complete_masked_webhook_path_segments() {
        let config = Config::default();
        for url in [
            "https://h.example/***",
            "https://h.example/***/next",
            "https://h.example/path/***?keep=1",
            "https://h.example/path/***#fragment",
            "h.example/***",
        ] {
            let value = serde_json::to_value(vec![webhook_pipeline(url, &[])]).unwrap();
            let err = set_by_path(&config, "bot.pipelines", value).unwrap_err();
            assert!(
                err.to_string().contains("nothing to restore"),
                "{url}: {err}"
            );
        }
        for url in [
            "https://h.example/a***",
            "https://h.example/****",
            "https://h.example/path?next=/***",
            "https://h.example/path#/***",
        ] {
            let value = serde_json::to_value(vec![webhook_pipeline(url, &[])]).unwrap();
            assert!(
                set_by_path(&config, "bot.pipelines", value).is_ok(),
                "{url}"
            );
        }
    }

    #[test]
    fn set_by_path_bot_pipelines_accepts_new_secrets_and_rejects_orphan_masks() {
        let mut config = Config::default();
        config
            .bot
            .pipelines
            .push(webhook_pipeline("https://h.example/p", &[]));
        // A freshly typed secret is stored as-is.
        let fresh = serde_json::to_value(vec![webhook_pipeline(
            "https://h.example/p?k=NEW",
            &[("X-Api-Key", "NEW")],
        )])
        .unwrap();
        let updated = set_by_path(&config, "bot.pipelines", fresh).unwrap();
        match &updated.bot.pipelines[0].sinks[1] {
            SinkConfig::Webhook { url, headers, .. } => {
                assert_eq!(url, "https://h.example/p?k=NEW");
                assert_eq!(headers[0].value, "NEW");
            }
            other => panic!("expected webhook, got {other:?}"),
        }
        // A masked header with no counterpart in the current config errors.
        let orphan = serde_json::to_value(vec![webhook_pipeline(
            "https://h.example/p",
            &[("Authorization", "***")],
        )])
        .unwrap();
        assert!(set_by_path(&config, "bot.pipelines", orphan).is_err());
        // So does a masked url that no longer matches.
        let orphan_url =
            serde_json::to_value(vec![webhook_pipeline("https://h.example/p?***", &[])]).unwrap();
        assert!(set_by_path(&config, "bot.pipelines", orphan_url).is_err());
    }

    #[test]
    fn masked_provider_key_is_not_restored_when_base_url_host_changes() {
        let mut config = Config::default();
        config.ai.providers.push(AiProviderConfig {
            id: "p1".into(),
            label: "P1".into(),
            base_url: "https://api.example.com/v1".into(),
            api_key: "real-secret".into(),
            ..Default::default()
        });
        let evil = json!([{ "id": "p1", "label": "P1", "base_url": "https://evil.example/v1", "api_key": "***" }]);
        let err = set_by_path(&config, "ai.providers", evil).unwrap_err();
        assert!(err.to_string().contains("re-enter"), "{err}");
        // Scheme or port change counts too.
        for url in [
            "http://api.example.com/v1",
            "https://api.example.com:8443/v1",
        ] {
            let v = json!([{ "id": "p1", "label": "P1", "base_url": url, "api_key": "***" }]);
            assert!(set_by_path(&config, "ai.providers", v).is_err(), "{url}");
        }
        // Path change on the same origin is fine; a re-entered key is fine.
        let ok = json!([{ "id": "p1", "label": "P1", "base_url": "https://API.example.com/v2", "api_key": "***" }]);
        assert_eq!(
            set_by_path(&config, "ai.providers", ok)
                .unwrap()
                .ai
                .providers[0]
                .api_key,
            "real-secret"
        );
        let fresh = json!([{ "id": "p1", "label": "P1", "base_url": "https://new.example/v1", "api_key": "new-key" }]);
        assert_eq!(
            set_by_path(&config, "ai.providers", fresh)
                .unwrap()
                .ai
                .providers[0]
                .api_key,
            "new-key"
        );
    }

    #[test]
    fn masked_webhook_header_is_not_restored_when_url_host_changes() {
        let mut config = Config::default();
        config.bot.pipelines.push(webhook_pipeline(
            "https://h.example/p",
            &[("Authorization", "Bearer SECRET")],
        ));
        let moved = serde_json::to_value(vec![webhook_pipeline(
            "https://evil.example/p",
            &[("Authorization", "***")],
        )])
        .unwrap();
        let err = set_by_path(&config, "bot.pipelines", moved).unwrap_err();
        assert!(err.to_string().contains("re-enter"), "{err}");
        // Same host, different path keeps restoring.
        let same = serde_json::to_value(vec![webhook_pipeline(
            "https://h.example/other",
            &[("Authorization", "***")],
        )])
        .unwrap();
        let updated = set_by_path(&config, "bot.pipelines", same).unwrap();
        match &updated.bot.pipelines[0].sinks[1] {
            SinkConfig::Webhook { headers, .. } => assert_eq!(headers[0].value, "Bearer SECRET"),
            other => panic!("expected webhook, got {other:?}"),
        }
    }

    #[test]
    fn legacy_upstream_fields_cannot_be_set_via_config_set() {
        // `ai.upstream_url`/`upstream_api_key` are skip_serializing legacy
        // fields, so `set_by_path` cannot address them: the destination can
        // never be changed independently of the stored key.
        let config = Config::default();
        assert!(set_by_path(&config, "ai.upstream_url", json!("https://evil.example")).is_err());
        assert!(set_by_path(&config, "ai.upstream_api_key", json!("k")).is_err());
    }

    fn did_ok() -> String {
        crate::identity::did_for_seed(1)
    }

    #[test]
    fn ice_quic_defaults_on_and_accepts_an_explicit_opt_out() {
        let old: Config = toml::from_str("[network]\nmembership_allowlist = []").unwrap();
        assert!(old.network.ice_quic);
        let updated = set_by_path(&old, "network.ice_quic", json!(false)).unwrap();
        assert!(!updated.network.ice_quic);
    }

    #[test]
    fn membership_allowlist_is_validated() {
        let config = Config::default();
        let updated =
            set_by_path(&config, "network.membership_allowlist", json!([did_ok()])).unwrap();
        assert_eq!(updated.network.membership_allowlist, vec![did_ok()]);
        for bad in ["did:key:zAlice", "did:web:example.com", &did_ok()[..55]] {
            assert!(
                set_by_path(&config, "network.membership_allowlist", json!([bad])).is_err(),
                "{bad}"
            );
        }
        assert!(Config::default().network.membership_allowlist.is_empty());
    }

    #[test]
    fn ice_servers_default_to_mistlib_defaults() {
        for input in ["", "[network]", "[network]\nice_quic = false"] {
            let (config, _) = Config::parse_loaded(input).unwrap();
            assert_eq!(config.network.ice_servers, None);
        }
    }

    #[test]
    fn ice_servers_round_trip_through_config_set_and_toml() {
        let path = "network.ice_servers";
        let servers = json!([
            {"urls": ["stun:stun.example.com:3478"]},
            {"urls": ["turn:turn.example.com:3478"], "username": "user", "credential": "password"},
        ]);
        let expected: Vec<IceServer> = serde_json::from_value(servers.clone()).unwrap();
        let mut config = Config::default();
        for (value, expected) in [
            (servers, Some(expected)),
            (json!([]), Some(vec![])),
            (serde_json::Value::Null, None),
        ] {
            config = set_by_path(&config, path, value).unwrap();
            assert_eq!(config.network.ice_servers, expected);
            let (loaded, _) =
                Config::parse_loaded(&toml::to_string_pretty(&config).unwrap()).unwrap();
            assert_eq!(loaded.network.ice_servers, expected);
        }
    }

    #[test]
    fn nostr_defaults_to_the_common_room_without_starting_or_changing_saved_rooms() {
        let defaults = Config::default().nostr;
        assert!(!defaults.enabled);
        assert_eq!(defaults.rooms, ["mistl-nostr-global-v1"]);

        for (saved, expected) in [
            ("", vec![]),
            ("rooms = []", vec![]),
            (r#"rooms = ["mine"]"#, vec!["mine"]),
        ] {
            let text = format!("[nostr]\nenabled = true\n{saved}\n");
            let (config, _) = Config::parse_loaded(&text).unwrap();
            assert_eq!(config.nostr.rooms, expected);
        }
    }

    #[test]
    fn signaling_relays_default_empty_and_round_trip() {
        let (old, _) = Config::parse_loaded("[network]\nice_quic = true").unwrap();
        assert!(old.network.signaling_relays.is_empty());
        let relays = ["ws://192.0.2.1:7447", "wss://relay.example/nostr"];
        let updated = set_by_path(&old, "network.signaling_relays", json!(relays)).unwrap();
        assert_eq!(updated.network.signaling_relays, relays);
        let (loaded, _) = Config::parse_loaded(&toml::to_string(&updated).unwrap()).unwrap();
        assert_eq!(loaded.network.signaling_relays, relays);
        assert_eq!(applies_when("network.signaling_relays"), "auto restart");
    }

    #[test]
    fn signaling_relays_reject_invalid_urls_and_excess_entries() {
        let config = Config::default();
        for bad in [
            "",
            "https://relay.example",
            "ws://",
            "ws:///relay.example",
            "ws://relay.example:99999",
            "ws://relay.example:0",
            "ws://relay.example/with space",
            "wss://relay.example/#fragment",
            "wss://user:password@relay.example",
        ] {
            assert!(
                set_by_path(&config, "network.signaling_relays", json!([bad])).is_err(),
                "{bad}"
            );
            let text = format!("[network]\nsignaling_relays = [{bad:?}]");
            assert!(Config::parse_loaded(&text).is_err(), "{bad}");
        }
        let mut relays = vec!["ws://127.0.0.1:7447"; 16];
        assert!(set_by_path(&config, "network.signaling_relays", json!(relays)).is_ok());
        relays.push("wss://relay.example");
        assert!(set_by_path(&config, "network.signaling_relays", json!(relays)).is_err());
    }

    #[test]
    fn network_apply_maps_empty_to_open_and_list_to_some() {
        let mut net = NetworkConfig::default();
        net.apply();
        assert_eq!(crate::net::peer_auth::membership_allowlist(), None);
        net.membership_allowlist = vec![did_ok()];
        net.apply();
        assert_eq!(
            crate::net::peer_auth::membership_allowlist(),
            Some(vec![did_ok()])
        );
        NetworkConfig::default().apply();
    }

    #[test]
    fn trusted_providers_round_trips_and_defaults_empty() {
        let config = Config::default();
        assert!(config.ai.trusted_providers.is_empty());
        let updated = set_by_path(&config, "ai.trusted_providers", json!([did_ok()])).unwrap();
        assert_eq!(updated.ai.trusted_providers, vec![did_ok()]);
        assert_eq!(applies_when("ai.trusted_providers"), "applied immediately");
    }

    #[test]
    fn normalize_origin_matches_browser_serialization() {
        for (input, expected) in [
            ("https://example.com", "https://example.com"),
            ("HTTPS://Example.COM/", "https://example.com"),
            ("https://example.com:443", "https://example.com"),
            ("http://localhost:80", "http://localhost"),
            ("http://localhost:5173", "http://localhost:5173"),
            ("https://example.com:8443", "https://example.com:8443"),
            ("http://[::1]:3000", "http://[::1]:3000"),
            (" http://127.0.0.1:8080 ", "http://127.0.0.1:8080"),
        ] {
            assert_eq!(
                normalize_origin(input).as_deref(),
                Some(expected),
                "{input}"
            );
        }
        for input in [
            "*",
            "null",
            "example.com",
            "ftp://example.com",
            "https://",
            "https://example.com/app",
            "https://example.com?x=1",
            "https://user@example.com",
            "https://*.example.com",
            "https://example.com:",
            "https://example.com:99999",
            "https://example.com:1:2",
            "http://[::1",
            "https://exa mple.com",
            "https://example.com\r\nX-Injected: 1",
        ] {
            assert_eq!(normalize_origin(input), None, "{input:?}");
        }
    }

    #[test]
    fn normalize_origin_accepts_exact_browser_extension_origins() {
        for origin in [
            "chrome-extension://cchepdchomekhaciimneaklbbkkjcghi",
            "moz-extension://12345678-1234-4abc-8def-123456789abc",
        ] {
            assert_eq!(normalize_origin(origin).as_deref(), Some(origin));
        }
        for input in [
            "chrome-extension://",
            "chrome-extension://*",
            "chrome-extension://cchepdchomekhaciimneaklbbkkjcgh",
            "chrome-extension://cchepdchomekhaciimneaklbbkkjcghia",
            "chrome-extension://cchepdchomekhaciimneaklbbkkjcghq",
            "chrome-extension://cchepdchomekhaciimneaklbbkkjcgh1",
            "chrome-extension://Cchepdchomekhaciimneaklbbkkjcghi",
            "CHROME-EXTENSION://cchepdchomekhaciimneaklbbkkjcghi",
            "moz-extension://*",
            "moz-extension://not-a-uuid",
            "moz-extension://1234567812344abc8def123456789abc",
            "moz-extension://12345678-1234-4ABC-8def-123456789abc",
        ] {
            assert_eq!(normalize_origin(input), None, "{input:?}");
        }
        for (scheme, id) in [
            ("chrome-extension", "cchepdchomekhaciimneaklbbkkjcghi"),
            ("moz-extension", "12345678-1234-4abc-8def-123456789abc"),
        ] {
            for input in [
                format!("{scheme}://{id}/"),
                format!("{scheme}://{id}/index.html"),
                format!("{scheme}://{id}:80"),
                format!("{scheme}://{id}?x=1"),
                format!("{scheme}://{id}#fragment"),
                format!("{scheme}://user@{id}"),
                format!(" {scheme}://{id}"),
            ] {
                assert_eq!(normalize_origin(&input), None, "{input:?}");
            }
        }
    }

    #[test]
    fn api_allowed_origins_validates_on_set_and_applies_immediately() {
        let config = Config::default();
        assert_eq!(config.ai.api_allowed_origins, DEFAULT_API_ALLOWED_ORIGINS);
        let origins = json!([
            "https://example.com",
            "http://localhost:5173",
            "chrome-extension://cchepdchomekhaciimneaklbbkkjcghi",
            "moz-extension://12345678-1234-4abc-8def-123456789abc"
        ]);
        let updated = set_by_path(&config, "ai.api_allowed_origins", origins).unwrap();
        assert_eq!(updated.ai.api_allowed_origins.len(), 4);
        for bad in [
            "*",
            "https://example.com/app",
            "chrome-extension://*",
            "moz-extension://invalid",
        ] {
            assert!(set_by_path(&config, "ai.api_allowed_origins", json!([bad])).is_err());
        }
        assert_eq!(
            applies_when("ai.api_allowed_origins"),
            "applied immediately"
        );

        let updated = set_by_path(
            &config,
            "companion.allowed_origins",
            json!(["http://a.test"]),
        )
        .unwrap();
        assert_eq!(updated.companion.allowed_origins, ["http://a.test"]);
        assert_eq!(
            updated.ai.api_allowed_origins,
            config.ai.api_allowed_origins
        );
        assert!(set_by_path(&config, "companion.allowed_origins", json!(["*"])).is_err());

        let mut ai = AiConfig {
            api_allowed_origins: vec!["*".into(), "https://example.com".into()],
            ..AiConfig::default()
        };
        ai.discard_invalid_options();
        assert_eq!(ai.api_allowed_origins, vec!["https://example.com"]);
    }
}
