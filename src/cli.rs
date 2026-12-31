use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::io::IsTerminal;
use std::time::{Duration, Instant};

use crate::daemon;
use crate::tunnel::forward_args;

#[derive(Parser)]
#[command(
    name = "mistl",
    version,
    long_version = concat!(env!("CARGO_PKG_VERSION"), " ", env!("MISTL_CHANNEL"), "\nbuild ", env!("MISTL_BUILD_ID")),
    about = "MISTL - unified P2P daemon: identity, storage, VRChat screen share, tc-chat relay, AI network",
    after_help = concat!("Running `mistl` with no arguments opens the web dashboard \
                  (starts the daemon if needed) -- double-clicking mistl.exe does the same.\n\
                  External connections start OFF; turn them on with `mistl network on`.\n\
                  New here? First-run guide: https://github.com/tik-choco/mistl/blob/", env!("MISTL_DOCS_REF"), "/docs/first-run.md")
)]
pub struct Cli {
    /// Isolated instance name (development builds default to this worktree).
    #[arg(long, global = true)]
    pub instance: Option<String>,
    /// Alternate state root; channel and instance are always appended.
    #[arg(long, global = true)]
    pub state_dir: Option<std::path::PathBuf>,
    /// Do not create a Windows notification-area icon.
    #[arg(long, global = true)]
    pub no_tray: bool,
    /// Omitted -> open the web dashboard.
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum AgentnetAction {
    /// Show the configured and joined networks
    Status {
        #[arg(long)]
        net: Option<String>,
    },
    /// List discovered agent cards
    Peers {
        #[arg(long)]
        net: Option<String>,
    },
    /// List recent locally recorded agreements
    Agreements {
        #[arg(long)]
        net: Option<String>,
        /// Maximum number of agreements to return (default 20)
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Verify one JSON agreement record offline
    VerifyAgreement { file: std::path::PathBuf },
    /// Offer a task and wait for its result
    Call {
        cap: String,
        /// JSON input, or a plain string
        input: String,
        /// Provider did:key (otherwise discover by capability)
        #[arg(long)]
        to: Option<String>,
        /// Overall task timeout in seconds (default 30, maximum 60)
        #[arg(long)]
        timeout: Option<u64>,
        /// Network ID (defaults to global)
        #[arg(long)]
        net: Option<String>,
    },
    /// Publish data to subscribers of a topic
    Publish {
        topic: String,
        /// JSON data, or a plain string
        data: String,
        /// Network ID (defaults to global)
        #[arg(long)]
        net: Option<String>,
    },
    /// Subscribe to a topic or wildcard pattern
    Subscribe {
        topic: String,
        /// Network ID (defaults to global)
        #[arg(long)]
        net: Option<String>,
    },
    /// Read one queued publication as a JSON line
    Poll {
        /// Topic or pattern used to subscribe
        topic: String,
        /// Network ID (defaults to global)
        #[arg(long)]
        net: Option<String>,
        /// Seconds to wait for a publication (default 0, maximum 30)
        #[arg(long, value_name = "SECONDS", default_value_t = 0)]
        wait: u64,
    },
    /// Manage persistent webhooks for topic publications
    Hook {
        #[command(subcommand)]
        action: AgentnetHookAction,
    },
    /// Manage private networks
    Net {
        #[command(subcommand)]
        action: AgentnetNetAction,
    },
}

#[derive(Subcommand)]
pub enum AgentnetHookAction {
    /// Register an HTTP(S) callback and return its signing secret once
    Add {
        pattern: String,
        #[arg(long)]
        url: String,
        /// Network ID (defaults to global)
        #[arg(long)]
        net: Option<String>,
    },
    /// List registered hooks without their signing secrets
    Ls {
        /// Filter by network ID (defaults to all networks)
        #[arg(long)]
        net: Option<String>,
    },
    /// Remove a hook by ID
    Rm { id: String },
}

#[derive(Subcommand)]
pub enum AgentnetNetAction {
    /// Create a private network
    Create { name: String },
    /// Issue a DID-bound invite
    Invite {
        net: String,
        #[arg(long)]
        did: String,
        /// Credential lifetime in seconds (defaults to 30 days)
        #[arg(long)]
        ttl: Option<u64>,
        /// Invite an administrator (owner only)
        #[arg(long, default_value = "member", value_parser = ["member", "admin"])]
        role: String,
    },
    /// Join with an invite string
    Join { invite: String },
    /// Leave a private network and remove its local state
    Leave { net: String },
    /// Revoke a member DID or credential ID
    Revoke { net: String, did: String },
    /// List saved private networks
    List,
    /// Read or update this daemon's task acceptance policy for a private network
    Policy {
        net: String,
        #[arg(long, value_parser = ["members", "allowlist", "off"])]
        accept: Option<String>,
        #[arg(long, value_delimiter = ',', conflicts_with = "clear_allow")]
        allow: Vec<String>,
        #[arg(long, value_delimiter = ',', conflicts_with = "clear_deny")]
        deny: Vec<String>,
        #[arg(long)]
        clear_allow: bool,
        #[arg(long)]
        clear_deny: bool,
    },
}

#[derive(Subcommand)]
pub enum Command {
    /// Allow/block external connections, persistently across PC restarts.
    Network {
        #[command(subcommand)]
        action: NetworkAction,
    },
    /// Show the identity of this binary without starting a daemon.
    BuildInfo,
    /// Connect an MCP client to the running daemon over stdio.
    Mcp {
        #[command(subcommand)]
        action: Option<McpAction>,
    },
    /// Manage the background daemon
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// User profile management
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
    /// DID / key management
    Key {
        #[command(subcommand)]
        action: KeyAction,
    },
    /// Sign a file with mistsign, as this identity (writes FILE.tcsig)
    ///
    /// Runs `mistsign sign ARGS...`: mistl does not sign files itself.
    /// mistsign is a separate CLI. Install the build that works with this
    /// mistl: `go install
    /// github.com/tik-choco/tc-sign/cmd/mistsign@489c12a126e9`. Run `mistsign
    /// key generate` and `mistl key link-mistsign` once so its signatures carry
    /// a delegation from this identity. Options: see `mistsign help`.
    Sign {
        /// Arguments passed to `mistsign sign` (options, then the file)
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// Verify a `.tcsig` file signature with mistsign (offline)
    ///
    /// Runs `mistsign verify ARGS...`. Exit 0 valid, 2 invalid, 1 error.
    /// `--expect <DID from mistl key did>` requires the signer to be this
    /// identity (directly or through a delegation). Options: see `mistsign
    /// help`.
    Verify {
        /// Arguments passed to `mistsign verify` (options, then the file or
        /// its signature)
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// Content storage
    Store {
        /// Print machine-readable JSON instead of tc-storage-cli-style
        /// human-readable text
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        action: StoreAction,
    },
    /// RTSP screen sharing (VRChat video player compatible)
    Stream {
        #[command(subcommand)]
        action: StreamAction,
    },
    /// tc-chat relay: a standing relay/bot for configured tc-chat rooms, so
    /// chat messages keep arriving even without a tc-chat browser tab open.
    Chat {
        #[command(subcommand)]
        action: ChatAction,
    },
    /// Durable encrypted checkpoint escrow
    Escrow {
        #[command(subcommand)]
        action: EscrowAction,
    },
    /// Manage peer access, API tokens, capabilities, and usage limits
    Authz {
        /// Print JSON (token and capability creation print their values alone)
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        action: AuthzAction,
    },
    /// P2P AI network: consume or provide LLM inference (mistai compatible)
    Ai {
        #[command(subcommand)]
        action: AiAction,
    },
    /// Local AI: download a pinned model and engine, and chat on this machine
    ///
    /// `mistl lm run qwen3` is enough to start: the first run downloads a
    /// small model and llama.cpp, checks both against hashes built into this
    /// binary, and answers on the CPU. Nothing is shared with peers.
    Lm(mistlm::LmArgs),
    /// Job scheduler: run commands on a cron or interval schedule
    ///
    /// While external connections are OFF (the default for a new instance)
    /// you can still add, change, remove, enable/disable and list jobs, and
    /// view run logs and upcoming times. Jobs do not run, neither on schedule
    /// nor with `sched run`: a job is an arbitrary shell command, so mistl
    /// cannot tell whether it connects externally. `mistl network on`
    /// restarts the daemon and each enabled job's next run is computed from
    /// that moment, so times that passed while OFF are skipped, not made up.
    Sched {
        #[command(subcommand)]
        action: SchedAction,
    },
    /// Bot pipeline automation: source -> transform(s) -> sink(s) runs on a
    /// schedule (read articles or chat posts, apply model steps, and
    /// deliver to rooms or a webhook). Pipelines are defined in
    /// `config.toml`'s `[bot]` section (`mistl config set bot.pipelines
    /// <json>`) -- there is no add/edit subcommand in v1.
    Bot {
        #[command(subcommand)]
        action: BotAction,
    },
    /// Nostr relay: manage the listener and query stored events
    Nostr {
        #[command(subcommand)]
        action: NostrAction,
    },
    /// WebRTC P2P tunnel: TCP/UDP port forwarding and a stdio-command bridge
    /// to a peer over a mistlib room (ported from the standalone `p2p`
    /// tool). `serve`/`connect` add forwards directly (you already know you
    /// want them); `approve`/`deny` and `accept`/`reject` answer the two
    /// independent prompts a session can raise (an incoming connection
    /// through a forward you're serving, and a peer asking *you* to forward
    /// one of your own targets for them).
    Tunnel {
        #[command(subcommand)]
        action: TunnelAction,
    },
    /// Manage QEMU virtual machines and connect to their SSH server
    Vm {
        /// Print JSON for VM management commands
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        action: VmAction,
    },
    /// Upload a static Web App / Web Game folder; anyone with mistl can play
    /// it at the printed http://<site>.localhost URL (same as `web publish`)
    Upload {
        /// Folder with the built site (must contain the entry file)
        dir: String,
        /// Site name (default: the folder name, or its parent for dist/build/...)
        #[arg(long)]
        name: Option<String>,
        /// Entry file (default: index.html)
        #[arg(long)]
        entry: Option<String>,
        /// Single-page app: unknown extension-less paths serve the entry file
        #[arg(long)]
        spa: bool,
        /// Send COOP/COEP headers (SharedArrayBuffer; default: on for Godot exports)
        #[arg(long, conflicts_with = "no_coi")]
        coi: bool,
        /// Never send COOP/COEP headers
        #[arg(long)]
        no_coi: bool,
        /// Show what would be uploaded without storing anything
        #[arg(long)]
        dry_run: bool,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Static web sites hosted over p2p and served on localhost
    Web {
        /// Print JSON
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        action: WebAction,
    },
    /// Natural-language agent (TUI) that runs mistl commands and workspace
    /// tools, using the AI network through the local API
    Agent(crate::agent::AgentArgs),
    /// Bulletin board and task list for agents
    Board(crate::board::cli::BoardArgs),
    /// Manage companions and their paired devices
    Companion(crate::companion::cli::CompanionArgs),
    /// Discover and call agents on global or private networks
    Agentnet {
        #[command(subcommand)]
        action: AgentnetAction,
    },
    /// Open the web dashboard in the default browser (starts the daemon if needed)
    Ui,
    /// Show a combined status overview (daemon, stream, AI)
    Status {
        /// Show a compact JSON summary without dashboard credentials.
        #[arg(long)]
        brief: bool,
    },
    /// Check one daemon feature on its own (exits non-zero if the check fails)
    Diag {
        #[command(subcommand)]
        action: DiagAction,
    },
    /// Show or change configuration (applies without editing config.toml)
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Check for and install updates from GitHub Releases
    Update {
        #[command(subcommand)]
        action: Option<UpdateAction>,
    },
    /// Install mistl into a fixed per-user location (%LOCALAPPDATA%\Programs\mistl on Windows, ~/.local/bin elsewhere)
    Install {
        /// Turn start-on-login off (it is on by default; the choice is remembered)
        #[arg(long)]
        no_autostart: bool,
        /// Do not add the install dir to the user's PATH
        #[arg(long)]
        no_path: bool,
    },
    /// Remove the per-user install, Start Menu shortcut, and autostart entry
    Uninstall,
    /// Manage start-on-login (launches the daemon headless at login)
    Autostart {
        #[command(subcommand)]
        action: AutostartAction,
    },
    /// Manage the user PATH entry that makes `mistl` available in every
    /// new terminal (Windows; on Unix only checks ~/.local/bin)
    Path {
        #[command(subcommand)]
        action: PathAction,
    },
}

#[derive(Subcommand)]
pub enum UpdateAction {
    /// Check GitHub for a newer release (this is the default)
    Check,
    /// List recent releases, including prereleases
    List {
        /// Number of releases to request (clamped to 1..=50)
        #[arg(long, default_value_t = 20)]
        limit: u64,
    },
    /// Download, verify (sha256), and install a release (latest by default)
    Apply {
        /// Install this version, including older releases and prereleases
        #[arg(long)]
        version: Option<String>,
        /// Restart the daemon now so the update takes effect immediately
        /// (otherwise it applies on the next daemon start)
        #[arg(long)]
        restart: bool,
    },
    /// Download, verify (sha256), and install a specific release
    Install {
        version: String,
        /// Restart the daemon now so the update takes effect immediately
        #[arg(long)]
        restart: bool,
    },
    /// Show updater status (current version, target, auto-update settings)
    Status,
    /// Restore the last pre-update state snapshot while the daemon is stopped
    RestoreState {
        /// Print the restore summary as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum AutostartAction {
    /// Start the mistl daemon automatically at login
    Enable,
    /// Stop starting the mistl daemon at login
    Disable,
    /// Show whether login autostart is enabled
    Status,
}

#[derive(Subcommand)]
pub enum PathAction {
    /// Add the install dir to the user's PATH
    Enable,
    /// Remove the install dir from the user's PATH
    Disable,
    /// Show whether the install dir is on the user's PATH
    Status,
}

#[derive(Subcommand)]
pub enum ConfigAction {
    /// Show the current configuration (secrets masked)
    Show,
    #[command(about = "Get one setting / 設定値を取得 / 读取配置项")]
    Get { path: String },
    /// Set one field, e.g. `mistl config set ai.default_ref <json>`
    Set {
        /// Field path as section.field (see `mistl config show`)
        path: String,
        /// New value; JSON accepted (numbers, true/false, ["a","b"]), empty string clears
        value: String,
    },
}

#[derive(Subcommand)]
pub enum DaemonAction {
    /// Run the daemon in the foreground
    Run {
        /// Override the dashboard bind host for this run only, e.g. `0.0.0.0`
        /// to reach it from another device on the LAN (keeps the port from
        /// `ui.listen`). Not persisted -- omit to use the configured value.
        #[arg(long)]
        host: Option<String>,
    },
    /// Start the daemon in the background
    Start {
        /// Same as `daemon run --host`, forwarded to the background process.
        #[arg(long)]
        host: Option<String>,
    },
    /// Stop the running daemon
    Stop,
    /// Restart the running daemon (e.g. after a settings change that needs one)
    Restart {
        /// Return after requesting the restart, without waiting for the new daemon.
        #[arg(long)]
        no_wait: bool,
    },
    /// Show daemon status
    Status,
    /// Check whether this binary can read the instance state
    #[command(hide = true)]
    StateCheck,
    /// Started by the daemon itself to supervise the first start of an update
    #[command(hide = true)]
    UpdateWatch {
        #[arg(long)]
        release: String,
        #[arg(long)]
        exe: std::path::PathBuf,
        #[arg(long)]
        host: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum ProfileAction {
    /// Show the current profile
    Show,
    /// Set a profile field
    Set {
        /// Field name (e.g. display_name, bio, avatar_cid)
        field: String,
        /// New value
        value: String,
    },
}

#[derive(Subcommand)]
pub enum KeyAction {
    /// Generate a new DID keypair
    Generate,
    /// List keys / DIDs
    List,
    /// Show the primary DID
    Did,
    /// Show this identity's state record and known peers' state
    State {
        /// Print the daemon's JSON response
        #[arg(long)]
        json: bool,
        /// Conflict resolution is reserved for a future release
        #[arg(long)]
        resolve: Option<String>,
    },
    /// List devices and their revocation times
    Devices,
    /// Revoke a device of this identity
    RevokeDevice {
        /// The device's DID
        did: String,
    },
    /// Take over from a lost or leaked root with its spare key file
    Succeed {
        /// Spare key file made by `mistl key next create`
        file: std::path::PathBuf,
        /// DID of the root being replaced
        #[arg(long)]
        previous: String,
        /// Since when the previous root is not trusted (default: now)
        #[arg(long)]
        at: Option<String>,
        /// Take over instead of only showing what would happen
        #[arg(long)]
        yes: bool,
        /// Passphrase of the file (or MISTL_KEY_PASSPHRASE)
        #[arg(long)]
        passphrase: Option<String>,
    },
    /// List or bring back the devices of the previous root
    SucceedDevices {
        /// Device DID to issue new grants to (repeatable)
        #[arg(long)]
        restore: Vec<String>,
    },
    /// Ask the root mistl to reopen this device's expired tunnel grant
    Reopen,
    /// List devices waiting to have their tunnel grant reopened
    ReopenRequests,
    /// Reopen the tunnel grant of a waiting device
    ReopenApprove {
        /// Request id from `reopen-requests`
        id: String,
    },
    /// Refuse a reopen request
    ReopenDeny {
        /// Request id from `reopen-requests`
        id: String,
    },
    /// Set up the spare key that can take over this identity
    Next {
        #[command(subcommand)]
        action: KeyNextAction,
    },
    /// Encrypt the stored root key with the key store of this system
    ///
    /// Without --yes, only shows how the key is stored. With it, the plain
    /// copies of the key are removed: earlier mistl releases can then not use
    /// this identity, and losing the key store loses the key. Keep an export
    /// or a spare key.
    Protect {
        /// auto, systemd-creds, secret-service, keychain, dpapi or passphrase
        /// (the daemon reads it from the file in MISTL_IDENTITY_PASSPHRASE_FILE)
        #[arg(long)]
        method: Option<String>,
        /// Protect the key and remove the plain copies
        #[arg(long)]
        yes: bool,
    },
    /// Store the root key in plain files again, for an earlier mistl release
    Unprotect {
        /// Write the plain files
        #[arg(long)]
        yes: bool,
    },
    /// Export the identity as an encrypted tc-storage envelope
    Export {
        /// Output file (stdout if omitted)
        #[arg(long)]
        out: Option<std::path::PathBuf>,
        /// Encryption passphrase (or MISTL_KEY_PASSPHRASE)
        #[arg(long)]
        passphrase: Option<String>,
    },
    /// Import a plain or encrypted tc-storage identity
    Import {
        /// Identity JSON file, or - for stdin
        file: String,
        /// Decryption passphrase (or MISTL_KEY_PASSPHRASE)
        #[arg(long)]
        passphrase: Option<String>,
        /// Replace a different identity, backing up the old key and metadata
        #[arg(long)]
        force: bool,
        /// Validate and report without writing any files
        #[arg(long)]
        dry_run: bool,
    },
    /// Grant a device key the right to act as this identity, one grant per
    /// use, printed as JSON. For browser apps without copy and paste, see
    /// `mistl key pair`.
    Delegate {
        /// The device DID (a `did:key:z...`)
        #[arg(long)]
        leaf: String,
        /// Uses to grant (comma separated). Default: chat,profile,ai,escrow;
        /// tunnel, file-sign and agreement only when named here
        #[arg(long = "use", value_delimiter = ',')]
        uses: Vec<String>,
        /// How long each grant is valid before it must be renewed, not when
        /// access ends: a number of days, or suffixed s/m/h/d. Default 14 days
        /// for chat and profile, 24 hours for tunnel and agreement, otherwise
        /// 7 days; at most 14 days (24 hours). While the device keeps
        /// connecting, its grants are renewed for the same period (ai and
        /// escrow: at most 7 days) and access continues; to end it, run
        /// `mistl key revoke-device DID`. A grant with a period set here does
        /// not come back by itself after it expires. file-sign and agreement are
        /// never renewed
        #[arg(long)]
        ttl: Option<String>,
    },
    /// List the grants this identity has issued, and delegations of earlier
    /// versions (no longer accepted)
    Delegations,
    /// Let mistsign sign files as this identity (`mistl sign`)
    ///
    /// Reads `mistsign key did`, issues a file-sign grant to that key and
    /// installs it with `mistsign key link`. Signatures made afterwards
    /// verify as this DID. Re-run before the grant expires.
    LinkMistsign {
        /// File-sign grant lifetime (default 7 days, at most 14)
        #[arg(long)]
        ttl: Option<String>,
        /// Also link an agreement grant (24 hours)
        #[arg(long)]
        agreement: bool,
        /// mistsign key store directory (passed to mistsign as --keystore)
        #[arg(long)]
        keystore: Option<std::path::PathBuf>,
    },
    /// Revoke the delegations this identity issued to a leaf key (such as a
    /// leaked mistsign key), as a signed mistsign revocation document
    ///
    /// Prints a `tc-sign:revocation` v1 document (or writes it with -o),
    /// signed by the daemon so the root key stays in mistl. Give it to
    /// verifiers: `mistl verify --revocations FILE` then rejects that key's
    /// signatures from --at on, unless an RFC 3161 timestamp proves they are
    /// older. Each document carries every earlier revocation by this
    /// identity, so the newest one is all verifiers need. P2P messages do not
    /// read these documents: there, this command revokes the device like
    /// `mistl key revoke-device`, which also stops its renewals.
    Revoke {
        /// The leaf DID whose delegations to revoke (e.g. `mistsign key did`)
        #[arg(long)]
        leaf: String,
        /// Distrust signatures from this time on (RFC 3339, default now;
        /// may be in the past, e.g. when the key may have leaked)
        #[arg(long)]
        at: Option<String>,
        /// Reason stored in the document (at most 1000 characters)
        #[arg(long)]
        reason: Option<String>,
        /// Earlier revocation document(s) by this identity to carry over
        /// (for example ones issued on another machine); repeatable
        #[arg(long)]
        from: Vec<std::path::PathBuf>,
        /// Output file; never overwritten (default: standard output)
        #[arg(short, long)]
        output: Option<std::path::PathBuf>,
    },
    /// Pair with a browser app over a short-lived mistlib room ("経路A"
    /// from did-delegation.md): prints a one-time code to read aloud/type
    /// into the browser, then waits for it to be claimed and grants issued
    Pair {
        /// Uses the browser may be granted (comma separated). Default:
        /// chat,profile,ai,escrow; tunnel, file-sign and agreement only when
        /// named here
        #[arg(long = "use", value_delimiter = ',')]
        uses: Vec<String>,
        /// How long each grant is valid before it must be renewed, not when
        /// access ends (same format and rules as `key delegate --ttl`). Access
        /// continues while the app keeps connecting; to end it, run
        /// `mistl key revoke-device DID`
        #[arg(long)]
        ttl: Option<String>,
        /// How long to wait for the code to be claimed before giving up
        /// (suffixed s/m/h/d, default 5 minutes)
        #[arg(long, default_value = "5m")]
        timeout: String,
    },
    /// Make this mistl a device of the root mistl that shows CODE (`mistl key
    /// pair` there). This machine keeps its own key
    Join {
        /// The pairing code
        code: String,
        /// Uses to ask for (comma separated). Default: chat,profile,ai,escrow.
        /// tunnel lets this machine open tunnels as you, and the root must
        /// allow it too
        #[arg(long = "use", value_delimiter = ',')]
        uses: Vec<String>,
        /// Join even if this mistl has devices of its own or another root
        #[arg(long)]
        yes: bool,
    },
    /// Stop being a device of the root mistl (revoke it there too)
    Leave,
}

#[derive(Subcommand)]
pub enum KeyNextAction {
    /// Create a spare key, save it encrypted, check the file, then commit to it
    Create {
        /// New file for the spare key; best on external storage
        #[arg(long)]
        out: std::path::PathBuf,
        /// Encryption passphrase (or MISTL_KEY_PASSPHRASE)
        #[arg(long)]
        passphrase: Option<String>,
    },
    /// Commit to a successor DID created and stored elsewhere
    Set {
        /// The successor's public DID
        did: String,
    },
}

#[derive(Subcommand)]
pub enum StoreAction {
    /// Store a file, returns its content id
    Put { path: String },
    /// Retrieve content by id
    Get {
        id: String,
        /// Output file path, relative to the current directory (defaults to
        /// the downloads dir). Missing parent directories are created
        #[arg(short, long)]
        output: Option<String>,
    },
    /// List stored content
    Ls,
    /// Store a file as an encrypted tc-storage file bundle (web-app
    /// compatible: AES-256-GCM + PBKDF2), returns its content id. Works
    /// with external connections OFF; sharing or distributing it needs them
    PutFile {
        /// File to encrypt and store
        path: String,
        /// Passphrase used to derive the encryption key. Leave it out
        /// (recommended: an argument stays in the shell history) to type it at
        /// a hidden prompt, or use --passphrase-stdin in scripts
        passphrase: Option<String>,
        /// Read the passphrase from standard input (one line)
        #[arg(long, conflicts_with = "passphrase")]
        passphrase_stdin: bool,
    },
    /// Retrieve and decrypt an encrypted file bundle by content id
    GetFile {
        id: String,
        /// Passphrase the bundle was encrypted with. Leave it out
        /// (recommended: an argument stays in the shell history) to type it at
        /// a hidden prompt, or use --passphrase-stdin in scripts
        passphrase: Option<String>,
        /// Read the passphrase from standard input (one line)
        #[arg(long, conflicts_with = "passphrase")]
        passphrase_stdin: bool,
        /// Output file path (defaults to the downloads dir)
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Parse a `tc-share` link and print its fields (no network)
    ParseLink { url: String },
    /// Resolve and decrypt a `tc-share` *file* link from the local store
    FetchShare {
        /// The `tc-share=...` URL or token
        url: String,
        /// Output file path (defaults to the downloads dir)
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Content sandbox: import external files, list contents
    Sandbox {
        #[command(subcommand)]
        action: StoreSandboxAction,
    },
    /// Join the storage p2p room(s) (if `storage.room_ids` is configured)
    /// and report connected peers (tc-storage-cli `connect` compatible);
    /// exits non-zero if no peers are connected
    Connect {
        /// Join only this room instead of all of `storage.room_ids`
        /// (additive: the store can hold several rooms at once)
        #[arg(long)]
        room: Option<String>,
    },
    /// Fetch a folder share over the network: request access from the
    /// owner, wait for their approval, and download the folder's files into
    /// the sandbox (tc-storage-cli `folder-get` compatible)
    FolderGet {
        /// The `tc-share=...` folder share URL or token
        url: String,
    },
    /// Import an external file into the sandbox (alias of `sandbox import`;
    /// tc-storage-cli `sandbox-import` compatible)
    SandboxImport { path: String },
    /// List the files currently in the sandbox (alias of `sandbox ls`;
    /// tc-storage-cli `sandbox-list` compatible)
    SandboxList,
    /// Sync a folder share continuously: registers immediately and starts
    /// fetching it into a local directory in the background (retried
    /// automatically if the owner is offline), then keeps that directory
    /// mirrored as the owner announces changes (survives daemon restarts;
    /// `folder-sync ls`/`stop` to manage)
    FolderSync {
        #[command(subcommand)]
        action: StoreFolderSyncAction,
    },
    /// Share a local directory as a tc-storage folder: publish it encrypted
    /// to the room and print a `#tc-share=` link others can sync from (the
    /// daemon keeps serving access grants and announcing changes;
    /// `folder-share ls`/`stop` to manage)
    FolderShare {
        #[command(subcommand)]
        action: StoreFolderShareAction,
    },
    /// Review requests for a shared folder's key: a share link alone no
    /// longer grants access, the owner approves each requester (or keeps
    /// a per-folder allowlist)
    FolderAccess {
        #[command(subcommand)]
        action: StoreFolderAccessAction,
    },
}

#[derive(Subcommand)]
pub enum StoreFolderAccessAction {
    /// List pending access requests and per-folder allowlists
    Ls,
    /// Send the folder key to a pending requester
    Approve {
        /// Pending request id (from `folder-access ls`)
        id: String,
        /// Also add the requester to the folder's allowlist
        #[arg(long)]
        remember: bool,
    },
    /// Refuse a pending request
    Deny { id: String },
    /// Add a requester (DID or node id) to a folder's allowlist
    Allow {
        folder_id: String,
        requester: String,
    },
    /// Remove a requester (DID or node id) from a folder's allowlist
    ///
    /// Covers both node ids of the same peer. If only a node id is known,
    /// entries that may be its other id are listed as `unresolved`: they stay,
    /// but no longer apply to that peer. Later requests then wait for approval;
    /// a key that was already sent is not taken back.
    Revoke {
        folder_id: String,
        requester: String,
    },
}

#[derive(Subcommand)]
pub enum StoreFolderSyncAction {
    /// Start syncing a folder-share link into a local directory
    Start {
        /// The `tc-share=...` folder share URL or token
        url: String,
        /// Local directory to mirror the folder into. Advanced/optional: by
        /// default (omitted) the sync materializes into a managed
        /// subdirectory of the content sandbox instead -- extract individual
        /// files out with `store sandbox export`
        #[arg(long)]
        dir: Option<String>,
    },
    /// List active folder syncs
    Ls,
    /// Stop (and forget) the sync for a folder id; synced files are kept
    Stop { folder_id: String },
}

#[derive(Subcommand)]
pub enum StoreFolderShareAction {
    /// Publish a local directory as a shared folder and print its link
    Start {
        /// Local directory to share
        path: String,
        /// Passphrase protecting the folder's encryption key
        #[arg(long)]
        passphrase: String,
        /// Folder display name (defaults to the directory name)
        #[arg(long)]
        name: Option<String>,
        /// Room to announce the share in (defaults to the first
        /// `storage.room_ids` entry)
        #[arg(long)]
        room: Option<String>,
    },
    /// List folders currently shared from this node
    Ls,
    /// Stop sharing a folder id
    Stop { folder_id: String },
}

#[derive(Subcommand)]
pub enum StoreSandboxAction {
    /// Import an external file into the sandbox
    Import { path: String },
    /// List the files currently in the sandbox
    Ls,
    /// Remove a file (sandbox-relative path) from the sandbox
    Rm { path: String },
    /// Copy a sandbox file out to a real path (defaults to `storage.export_dir`
    /// if configured -- see `mistl config set storage.export_dir <dir>` --
    /// else the downloads dir)
    Export {
        /// Sandbox-relative path of the file to export
        path: String,
        /// Output file path (defaults to the downloads dir)
        #[arg(short, long)]
        output: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum StreamAction {
    /// Start the RTSP screen-share server (local screen capture). Stays
    /// purely local unless --room is given, in which case it also publishes
    /// into that mistlib room -- the same pipeline `stream share` (below)
    /// uses, just with the room optional. Unlike `stream share`, no
    /// stream.room config default applies here -- omit --room entirely to
    /// stay local-only regardless of what's configured.
    Start {
        /// mistlib room id to also publish into; omit to stay local-only.
        /// Native capture only (Windows).
        #[arg(short, long)]
        room: Option<String>,
        /// Capture the unique window whose title contains this text (Windows native capture).
        #[arg(long)]
        window: Option<String>,
    },
    /// Relay a tc-chat screen share to VRChat (p2p -> RTSP, video + audio)
    Relay {
        /// tc-chat room id of the share (default: stream.room)
        #[arg(short, long)]
        room: Option<String>,
    },
    /// Serve a synthetic moving test pattern + tone over RTSP, to verify the
    /// VRChat/AVPro playback path locally (ffprobe/ffplay) without the p2p leg
    ///
    /// Checks the RTSP output VRChat/AVPro reads (video, the audio track,
    /// several viewers at once). It does not check the p2p relay or a real
    /// screen share. While external connections are OFF it runs only when
    /// stream.rtsp_url listens on loopback (the default, 127.0.0.1:8554);
    /// another address is refused until you change it or run `mistl network
    /// on`. Stop it with `mistl stream stop`, or pass --seconds.
    Selftest {
        /// Audio track: "aac" (default, what VRChat plays), "opus", or "none"
        #[arg(short, long)]
        audio: Option<String>,
        /// Frame width in pixels (default 640)
        #[arg(long)]
        width: Option<u32>,
        /// Frame height in pixels (default 360)
        #[arg(long)]
        height: Option<u32>,
        /// Frames per second (default 30)
        #[arg(long)]
        fps: Option<u32>,
        /// Stop automatically after N seconds (default: run until `stream stop`)
        #[arg(short, long)]
        seconds: Option<u64>,
    },
    /// Publish this machine's own screen capture into a mistlib room (p2p),
    /// so any consensus-elected relay in that room -- or a direct viewer --
    /// picks it up like a tc-chat share. Also feeds the local RTSP server
    /// directly, so this node's own VRChat output works even alone in the
    /// room. Windows only; audio is not shared yet. Equivalent to `stream
    /// start --room <id>`, except it errors out instead of falling back to
    /// a local-only start when no room is given (explicitly or via
    /// stream.room) -- kept as a separate command for that stricter check.
    Share {
        /// mistlib room id to publish into (default: stream.room)
        #[arg(short, long)]
        room: Option<String>,
        /// Capture the unique window whose title contains this text instead of the primary monitor.
        #[arg(long)]
        window: Option<String>,
    },
    /// Stop the RTSP server
    Stop,
    /// Show stream status and URL
    Status,
}

#[derive(Subcommand)]
pub enum EscrowAction {
    /// Show escrow status
    Status,
    /// Show machine-readable escrow status
    StatusJson,
    /// Show automatic replication status for a room
    Slots { room: String },
    /// Export encrypted escrow slots to a portable file
    Export {
        file: String,
        #[arg(long = "room")]
        rooms: Vec<String>,
        #[arg(long)]
        force: bool,
    },
    /// Import slots from an escrow export file (validated before anything is written)
    Import {
        file: String,
        #[arg(long = "room")]
        rooms: Vec<String>,
    },
    /// Change a cluster's voters after learners have caught up (local IPC only)
    Membership {
        room: String,
        #[arg(long, value_delimiter = ',', required = true)]
        voters: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        learners: Vec<String>,
    },
    Rooms {
        #[command(subcommand)]
        action: EscrowRoomsAction,
    },
    /// Show the vault this mistl keeps for your own devices, or stop hosting a
    /// room that a device asked for (its data stays)
    Vault {
        #[arg(long, value_name = "ROOM")]
        release: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum EscrowRoomsAction {
    Add { room: String },
    Remove { room: String },
    List,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum AuthzService {
    Ai,
    Escrow,
}

impl AuthzService {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ai => "ai",
            Self::Escrow => "escrow",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum AuthzMode {
    Open,
    Allowlist,
}

impl AuthzMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Allowlist => "allowlist",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum AuthzPeriod {
    Day,
    Month,
    Total,
}

impl AuthzPeriod {
    fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Month => "month",
            Self::Total => "total",
        }
    }
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum AuthzSwitch {
    On,
    Off,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum AuthzGrantUse {
    Ai,
    Escrow,
    Tunnel,
    Chat,
    Profile,
    FileSign,
    Agreement,
}

impl AuthzGrantUse {
    fn purpose(self) -> mist_auth::grant::Purpose {
        use mist_auth::grant::Purpose;
        match self {
            Self::Ai => Purpose::Ai,
            Self::Escrow => Purpose::Escrow,
            Self::Tunnel => Purpose::Tunnel,
            Self::Chat => Purpose::Chat,
            Self::Profile => Purpose::Profile,
            Self::FileSign => Purpose::FileSign,
            Self::Agreement => Purpose::Agreement,
        }
    }
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum AuthzGrantRelationship {
    Guest,
    Device,
}

impl AuthzGrantRelationship {
    fn as_str(self) -> &'static str {
        match self {
            Self::Guest => "guest",
            Self::Device => "device",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum AuthzCapabilityAction {
    Infer,
    Read,
    Write,
    Connect,
    Stdio,
    Post,
    Publish,
    Sign,
    Accept,
}

impl AuthzCapabilityAction {
    fn as_str(self) -> &'static str {
        match self {
            Self::Infer => "infer",
            Self::Read => "read",
            Self::Write => "write",
            Self::Connect => "connect",
            Self::Stdio => "stdio",
            Self::Post => "post",
            Self::Publish => "publish",
            Self::Sign => "sign",
            Self::Accept => "accept",
        }
    }
}

#[derive(clap::Args)]
pub struct AuthzLimitArgs {
    /// Counter period (UTC day, UTC month, or total)
    #[arg(long)]
    period: Option<AuthzPeriod>,
    /// Maximum requests per period
    #[arg(long)]
    max_requests: Option<u64>,
    /// Maximum generated characters per period
    #[arg(long)]
    max_output_chars: Option<u64>,
}

#[derive(Subcommand)]
pub enum AuthzAction {
    /// Show policies and token metadata
    Show,
    /// Change a service's access mode
    Mode {
        service: AuthzService,
        mode: AuthzMode,
    },
    /// Manage allowed peers
    Allow {
        #[command(subcommand)]
        action: AuthzRuleAction,
    },
    /// Manage denied peers
    Deny {
        #[command(subcommand)]
        action: AuthzRuleAction,
    },
    /// Set default limits or a per-subject override
    Limits {
        service: AuthzService,
        #[arg(long)]
        subject: Option<String>,
        #[command(flatten)]
        limits: AuthzLimitArgs,
        /// Maximum stored bytes (e.g. 1GiB)
        #[arg(long, value_parser = parse_authz_size)]
        max_stored: Option<u64>,
        /// Reset defaults or remove a subject's override
        #[arg(long, conflicts_with_all = ["period", "max_requests", "max_output_chars", "max_stored"])]
        clear: bool,
    },
    /// Show or reset cumulative usage
    #[command(args_conflicts_with_subcommands = true)]
    Usage {
        service: Option<AuthzService>,
        #[command(subcommand)]
        action: Option<AuthzUsageAction>,
    },
    /// Manage local API authorization
    Api {
        #[command(subcommand)]
        action: AuthzApiAction,
    },
    /// Manage API tokens
    Token {
        #[command(subcommand)]
        action: AuthzTokenAction,
    },
    /// Manage signed capabilities
    Cap {
        #[command(subcommand)]
        action: AuthzCapAction,
    },
    /// Manage trusted capability issuers
    Issuer {
        #[command(subcommand)]
        action: AuthzIssuerAction,
    },
    /// List verified peers
    Peers,
}

#[derive(Subcommand)]
pub enum AuthzRuleAction {
    /// Add or replace a rule
    Add {
        service: AuthzService,
        subject: String,
        /// Lifetime, e.g. 10m, 12h, or 7d (daemon minimum: 60s)
        #[arg(long, value_parser = parse_authz_ttl, conflicts_with = "expires")]
        ttl: Option<u64>,
        /// Expiry as an RFC3339 timestamp
        #[arg(long, value_parser = parse_authz_expiry)]
        expires: Option<String>,
        #[arg(long)]
        note: Option<String>,
    },
    /// Remove a rule
    Rm {
        service: AuthzService,
        subject: String,
    },
}

#[derive(Subcommand)]
pub enum AuthzUsageAction {
    /// Reset usage counters for a service or account
    Reset {
        service: AuthzService,
        #[arg(long)]
        account: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum AuthzApiAction {
    /// Require an API token for local API requests
    RequireToken { value: AuthzSwitch },
}

#[derive(Subcommand)]
pub enum AuthzTokenAction {
    /// Create a token; its secret is printed only once
    Create {
        name: String,
        #[arg(long = "model")]
        models: Vec<String>,
        /// Token scope (repeatable or comma-separated; default: infer)
        #[arg(long = "scope", value_delimiter = ',', value_parser = ["infer", "usage", "manage"])]
        scopes: Vec<String>,
        #[command(flatten)]
        limits: AuthzLimitArgs,
        /// Lifetime, e.g. 10m, 12h, or 7d (daemon minimum: 60s)
        #[arg(long, value_parser = parse_authz_ttl, conflicts_with = "expires")]
        ttl: Option<u64>,
        /// Expiry as an RFC3339 timestamp
        #[arg(long, value_parser = parse_authz_expiry)]
        expires: Option<String>,
    },
    /// List token metadata
    List,
    /// Update token metadata and limits
    Update {
        id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long = "model")]
        models: Vec<String>,
        /// Remove all model restrictions
        #[arg(long, conflicts_with = "models")]
        clear_models: bool,
        #[command(flatten)]
        limits: AuthzLimitArgs,
        /// Set an RFC3339 expiry
        #[arg(long, value_parser = parse_authz_expiry, conflicts_with = "clear_expiry")]
        expires: Option<String>,
        /// Remove the token's expiry
        #[arg(long)]
        clear_expiry: bool,
    },
    /// Revoke a token
    Revoke { id: String },
    /// Delete a token
    Delete { id: String },
}

#[derive(Subcommand)]
pub enum AuthzCapAction {
    /// Issue a Grant; its JSON is printed on stdout
    Issue {
        aud_did: String,
        purpose: AuthzGrantUse,
        /// Whether this Grant is for another person or your own device
        #[arg(long, value_enum, default_value = "guest")]
        rel: AuthzGrantRelationship,
        /// Permitted action, repeatable (defaults to the first action for the use)
        #[arg(long = "action")]
        actions: Vec<AuthzCapabilityAction>,
        /// Grant resource. Escape a literal slash in a room name as %2F.
        #[arg(long, required_if_eq("purpose", "escrow"))]
        resource: Option<String>,
        /// Lifetime, e.g. 10m, 12h, or 7d. Defaults to 24h for tunnel and agreement, 7d otherwise.
        #[arg(long, value_parser = parse_authz_ttl, conflicts_with = "expires")]
        ttl: Option<u64>,
        /// Expiry as an RFC3339 timestamp
        #[arg(long, value_parser = parse_authz_expiry)]
        expires: Option<String>,
        /// DID of an allowed verifier; may be repeated
        #[arg(long)]
        to: Vec<String>,
        #[command(flatten)]
        limits: AuthzLimitArgs,
        /// Held Grant to delegate
        #[arg(long)]
        parent: Option<String>,
        /// Try to deliver the Grant to its holder
        #[arg(long)]
        deliver: bool,
    },
    /// Import a Grant from a file, stdin (-), or JSON
    Import { source: String },
    /// List issued, held, presented, and revoked Grants
    List,
    /// Revoke an issued Grant, or revoke any Grant locally
    Revoke {
        id: String,
        #[arg(long)]
        local: bool,
    },
    /// Remove a held Grant
    Remove { id: String },
    /// Verify a Grant from a file, stdin (-), or JSON
    Verify {
        source: String,
        #[arg(long = "service", visible_alias = "use")]
        purpose: Option<AuthzGrantUse>,
        #[arg(long)]
        action: Option<AuthzCapabilityAction>,
        #[arg(long)]
        resource: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum AuthzIssuerAction {
    /// Trust an issuer for a service
    Add { service: AuthzService, did: String },
    /// Stop trusting an issuer for a service
    Rm { service: AuthzService, did: String },
}

#[derive(Subcommand)]
pub enum ChatAction {
    /// tc-chat rooms configured for relay (`chat_relay.rooms`), and
    /// whether each is currently joined
    Rooms,
    /// Recently relayed tc-chat messages for one room
    Log {
        /// tc-chat room id (see `chat_relay.rooms` in settings)
        room: String,
        /// Max number of entries to return (default 50)
        #[arg(short, long)]
        limit: Option<usize>,
    },
}

#[derive(Subcommand)]
pub enum AiAction {
    /// Register AI connections and rooms for another local application
    External {
        #[command(subcommand)]
        action: AiExternalAction,
    },
    /// One-shot chat completion (local provider or first p2p provider)
    ///
    /// Prints only the answer text. Use --json for the full response.
    Chat {
        /// The user prompt
        prompt: String,
        /// Model to request (default: provider's choice)
        #[arg(short, long)]
        model: Option<String>,
        #[arg(
            long,
            help = "Reasoning effort override / 推論労力の上書き / 覆盖推理强度"
        )]
        reasoning_effort: Option<String>,
        /// Print the full JSON response (content, via, provider)
        #[arg(long)]
        json: bool,
    },
    /// Synthesize speech and save the audio to a file
    Speech(crate::ai::media_cli::SpeechArgs),
    /// List available voices
    Voices(crate::ai::media_cli::VoicesArgs),
    /// Transcribe an audio file
    Transcribe(crate::ai::media_cli::TranscribeArgs),
    /// Generate and edit images
    Image {
        #[command(subcommand)]
        action: crate::ai::media_cli::ImageAction,
    },
    /// Generate and manage videos
    Video {
        #[command(subcommand)]
        action: crate::ai::media_cli::VideoAction,
    },
    /// Generate and manage music
    Music {
        #[command(subcommand)]
        action: crate::ai::media_cli::MusicAction,
    },
    /// Generate and manage 3D assets
    #[command(name = "3d")]
    ThreeD {
        #[command(subcommand)]
        action: crate::ai::media_cli::ThreeDAction,
    },
    /// Show AI network status (room, provider, API server)
    Status,
    /// List models advertised by the reachable provider
    Models,
    /// Set room sharing flags: start enables enabled rooms with shared models;
    /// stop clears every room's provide flag
    Provide {
        #[command(subcommand)]
        action: AiToggleAction,
    },
    /// Local OpenAI-compatible API server backed by the network
    Serve {
        #[command(subcommand)]
        action: AiToggleAction,
    },
}

#[derive(Subcommand)]
pub enum AiToggleAction {
    /// Start the service
    Start,
    /// Stop the service
    Stop,
}

#[derive(Subcommand)]
pub enum AiExternalAction {
    /// Replace this owner's registration with JSON read from stdin
    Apply {
        #[arg(long)]
        owner: String,
    },
    /// Remove this owner's registration
    Remove {
        #[arg(long)]
        owner: String,
    },
    /// Get masked registrations and live room status as JSON
    Get {
        #[arg(long)]
        owner: Option<String>,
    },
}

#[cfg(test)]
mod external_cli_tests {
    use super::*;

    #[test]
    fn external_commands_preserve_global_instance_and_state_dir_options() {
        for action in ["apply", "remove", "get"] {
            let parsed = Cli::try_parse_from([
                "mistl",
                "--instance",
                "npc",
                "--state-dir",
                "state",
                "ai",
                "external",
                action,
                "--owner",
                "tc-npc",
            ])
            .unwrap();
            assert_eq!(parsed.instance.as_deref(), Some("npc"));
            assert_eq!(parsed.state_dir, Some(std::path::PathBuf::from("state")));
            let Some(Command::Ai {
                action:
                    AiAction::External {
                        action: parsed_action,
                    },
            }) = parsed.command
            else {
                panic!("expected external command");
            };
            let owner = match parsed_action {
                AiExternalAction::Apply { owner } | AiExternalAction::Remove { owner } => {
                    Some(owner)
                }
                AiExternalAction::Get { owner } => owner,
            };
            assert_eq!(owner.as_deref(), Some("tc-npc"));
        }
        let parsed = Cli::try_parse_from(["mistl", "ai", "external", "get"]).unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Ai {
                action: AiAction::External {
                    action: AiExternalAction::Get { owner: None }
                }
            })
        ));
    }
}

#[derive(Subcommand)]
pub enum SchedAction {
    /// Create a new scheduled job
    ///
    /// Cron, shortcuts such as `@daily` and `@hourly`, and the HH:MM in
    /// `@every ... HH:MM` use the local time zone of the machine running the
    /// mistl daemon. Run `mistl sched ls` or `mistl sched next` to see the zone.
    ///
    /// When daylight saving time ends and a clock time repeats, the job runs
    /// at the first occurrence only. When clocks go forward, cron and its
    /// shortcuts skip missing times. An `@every ... HH:MM` job moves to the
    /// first valid minute after the gap. Plain intervals such as `@every 90m`
    /// and `@every 2d` count elapsed time, with 24 hours per day.
    Add {
        /// Job name
        #[arg(long)]
        name: String,
        /// Schedule expression: 5- or 6-field cron (seconds field
        /// optional), an `@every` interval (`@every 90m`, `@every 2d`,
        /// `@every 1w Sun 21:00`, `@every 3d 09:30`), or a descriptor
        /// (`@daily`, `@hourly`, `@weekly`, ...).
        #[arg(long)]
        schedule: String,
        /// Shell command to run
        #[arg(long)]
        command: String,
        /// Create the job disabled (jobs are enabled by default)
        #[arg(long)]
        disabled: bool,
    },
    /// List all scheduled jobs and their next run times
    ///
    /// Schedules are read in the local time zone of the machine running
    /// the mistl daemon. The zone is printed after the table.
    Ls {
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Update one or more fields of an existing job
    Set {
        /// Job id (e.g. job-042117)
        id: String,
        /// New name
        #[arg(long)]
        name: Option<String>,
        /// New schedule expression (see `sched add --help` for the syntax)
        #[arg(long)]
        schedule: Option<String>,
        /// New command
        #[arg(long)]
        command: Option<String>,
    },
    /// Remove a job
    Rm {
        /// Job id
        id: String,
    },
    /// Enable a job so it runs on its schedule again
    Enable {
        /// Job id
        id: String,
    },
    /// Disable a job without removing it
    Disable {
        /// Job id
        id: String,
    },
    /// Run a job immediately, outside its schedule (needs external
    /// connections ON)
    Run {
        /// Job id
        id: String,
    },
    /// Show recent run history
    Logs {
        /// Only show runs for this job id
        #[arg(long)]
        id: Option<String>,
        /// Max number of runs to show (default 20)
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Compute upcoming run times for a schedule expression, without
    /// creating a job
    ///
    /// The expression uses the daemon's local time zone. Each time includes
    /// its UTC offset, and the zone is printed after the list.
    Next {
        /// Schedule expression (see `sched add --help` for the syntax)
        expr: String,
        /// Number of upcoming times to show (default 5)
        #[arg(short, long)]
        n: Option<usize>,
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum BotAction {
    /// List configured bot pipelines
    List,
    /// Run a pipeline immediately, outside its schedule
    Run {
        /// Pipeline id
        id: String,
    },
    /// Enable a pipeline so it runs on its schedule again
    Enable {
        /// Pipeline id
        id: String,
    },
    /// Disable a pipeline without removing it
    Disable {
        /// Pipeline id
        id: String,
    },
    /// Show recent pipeline run history
    Logs {
        /// Only show runs for this pipeline id
        #[arg(long)]
        id: Option<String>,
        /// Max number of runs to show (default 20)
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Show recently delivered items (articles turned into posts/webhooks)
    Items {
        /// Only show items for this pipeline id
        #[arg(long)]
        id: Option<String>,
        /// Max number of items to show (default 20)
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Show bot engine status (enabled, pipeline count, source rooms)
    Status,
}

#[derive(Subcommand)]
pub enum NostrAction {
    /// Show the relay status
    Status {
        /// Print the full JSON response
        #[arg(long)]
        json: bool,
    },
    /// Start the relay, shared in the open common room or standalone
    ///
    /// Without --common or --standalone, uses the rooms in `nostr.rooms`, and
    /// asks first when they include the common room (the default).
    Start {
        /// Join the open common room: anyone in it can read this relay's
        /// stored and new events (saved to `nostr.rooms`)
        #[arg(long, conflicts_with = "standalone")]
        common: bool,
        /// Join no room and copy no events to other mistl relays (clears
        /// `nostr.rooms`)
        #[arg(long)]
        standalone: bool,
        /// Print the full JSON response
        #[arg(long)]
        json: bool,
    },
    /// Stop the relay
    Stop {
        /// Print the full JSON response
        #[arg(long)]
        json: bool,
    },
    /// Query stored events using one or more Nostr filters
    Query {
        /// Nostr filter as a JSON object (repeatable)
        #[arg(long = "filter")]
        filters: Vec<String>,
        /// Event kind (repeatable)
        #[arg(long = "kind")]
        kinds: Vec<u32>,
        /// Author public key in hexadecimal (repeatable)
        #[arg(long = "author")]
        authors: Vec<String>,
        /// Maximum number of events across all filters
        #[arg(long)]
        limit: Option<usize>,
        /// Print the full JSON response
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum WebAction {
    /// List known sites
    Ls,
    /// Show the web host status
    Status,
    /// Download a site so it can be played (asks peers for it)
    Install {
        /// Site id or http://<site>.localhost URL
        site: String,
        /// Trust the site first (it runs in your browser)
        #[arg(long)]
        trust: bool,
    },
    /// Remove a site and free its storage
    Rm { site: String },
    /// Trust a site, or a publisher DID (all of its sites)
    Trust { target: String },
    /// Stop trusting a site or a publisher DID
    Untrust { target: String },
    /// Print a site's URL
    Url { site: String },
    /// Open a site in the browser
    Open { site: String },
}

#[derive(Subcommand)]
pub enum VmAction {
    /// Manage this VM's replication group
    Ha {
        #[command(subcommand)]
        action: VmHaAction,
    },
    /// Manage the VM host pool. Keep the invite code secret.
    Pool {
        #[command(subcommand)]
        action: VmPoolAction,
    },
    /// Protect a local VM on other nodes in its pool
    Protect { id: String },
    /// Move a VM to another host in its group
    Move {
        id: String,
        #[arg(long)]
        to: String,
    },
    /// Check QEMU, acceleration, networking, and SSH tools on this host
    Doctor,
    /// Print this instance's public SSH key
    Key,
    /// List VM templates, their inputs, and host readiness
    Templates,
    /// Create a VM from the configured cloud image
    Create {
        #[arg(long)]
        name: Option<String>,
        /// Install a VM template (see mistl vm templates)
        #[arg(long)]
        template: Option<String>,
        /// The only AI model the template may use
        #[arg(long, requires = "template")]
        model: Option<String>,
        /// The only Board channel the template may process
        #[arg(long, requires = "template", value_name = "CHANNEL")]
        board: Option<String>,
        /// Guest memory in MB (at least 1024)
        #[arg(long, value_name = "MB")]
        memory: Option<u32>,
        #[arg(long)]
        cpus: Option<u32>,
        /// Guest disk size in GB (at least 8 and the base image's size)
        #[arg(long, value_name = "GB")]
        disk: Option<u32>,
        /// An OpenSSH public key file or a literal key (repeatable)
        #[arg(long = "ssh-key", value_name = "FILE_OR_LINE")]
        ssh_keys: Vec<String>,
        /// A DID allowed to connect through the tunnel (repeatable)
        #[arg(long, value_name = "DID")]
        allow: Vec<String>,
        /// Start this VM automatically when the daemon starts
        #[arg(long)]
        autostart: bool,
        /// Create the VM without starting it
        #[arg(long)]
        no_start: bool,
    },
    /// List virtual machines
    Ls,
    /// Show a VM's status
    Status { id: String },
    /// Start a VM
    Start { id: String },
    /// Shut down a VM
    Stop {
        id: String,
        /// Skip graceful ACPI shutdown
        #[arg(long)]
        force: bool,
    },
    /// Capture a local checkpoint of a VM's disk
    Checkpoint { id: String },
    /// List the VM's retained local checkpoints
    Checkpoints { id: String },
    /// Restore a stopped VM to a local checkpoint
    Restore {
        id: String,
        /// Checkpoint sequence number (defaults to the newest)
        #[arg(long, value_name = "N")]
        seq: Option<u64>,
    },
    /// Remove a stopped VM and its disk
    Rm { id: String },
    /// Show the tail of a VM's serial log
    Logs {
        id: String,
        #[arg(short = 'n', value_name = "N")]
        lines: Option<u32>,
    },
    /// Open an SSH session or run a command on a VM
    Ssh {
        id: String,
        /// Executor node ID (optional when this node knows the VM's HA group)
        #[arg(long, value_name = "NODE_ID")]
        node: Option<String>,
        /// Extra arguments passed to ssh
        #[arg(last = true, value_name = "SSH_ARGS")]
        extra: Vec<std::ffi::OsString>,
    },
}

#[derive(Subcommand)]
pub enum VmHaAction {
    /// Create a group and print its secret join token
    Enable {
        id: String,
        #[arg(long = "peer", required = true)]
        peers: Vec<String>,
        #[arg(long = "witness")]
        witnesses: Vec<String>,
        /// Seconds between checkpoints (zero for manual checkpoints)
        #[arg(long)]
        interval: Option<u64>,
    },
    /// Join a group using its secret token
    Join {
        token: String,
    },
    Status {
        id: String,
    },
    Disable {
        id: String,
    },
}

#[derive(Subcommand)]
pub enum VmPoolAction {
    /// Create a pool and print its secret invite code
    Create,
    /// Join a pool using its secret invite code
    Join { code: String },
    /// Leave the current pool
    Leave,
    /// Show pool members and their available capacity
    Status,
    /// Print the current pool's secret invite code
    Invite,
}

#[derive(Subcommand)]
pub enum TunnelAction {
    /// Show rooms, peers, forwards, pending requests, trust and recent notices
    Status,
    /// Start all saved rooms and restore their forwards
    Start,
    /// Stop all rooms, keeping their forwards for the next start
    Stop,
    /// Show all rooms or change the primary room
    Room {
        /// Switch the primary to this room
        #[arg(group = "room_action")]
        id: Option<String>,
        /// List recently used rooms
        #[arg(long, group = "room_action")]
        list: bool,
        /// Switch the primary to a new room
        #[arg(long, group = "room_action")]
        new: bool,
        /// Join an additional room. Omit ID to generate one.
        #[arg(long, group = "room_action", value_name = "ID", num_args = 0..=1, default_missing_value = "")]
        join: Option<String>,
        /// Leave this room and keep its forwards for later
        #[arg(long, group = "room_action", value_name = "ID")]
        leave: Option<String>,
    },
    /// Serve one or more forward targets to peers in the tunnel's room
    /// (starts the session first if needed). Each target is
    /// `[tcp://|udp://]host:port`. The default protocol is TCP, which also
    /// accepts a port alone as shorthand for `127.0.0.1:port`.
    Serve {
        /// Use this tunnel room
        #[arg(long)]
        room: Option<String>,
        /// Forward targets, e.g. `22` or `udp://127.0.0.1:5000`
        forwards: Vec<String>,
    },
    /// Connect into `room`, requesting one or more forwards from whichever
    /// peer is serving them. Keeps other rooms connected.
    /// Each target is `listen:remote` (e.g. `10022:22`, listen locally on
    /// 10022, reach the peer's port 22), optionally suffixed `@peer-id` to
    /// pin it to one specific peer when more than one is connected.
    Connect {
        /// Room id to join
        room: String,
        /// Forward targets, e.g. `10022:22` or `udp://19000:9000@peer-id`
        forwards: Vec<String>,
    },
    /// Print an invite link for a service on this node. Share it privately.
    /// You still approve each connection. A named service that is not served
    /// yet is served first, the same as `tunnel serve`.
    Invite {
        /// Use this tunnel room
        #[arg(long)]
        room: Option<String>,
        /// Services in the `tunnel serve` form, e.g. `8080` or `udp://9000`
        /// (default: the only one served)
        targets: Vec<String>,
        /// Label shown to the person who opens the link
        #[arg(long)]
        name: Option<String>,
        /// Print the link and its contents as JSON
        #[arg(long)]
        json: bool,
    },
    /// Join with an invite link and print the local address to open. Running
    /// it again with the same link keeps the address.
    Join {
        /// Invite link, or `-` to read it from stdin
        link: String,
        /// Local port to listen on (default: the service's port, or the next
        /// free one)
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// List configured forwards and their state
    Ls,
    /// Remove a forward by its target (see `tunnel ls`)
    Rm {
        /// Use this tunnel room
        #[arg(long)]
        room: Option<String>,
        /// Forward target, e.g. `tcp:127.0.0.1:22`
        target: String,
    },
    /// Approve a pending connection request. Without an id, list the
    /// requests that are waiting.
    Approve {
        /// Pending request id (omit to list them)
        id: Option<u64>,
        /// Also remember this decision, so future connections from the
        /// same peer for the same forward are approved automatically
        #[arg(long)]
        remember: bool,
    },
    /// Deny a pending connection request. Without an id, list the requests
    /// that are waiting.
    Deny {
        /// Pending request id (omit to list them)
        id: Option<u64>,
        /// Also remember this decision (deny automatically from now on)
        #[arg(long)]
        remember: bool,
    },
    /// Accept a peer's forward proposal (see `tunnel status`'s
    /// `pending_forwards` list) -- serves it locally and notifies the peer
    Accept {
        /// Pending forward request id
        req_id: u64,
    },
    /// Reject a peer's forward proposal
    Reject {
        /// Pending forward request id
        req_id: u64,
    },
    /// Ask a peer to open a forward on *its* side (it becomes the server),
    /// the mirror image of `tunnel serve`. The proposal lands in that peer's
    /// pending list for its operator to accept or reject; until they answer
    /// it shows under `tunnel status`'s `pending_outgoing`, and the local
    /// connect-side forward is established automatically if they accept.
    Propose {
        /// Use this tunnel room
        #[arg(long)]
        room: Option<String>,
        /// Peer node id to ask (see `tunnel status`'s peer list)
        peer_id: String,
        /// Forward to request, e.g. `10022:22` or `udp://19000:9000`
        forward: String,
    },
    /// Show the trust list, or revoke one entry
    Trust {
        /// Revoke one trust entry: `<peer_id>@<forward_key>` (see the PEER
        /// and TARGET columns `tunnel trust` itself prints)
        #[arg(long)]
        revoke: Option<String>,
    },
    /// Manage automatic decisions for incoming forward proposals
    Rule {
        #[command(subcommand)]
        action: TunnelRuleAction,
    },
    /// Open the interactive terminal UI. Talks to the daemon over the same
    /// IPC commands as every other `tunnel` subcommand (starts the daemon
    /// first if it isn't running yet, same as the rest of this CLI) rather
    /// than running an in-process session.
    Tui,
}

#[derive(Subcommand)]
pub enum TunnelRuleAction {
    /// List proposal rules
    Ls,
    /// Add an auto-allow or auto-deny proposal rule
    Add {
        /// Decision to apply to matching proposals
        #[arg(value_parser = ["allow", "deny"])]
        action: String,
        /// Node id, verified did:key, or * (default: *)
        #[arg(long)]
        peer: Option<String>,
        /// tcp, udp, or * (default: *)
        #[arg(long)]
        proto: Option<String>,
        /// Port, range, comma-separated list, or * (default: *)
        #[arg(long)]
        ports: Option<String>,
        /// loopback, comma-separated host list, or * (default: loopback)
        #[arg(long)]
        hosts: Option<String>,
        /// Optional description
        #[arg(long)]
        note: Option<String>,
    },
    /// Remove a proposal rule by its id
    Rm {
        /// Rule id (see `tunnel rule ls`)
        id: String,
    },
}

/// Dispatch a parsed CLI invocation: either run the daemon, or act as a
/// client sending one request to the running daemon over local IPC.
#[derive(Subcommand)]
pub enum NetworkAction {
    On,
    Off,
    Status,
}

#[derive(Subcommand)]
pub enum DiagAction {
    /// Write, read back and delete one random test block
    Storage,
    /// Send one short fixed prompt to a model
    Ai {
        /// Model to check instead of the default model
        #[arg(long)]
        model: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum McpAction {
    /// List paired browser providers, live connections and tool risks.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Generate a single-use code, then review the provider and its namespace.
    Pair {
        #[arg(long)]
        write: bool,
        #[arg(long, requires = "write")]
        destructive: bool,
    },
    /// List pending and recent owner approval requests.
    PairStatus,
    /// Approve a pending origin or namespace request.
    Approve {
        id: String,
        #[arg(long)]
        write: bool,
        #[arg(long, requires = "write")]
        destructive: bool,
    },
    /// Reject a pending request.
    Reject { id: String },
    /// Revoke all provider tickets and disconnect their sessions.
    RevokeAll,
}

pub fn dispatch(cli: Cli) -> Result<()> {
    let Some(command) = cli.command else {
        // Bare `mistl` (including an Explorer double-click on the exe):
        // bring the whole thing up and land the user in the dashboard.
        return open_dashboard();
    };
    match command {
        Command::Mcp { action } => match action {
            None => daemon::ipc::mcp_stdio(),
            Some(McpAction::Status { json }) => {
                let response = request("mcp.status", serde_json::json!({}))?;
                println!("{}", render_mcp_status(&response, json)?);
                Ok(())
            }
            Some(McpAction::Pair { write, destructive }) => mcp_pair(write, destructive),
            Some(McpAction::PairStatus) => client_call("mcp.pair.status", json!({})),
            Some(McpAction::Approve {
                id,
                write,
                destructive,
            }) => client_call(
                "mcp.pair.approve",
                json!({"id":id,"grant":{"read":true,"write":write,"destructive":destructive}}),
            ),
            Some(McpAction::Reject { id }) => client_call("mcp.pair.reject", json!({"id":id})),
            Some(McpAction::RevokeAll) => client_call("mcp.revoke_all", json!({})),
        },
        Command::BuildInfo => {
            println!(
                "{}",
                serde_json::to_string_pretty(&crate::runtime::build_info())?
            );
            Ok(())
        }
        Command::Network { action } => match action {
            NetworkAction::On => network_on_cli(),
            NetworkAction::Off => client_call("network.set", json!({"enabled":false})),
            NetworkAction::Status => client_call("network.status", json!({})),
        },
        Command::Daemon { action } => match action {
            DaemonAction::Run { host } => daemon::run_foreground(host),
            DaemonAction::Start { host } => daemon::start_background(host),
            DaemonAction::Stop => client_call("daemon.stop", json!({})),
            DaemonAction::Restart { no_wait } => daemon_restart_cli(no_wait),
            DaemonAction::Status => client_call("daemon.status", json!({})),
            DaemonAction::StateCheck => crate::update::state_format::cmd_check(),
            DaemonAction::UpdateWatch { release, exe, host } => {
                crate::update::watch(&exe, &release, host.as_deref())
            }
        },
        Command::Profile { action } => match action {
            ProfileAction::Show => client_call("profile.show", json!({})),
            ProfileAction::Set { field, value } => {
                client_call("profile.set", json!({ "field": field, "value": value }))
            }
        },
        Command::Sign { args } => crate::mistsign::sign(&args),
        Command::Verify { args } => crate::mistsign::run("verify", &args),
        Command::Key { action } => match action {
            KeyAction::Generate => client_call("key.generate", json!({})),
            KeyAction::List => client_call("key.list", json!({})),
            KeyAction::Did => client_call("key.did", json!({})),
            KeyAction::State { json, resolve } => {
                anyhow::ensure!(
                    resolve.is_none(),
                    "State conflict resolution is not supported by this command"
                );
                let response = request("key.state", json!({}))?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&response)?);
                } else {
                    print_key_state(&response);
                }
                Ok(())
            }
            KeyAction::Devices => {
                let response = request("key.devices", json!({}))?;
                print_key_devices(&response);
                Ok(())
            }
            KeyAction::RevokeDevice { did } => {
                let response = request("key.revoke-device", json!({ "did": did }))?;
                println!("Revoked device {did}");
                print_key_state(&response);
                Ok(())
            }
            KeyAction::Succeed {
                file,
                previous,
                at,
                yes,
                passphrase,
            } => key_succeed(file, previous, at, yes, passphrase),
            KeyAction::SucceedDevices { restore } => key_succeed_devices(restore),
            KeyAction::Next {
                action: KeyNextAction::Create { out, passphrase },
            } => key_next_create(out, passphrase),
            KeyAction::Reopen => {
                let response = request("key.reopen.request", json!({}))?;
                let root = response["root"].as_str().unwrap_or("-");
                println!(
                    "{}",
                    match response["state"].as_str() {
                        Some("pending") => format!(
                            "Waiting for approval at {root}. There: mistl key reopen-requests"
                        ),
                        Some("unavailable") => format!(
                            "{root} cannot reopen this grant now (not eligible, or asked too often)"
                        ),
                        Some("denied") => format!("{root} refused the request"),
                        _ => format!("No answer from {root}; it may need a newer mistl"),
                    }
                );
                Ok(())
            }
            KeyAction::ReopenRequests => {
                let response = request("key.reopen.list", json!({}))?;
                println!("{}", render_reopen_requests(&response));
                Ok(())
            }
            KeyAction::ReopenApprove { id } => {
                client_call("key.reopen.approve", json!({ "id": id }))
            }
            KeyAction::ReopenDeny { id } => client_call("key.reopen.deny", json!({ "id": id })),
            KeyAction::Next {
                action: KeyNextAction::Set { did },
            } => {
                let response = request("key.next.set", json!({ "did": did }))?;
                print_key_state(&response);
                Ok(())
            }
            KeyAction::Protect { method, yes } => key_protect(method, yes),
            KeyAction::Unprotect { yes } => {
                anyhow::ensure!(
                    yes,
                    "this writes the root key to plain files; run again with --yes"
                );
                let response = request("key.unprotect", json!({ "confirm": true }))?;
                println!("{}", render_key_protection(&response));
                Ok(())
            }
            KeyAction::Export { out, passphrase } => key_export(out, passphrase),
            KeyAction::Import {
                file,
                passphrase,
                force,
                dry_run,
            } => key_import(file, passphrase, force, dry_run),
            KeyAction::Delegate { leaf, uses, ttl } => {
                if let Some(notice) = crate::auth_state::notice() {
                    eprintln!("{notice}");
                }
                let uses = (!uses.is_empty()).then_some(uses);
                client_call(
                    "key.delegate",
                    json!({ "leaf": leaf, "uses": uses, "ttl": ttl }),
                )
            }
            KeyAction::Delegations => {
                let response = request("key.delegations", json!({}))?;
                println!("{}", render_delegations(&response));
                Ok(())
            }
            KeyAction::LinkMistsign {
                ttl,
                agreement,
                keystore,
            } => {
                if let Some(notice) = crate::auth_state::notice() {
                    eprintln!("{notice}");
                }
                crate::mistsign::link(ttl.as_deref(), agreement, keystore.as_deref())
            }
            KeyAction::Revoke {
                leaf,
                at,
                reason,
                from,
                output,
            } => key_revoke(leaf, at, reason, from, output),
            KeyAction::Pair { uses, ttl, timeout } => key_pair(uses, ttl, timeout),
            KeyAction::Join { code, uses, yes } => key_join(code, uses, yes),
            KeyAction::Leave => {
                let response = request("key.leave", json!({}))?;
                match response["left"].as_str() {
                    Some(root) => println!("Left {root}. Revoke this device there too."),
                    None => println!("Left the root mistl. Revoke this device there too."),
                }
                Ok(())
            }
        },
        Command::Store { json, action } => match action {
            StoreAction::Put { path } => {
                let abs = canonicalize_or_die(&path);
                store_call(
                    "store.put",
                    json!({ "path": abs.to_string_lossy() }),
                    json,
                    render_cid,
                )
            }
            StoreAction::Get { id, output } => store_call(
                "store.get",
                json!({ "id": id, "output": caller_output(output) }),
                json,
                render_get,
            ),
            StoreAction::Ls => store_call("store.ls", json!({}), json, render_ls),
            StoreAction::PutFile {
                path,
                passphrase,
                passphrase_stdin,
            } => {
                let abs = canonicalize_or_die(&path);
                let passphrase =
                    crate::secret_input::passphrase(passphrase, passphrase_stdin, true)
                        .unwrap_or_else(|error| store_error(error));
                store_call(
                    "store.put-file",
                    json!({ "path": abs.to_string_lossy(), "passphrase": passphrase }),
                    json,
                    render_cid,
                )
            }
            StoreAction::GetFile {
                id,
                passphrase,
                passphrase_stdin,
                output,
            } => {
                let passphrase =
                    crate::secret_input::passphrase(passphrase, passphrase_stdin, false)
                        .unwrap_or_else(|error| store_error(error));
                store_call(
                    "store.get-file",
                    json!({ "cid": id, "passphrase": passphrase, "output": caller_output(output) }),
                    json,
                    render_get_file,
                )
            }
            StoreAction::ParseLink { url } => store_call(
                "store.parse-link",
                json!({ "url": url }),
                json,
                render_parse_link,
            ),
            StoreAction::FetchShare { url, output } => store_call(
                "store.fetch-share",
                json!({ "url": url, "output": caller_output(output) }),
                json,
                render_get,
            ),
            StoreAction::Sandbox { action } => match action {
                StoreSandboxAction::Import { path } => sandbox_import(path, json),
                StoreSandboxAction::Ls => sandbox_list(json),
                StoreSandboxAction::Rm { path } => store_call(
                    "store.sandbox.rm",
                    json!({ "path": path }),
                    json,
                    render_sandbox_rm,
                ),
                StoreSandboxAction::Export { path, output } => store_call(
                    "store.sandbox.export",
                    json!({ "path": path, "output": caller_output(output) }),
                    json,
                    render_sandbox_export,
                ),
            },
            StoreAction::Connect { room } => store_connect(room, json),
            StoreAction::FolderGet { url } => store_folder_get(url, json),
            StoreAction::SandboxImport { path } => sandbox_import(path, json),
            StoreAction::SandboxList => sandbox_list(json),
            StoreAction::FolderSync { action } => match action {
                StoreFolderSyncAction::Start { url, dir } => store_call(
                    "store.folder-sync",
                    json!({ "url": url, "dir": dir }),
                    json,
                    render_folder_sync_start,
                ),
                StoreFolderSyncAction::Ls => store_call(
                    "store.folder-sync.ls",
                    json!({}),
                    json,
                    render_folder_sync_ls,
                ),
                StoreFolderSyncAction::Stop { folder_id } => store_call(
                    "store.folder-sync.stop",
                    json!({ "folder_id": folder_id }),
                    json,
                    render_stopped,
                ),
            },
            StoreAction::FolderShare { action } => match action {
                StoreFolderShareAction::Start {
                    path,
                    passphrase,
                    name,
                    room,
                } => store_folder_share_start(path, passphrase, name, room, json),
                StoreFolderShareAction::Ls => store_call(
                    "store.folder-share.ls",
                    json!({}),
                    json,
                    render_folder_share_ls,
                ),
                StoreFolderShareAction::Stop { folder_id } => store_call(
                    "store.folder-share.stop",
                    json!({ "folder_id": folder_id }),
                    json,
                    render_stopped,
                ),
            },
            StoreAction::FolderAccess { action } => {
                let (cmd, args) = match action {
                    StoreFolderAccessAction::Ls => ("store.folder-access.ls", json!({})),
                    StoreFolderAccessAction::Approve { id, remember } => (
                        "store.folder-access.approve",
                        json!({ "id": id, "remember": remember }),
                    ),
                    StoreFolderAccessAction::Deny { id } => {
                        ("store.folder-access.deny", json!({ "id": id }))
                    }
                    StoreFolderAccessAction::Allow {
                        folder_id,
                        requester,
                    } => (
                        "store.folder-access.allow",
                        json!({ "folder_id": folder_id, "requester": requester }),
                    ),
                    StoreFolderAccessAction::Revoke {
                        folder_id,
                        requester,
                    } => (
                        "store.folder-access.revoke",
                        json!({ "folder_id": folder_id, "requester": requester }),
                    ),
                };
                store_call(cmd, args, json, |response| {
                    serde_json::to_string_pretty(response).unwrap_or_default()
                })
            }
        },
        Command::Stream { action } => match action {
            StreamAction::Start { room, window } => {
                let response = request("stream.start", json!({ "room": room, "window": window }))?;
                println!("{}", serde_json::to_string_pretty(&response)?);
                if let Some(url) = stream_vrchat_url(&response) {
                    println!();
                    if let Some(room) = response.get("room").and_then(Value::as_str) {
                        println!("  Sharing into room {room}. Your own VRChat video player URL:");
                    } else {
                        println!("  Paste this URL into the VRChat video player:");
                    }
                    println!();
                    println!("      {url}");
                    println!();
                }
                Ok(())
            }
            StreamAction::Relay { room } => {
                let response = request("stream.relay.start", json!({ "room": room }))?;
                println!("{}", serde_json::to_string_pretty(&response)?);
                if let Some(url) = stream_vrchat_url(&response) {
                    println!();
                    println!("  Paste this URL into the VRChat video player:");
                    println!();
                    println!("      {url}");
                    println!();
                }
                Ok(())
            }
            StreamAction::Selftest {
                audio,
                width,
                height,
                fps,
                seconds,
            } => {
                let response = request(
                    "stream.selftest.start",
                    json!({ "audio": audio, "width": width, "height": height, "fps": fps, "seconds": seconds }),
                )?;
                println!("{}", serde_json::to_string_pretty(&response)?);
                if let Some(url) = response.get("rtsp_url").and_then(Value::as_str) {
                    println!();
                    println!("  Synthetic feed is live. Verify the RTSP/AVPro path with:");
                    println!();
                    println!("      ffprobe -rtsp_transport tcp {url}");
                    println!("      ffplay  -rtsp_transport tcp {url}");
                    println!();
                    println!("  (open two ffplay windows to confirm multi-viewer fan-out)");
                    println!();
                }
                Ok(())
            }
            StreamAction::Share { room, window } => {
                let response = request(
                    "stream.share.start",
                    json!({ "room": room, "window": window }),
                )?;
                println!("{}", serde_json::to_string_pretty(&response)?);
                if let Some(url) = stream_vrchat_url(&response) {
                    println!();
                    println!("  Sharing into the room. Your own VRChat video player URL:");
                    println!();
                    println!("      {url}");
                    println!();
                }
                Ok(())
            }
            StreamAction::Stop => client_call("stream.stop", json!({})),
            StreamAction::Status => client_call("stream.status", json!({})),
        },
        Command::Escrow { action } => match action {
            EscrowAction::Status => {
                let response = request("escrow.status", json!({}))?;
                println!("{}", render_escrow_status(&response, false)?);
                Ok(())
            }
            EscrowAction::StatusJson => client_call("escrow.status", json!({})),
            EscrowAction::Slots { room } => {
                let (cmd, args) = escrow_slots_request(room);
                let response = request(cmd, args)?;
                println!("{}", render_escrow_slots(&response));
                Ok(())
            }
            EscrowAction::Export { file, rooms, force } => {
                let path = escrow_export_path(&file)?;
                let rooms = (!rooms.is_empty()).then_some(rooms);
                client_call(
                    "escrow.export",
                    json!({"path": path, "rooms": rooms, "overwrite": force}),
                )
            }
            EscrowAction::Import { file, rooms } => {
                let path = canonicalize_or_die(&file);
                let rooms = (!rooms.is_empty()).then_some(rooms);
                client_call("escrow.import", json!({"path": path, "rooms": rooms}))
            }
            EscrowAction::Membership {
                room,
                voters,
                learners,
            } => client_call(
                "escrow.replication.membership",
                json!({"room":room,"voters":voters,"learners":learners}),
            ),
            EscrowAction::Vault { release: None } => client_call("escrow.vault.status", json!({})),
            EscrowAction::Vault {
                release: Some(room),
            } => client_call("escrow.vault.release", json!({ "room": room })),
            EscrowAction::Rooms { action } => match action {
                EscrowRoomsAction::Add { room } => {
                    client_call("escrow.rooms.add", json!({"room":room}))
                }
                EscrowRoomsAction::Remove { room } => {
                    client_call("escrow.rooms.remove", json!({"room":room}))
                }
                EscrowRoomsAction::List => client_call("escrow.rooms.list", json!({})),
            },
        },
        Command::Authz { json, action } => authz_call(action, json),
        Command::Chat { action } => match action {
            ChatAction::Rooms => client_call("chat.rooms", json!({})),
            ChatAction::Log { room, limit } => {
                client_call("chat.log", json!({ "room": room, "limit": limit }))
            }
        },
        Command::Ai { action } => match action {
            AiAction::External { action } => match action {
                AiExternalAction::Apply { owner } => {
                    let value: Value = serde_json::from_reader(std::io::stdin().lock())
                        .context("reading external apply JSON from stdin")?;
                    client_call(
                        "ai.external.apply",
                        crate::ai::external::stdin_payload(&owner, value)?,
                    )
                }
                AiExternalAction::Remove { owner } => {
                    client_call("ai.external.remove", json!({"owner": owner}))
                }
                AiExternalAction::Get { owner } => {
                    client_call("ai.external.get", json!({"owner": owner}))
                }
            },
            AiAction::Chat {
                prompt,
                model,
                reasoning_effort,
                json,
            } => {
                let response = request(
                    "ai.chat",
                    json!({ "prompt": prompt, "model": model, "reasoning_effort": reasoning_effort }),
                )?;
                println!("{}", render_ai_chat(&response, json)?);
                Ok(())
            }
            AiAction::Speech(args) => {
                crate::ai::media_cli::run(crate::ai::media_cli::Action::Speech(args), || {
                    request("ai.serve.start", json!({}))
                })
            }
            AiAction::Voices(args) => {
                crate::ai::media_cli::run(crate::ai::media_cli::Action::Voices(args), || {
                    request("ai.serve.start", json!({}))
                })
            }
            AiAction::Transcribe(args) => {
                crate::ai::media_cli::run(crate::ai::media_cli::Action::Transcribe(args), || {
                    request("ai.serve.start", json!({}))
                })
            }
            AiAction::Image { action } => {
                crate::ai::media_cli::run(crate::ai::media_cli::Action::Image(action), || {
                    request("ai.serve.start", json!({}))
                })
            }
            AiAction::Video { action } => {
                crate::ai::media_cli::run(crate::ai::media_cli::Action::Video(action), || {
                    request("ai.serve.start", json!({}))
                })
            }
            AiAction::Music { action } => {
                crate::ai::media_cli::run(crate::ai::media_cli::Action::Music(action), || {
                    request("ai.serve.start", json!({}))
                })
            }
            AiAction::ThreeD { action } => {
                crate::ai::media_cli::run(crate::ai::media_cli::Action::ThreeD(action), || {
                    request("ai.serve.start", json!({}))
                })
            }
            AiAction::Status => {
                let response = request("ai.status", json!({}))?;
                println!("{}", serde_json::to_string_pretty(&response)?);
                if let Some(note) = ai_external_note(&response) {
                    eprintln!("{note}");
                }
                Ok(())
            }
            AiAction::Models => client_call("ai.models", json!({})),
            AiAction::Provide { action } => match action {
                AiToggleAction::Start => client_call("ai.provide.start", json!({})),
                AiToggleAction::Stop => client_call("ai.provide.stop", json!({})),
            },
            AiAction::Serve { action } => match action {
                AiToggleAction::Start => client_call("ai.serve.start", json!({})),
                AiToggleAction::Stop => client_call("ai.serve.stop", json!({})),
            },
        },
        Command::Sched { action } => match action {
            SchedAction::Add {
                name,
                schedule,
                command,
                disabled,
            } => sched_save_call(
                "sched.add",
                json!({ "name": name, "schedule": schedule, "command": command, "enabled": !disabled }),
            ),
            SchedAction::Ls { json: true } => client_call("sched.ls", json!({})),
            SchedAction::Ls { json: false } => {
                let response = request("sched.ls", json!({}))?;
                println!("{}", render_sched_ls(&response));
                if let Some(note) = sched_paused_note(&response) {
                    eprintln!("{note}");
                }
                Ok(())
            }
            SchedAction::Set {
                id,
                name,
                schedule,
                command,
            } => sched_save_call(
                "sched.set",
                json!({ "id": id, "name": name, "schedule": schedule, "command": command }),
            ),
            SchedAction::Rm { id } => client_call("sched.rm", json!({ "id": id })),
            SchedAction::Enable { id } => {
                sched_save_call("sched.enable", json!({ "id": id, "enabled": true }))
            }
            SchedAction::Disable { id } => {
                client_call("sched.enable", json!({ "id": id, "enabled": false }))
            }
            SchedAction::Run { id } => client_call("sched.run", json!({ "id": id })),
            SchedAction::Logs { id, limit } => {
                let response = request(
                    "sched.logs",
                    json!({ "id": id, "limit": limit.unwrap_or(20) }),
                )?;
                println!("{}", render_sched_logs(&response));
                Ok(())
            }
            SchedAction::Next { expr, n, json } => {
                let args = json!({ "schedule": expr, "n": n.unwrap_or(5) });
                if json {
                    return client_call("sched.next", args);
                }
                let response = request("sched.next", args)?;
                println!("{}", render_sched_next(&response));
                Ok(())
            }
        },
        Command::Bot { action } => match action {
            BotAction::List => {
                let response = request("bot.list", json!({}))?;
                println!("{}", render_bot_ls(&response));
                Ok(())
            }
            BotAction::Run { id } => client_call("bot.run", json!({ "id": id })),
            BotAction::Enable { id } => client_call("bot.enable", json!({ "id": id })),
            BotAction::Disable { id } => client_call("bot.disable", json!({ "id": id })),
            BotAction::Logs { id, limit } => {
                let response = request(
                    "bot.logs",
                    json!({ "id": id, "limit": limit.unwrap_or(20) }),
                )?;
                println!("{}", render_bot_logs(&response));
                Ok(())
            }
            BotAction::Items { id, limit } => client_call(
                "bot.items",
                json!({ "id": id, "limit": limit.unwrap_or(20) }),
            ),
            BotAction::Status => client_call("bot.status", json!({})),
        },
        Command::Nostr { action } => match action {
            NostrAction::Status { json } => {
                let response = request("nostr.status", json!({}))?;
                println!("{}", render_nostr_status(&response, json)?);
                Ok(())
            }
            NostrAction::Start {
                common,
                standalone,
                json,
            } => {
                let mut scope = match (common, standalone) {
                    (true, _) => Some("common"),
                    (_, true) => Some("standalone"),
                    _ => None,
                };
                // Scripts get the same explanation as an error from the daemon.
                if scope.is_none()
                    && !json
                    && std::io::stdin().is_terminal()
                    && std::io::stderr().is_terminal()
                {
                    let status = request("nostr.status", json!({}))?;
                    if status["running"] == false && status["common"] == true {
                        eprintln!(
                            "Who shares this Nostr relay?\n\n{}\n",
                            crate::nostr::SCOPE_HELP
                        );
                        eprint!("Type common or standalone (anything else cancels): ");
                        let mut answer = String::new();
                        std::io::stdin().read_line(&mut answer)?;
                        scope = Some(nostr_scope_answer(&answer)?);
                    }
                }
                let response = request("nostr.start", json!({ "scope": scope }))?;
                println!("{}", render_nostr_status(&response, json)?);
                Ok(())
            }
            NostrAction::Stop { json } => {
                let response = request("nostr.stop", json!({}))?;
                println!("{}", render_nostr_status(&response, json)?);
                Ok(())
            }
            NostrAction::Query {
                filters,
                kinds,
                authors,
                limit,
                json,
            } => {
                let mut parsed = Vec::new();
                for filter in filters {
                    let value: Value =
                        serde_json::from_str(&filter).context("invalid --filter JSON")?;
                    if !value.is_object() {
                        bail!("--filter must be a JSON object");
                    }
                    parsed.push(value);
                }
                if !kinds.is_empty() || !authors.is_empty() {
                    let mut filter = serde_json::Map::new();
                    if !kinds.is_empty() {
                        filter.insert("kinds".into(), json!(kinds));
                    }
                    if !authors.is_empty() {
                        filter.insert("authors".into(), json!(authors));
                    }
                    parsed.push(Value::Object(filter));
                }
                let mut args = serde_json::Map::new();
                if !parsed.is_empty() {
                    args.insert("filters".into(), Value::Array(parsed));
                }
                if let Some(limit) = limit {
                    args.insert("limit".into(), json!(limit));
                }
                let response = request("nostr.query", Value::Object(args))?;
                let rendered = render_nostr_events(&response, json)?;
                if !rendered.is_empty() {
                    println!("{rendered}");
                }
                Ok(())
            }
        },
        Command::Vm { json, action } => vm_call(action, json),
        Command::Upload {
            dir,
            name,
            entry,
            spa,
            coi,
            no_coi,
            dry_run,
            json,
        } => {
            let abs = canonicalize_or_die(&dir);
            let coi = match (coi, no_coi) {
                (true, _) => Some(true),
                (_, true) => Some(false),
                _ => None,
            };
            let args = json!({
                "path": abs.to_string_lossy(), "name": name, "entry": entry,
                "spa": spa, "coi": coi, "dry_run": dry_run,
            });
            web_call("web.publish", args, json)
        }
        Command::Web { json, action } => web_action(action, json),
        Command::Tunnel { action } => match action {
            TunnelAction::Status => client_call("tunnel.status", json!({})),
            TunnelAction::Start => client_call("tunnel.start", json!({})),
            TunnelAction::Stop => client_call("tunnel.stop", json!({})),
            TunnelAction::Room {
                id,
                list,
                new,
                join,
                leave,
            } => {
                if let Some(room) = join {
                    client_call("tunnel.room.join", json!({"room":room}))
                } else if let Some(room) = leave {
                    client_call("tunnel.room.leave", json!({"room":room}))
                } else if list {
                    client_call("tunnel.room.list", json!({}))
                } else if new {
                    let response = request("tunnel.room.new", json!({}))?;
                    let room = response
                        .get("room")
                        .and_then(Value::as_str)
                        .unwrap_or("(none)");
                    println!("room: {room}");
                    Ok(())
                } else if let Some(id) = id {
                    client_call("tunnel.room.set", json!({ "room": id }))
                } else {
                    let response = request("tunnel.status", json!({}))?;
                    let room = response
                        .get("room")
                        .and_then(Value::as_str)
                        .unwrap_or("(none)");
                    println!("room: {room}");
                    if let Some(rooms) = response["rooms"].as_array().filter(|r| r.len() > 1) {
                        for row in rooms {
                            let marker = if row["primary"] == true { "*" } else { " " };
                            let state = row["error"].as_str().unwrap_or_else(|| {
                                if row["running"] != true {
                                    "stopped"
                                } else {
                                    row["join_state"].as_str().unwrap_or("running")
                                }
                            });
                            println!("{marker} {} ({state})", row["room"].as_str().unwrap_or("-"));
                        }
                    }
                    Ok(())
                }
            }
            TunnelAction::Serve { room, forwards } => {
                if forwards.is_empty() {
                    bail!("provide at least one forward, e.g. `mistl tunnel serve 22`");
                }
                let selected = start_tunnel_room(room.as_deref())?;
                println!("room: {selected}");
                for f in &forwards {
                    let (proto, addr, _fallback_port) = forward_args::parse_forward(f);
                    let target = forward_args::forward_key(proto, addr);
                    request(
                        "tunnel.forward.add",
                        json!({
                            "room": selected,
                            "direction": "serve",
                            "proto": proto,
                            "addr": addr,
                            "listen_port": -1,
                            "target": target,
                        }),
                    )?;
                    println!("serving {target}");
                }
                eprintln!(
                    "To share it, run `mistl tunnel invite {}{}`.",
                    room.map(|r| format!("--room {r} ")).unwrap_or_default(),
                    forwards.join(" ")
                );
                Ok(())
            }
            TunnelAction::Connect { room, forwards } => {
                if forwards.is_empty() {
                    bail!(
                        "provide at least one forward, e.g. `mistl tunnel connect <room> 10022:22`"
                    );
                }
                let room = start_tunnel_room(Some(&room))?;
                for f in &forwards {
                    let (proto, listen_port, target) = forward_args::parse_connect_forward(f);
                    // Record the loopback address the listener binds by default.
                    let addr = if listen_port > 0 {
                        format!("127.0.0.1:{listen_port}")
                    } else {
                        String::new()
                    };
                    request(
                        "tunnel.forward.add",
                        json!({
                            "room": room,
                            "direction": "connect",
                            "proto": proto,
                            "addr": addr,
                            "listen_port": listen_port,
                            "target": target,
                        }),
                    )?;
                    println!("connecting {target} (local port {listen_port})");
                }
                Ok(())
            }
            TunnelAction::Invite {
                room,
                targets,
                name,
                json,
            } => {
                // The session must run for the link to name this node and room.
                let room = start_tunnel_room(room.as_deref())?;
                let mut served = request("tunnel.status", json!({}))?;
                if let Some(rows) = served["forwards"].as_array_mut() {
                    rows.retain(|row| row["room"] == room);
                }
                let mut keys = Vec::new();
                for target in &targets {
                    let (key, serve) = invite_target(target, &served);
                    if let Some(mut forward) = serve {
                        forward["room"] = json!(room);
                        request("tunnel.forward.add", forward)?;
                        if !json {
                            eprintln!("serving {key}");
                        }
                    }
                    keys.push(key);
                }
                let args = json!({ "targets": keys, "name": name, "room": room });
                if json {
                    return client_call("tunnel.invite.create", args);
                }
                let response = request("tunnel.invite.create", args)?;
                let link = response["link"].as_str().context("missing invite link")?;
                println!("{link}");
                eprintln!(
                    "Share this link privately. You still approve each connection: \
                     `mistl tunnel approve` lists the requests, or use the dashboard."
                );
                Ok(())
            }
            TunnelAction::Join { link, port, json } => {
                let link = if link == "-" {
                    let mut line = String::new();
                    std::io::stdin()
                        .read_line(&mut line)
                        .context("reading the invite link from stdin")?;
                    line
                } else {
                    link
                };
                let args = json!({ "link": link, "listen_port": port });
                if json {
                    return client_call("tunnel.invite.join", args);
                }
                let response = request("tunnel.invite.join", args)?;
                println!("{}", render_tunnel_join(&response));
                Ok(())
            }
            TunnelAction::Ls => {
                let response = request("tunnel.status", json!({}))?;
                println!("{}", render_tunnel_forwards(&response));
                Ok(())
            }
            TunnelAction::Rm { room, target } => client_call(
                "tunnel.forward.remove",
                json!({ "room": room, "target": target }),
            ),
            TunnelAction::Propose {
                room,
                peer_id,
                forward,
            } => {
                // Parsed with the same connect-side grammar `tunnel connect`
                // uses, so `10022:22` means the same thing in both.
                let (proto, listen_port, target) = forward_args::parse_connect_forward(&forward);
                client_call(
                    "tunnel.forward.propose",
                    json!({
                        "room": room,
                        "peer_id": peer_id,
                        "proto": proto,
                        "listen_port": listen_port,
                        "target": target,
                    }),
                )
            }
            TunnelAction::Approve { id: None, .. } | TunnelAction::Deny { id: None, .. } => {
                let response = request("tunnel.status", json!({}))?;
                println!("{}", render_tunnel_pending(&response));
                Ok(())
            }
            TunnelAction::Approve {
                id: Some(id),
                remember,
            } => client_call(
                "tunnel.auth.approve",
                json!({ "id": id, "remember": remember }),
            ),
            TunnelAction::Deny {
                id: Some(id),
                remember,
            } => client_call(
                "tunnel.auth.deny",
                json!({ "id": id, "remember": remember }),
            ),
            TunnelAction::Accept { req_id } => {
                client_call("tunnel.forward.accept", json!({ "req_id": req_id }))
            }
            TunnelAction::Reject { req_id } => {
                client_call("tunnel.forward.reject", json!({ "req_id": req_id }))
            }
            TunnelAction::Trust { revoke } => match revoke {
                Some(key) => {
                    let (peer_id, forward_key) = key.split_once('@').with_context(|| {
                        format!(
                            "--revoke expects <peer_id>@<forward_key> (got {key:?}); \
                             see the PEER and TARGET columns `mistl tunnel trust` prints"
                        )
                    })?;
                    client_call(
                        "tunnel.trust.revoke",
                        json!({ "key": { "peer_id": peer_id, "forward_key": forward_key } }),
                    )
                }
                None => {
                    let response = request("tunnel.status", json!({}))?;
                    println!("{}", render_tunnel_trust(&response));
                    Ok(())
                }
            },
            TunnelAction::Rule { action } => {
                let is_list = matches!(&action, TunnelRuleAction::Ls);
                let (cmd, args) = tunnel_rule_request(action);
                if is_list {
                    let response = request(cmd, args)?;
                    println!("{}", render_tunnel_rules(&response));
                    Ok(())
                } else {
                    client_call(cmd, args)
                }
            }
            TunnelAction::Tui => crate::tunnel::tui::run(),
        },
        Command::Lm(args) => crate::lm::run(args),
        Command::Agent(args) => crate::agent::run(args),
        Command::Board(args) => crate::board::cli::run(args),
        Command::Companion(args) => crate::companion::cli::run(args),
        Command::Agentnet { action } => match action {
            AgentnetAction::Status { net } => client_call("agentnet.status", json!({ "net": net })),
            AgentnetAction::Peers { net } => client_call("agentnet.peers", json!({ "net": net })),
            AgentnetAction::Agreements { net, limit } => {
                client_call("agentnet.agreements", json!({ "net": net, "limit": limit }))
            }
            AgentnetAction::VerifyAgreement { file } => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&crate::agentnet::verify_file(&file)?)?
                );
                Ok(())
            }
            AgentnetAction::Call {
                cap,
                input,
                to,
                timeout,
                net,
            } => {
                let input = serde_json::from_str(&input).unwrap_or(Value::String(input));
                client_call(
                    "agentnet.call",
                    json!({ "cap": cap, "input": input, "to": to, "timeout": timeout, "net": net }),
                )
            }
            AgentnetAction::Publish { topic, data, net } => {
                let data = serde_json::from_str(&data).unwrap_or(Value::String(data));
                client_call(
                    "agentnet.publish",
                    json!({ "topic": topic, "data": data, "net": net }),
                )
            }
            AgentnetAction::Subscribe { topic, net } => {
                client_call("agentnet.subscribe", json!({ "topic": topic, "net": net }))
            }
            AgentnetAction::Poll { topic, net, wait } => {
                let response = request(
                    "agentnet.poll",
                    json!({ "topic": topic, "net": net, "wait_secs": wait }),
                )?;
                let publication = response
                    .get("publication")
                    .context("missing agentnet publication")?;
                if !publication.is_null() {
                    println!("{publication}");
                }
                Ok(())
            }
            AgentnetAction::Hook { action } => match action {
                AgentnetHookAction::Add { pattern, url, net } => client_call(
                    "agentnet.hook.add",
                    json!({ "pattern": pattern, "url": url, "net": net }),
                ),
                AgentnetHookAction::Ls { net } => {
                    client_call("agentnet.hook.ls", json!({ "net": net }))
                }
                AgentnetHookAction::Rm { id } => {
                    client_call("agentnet.hook.rm", json!({ "id": id }))
                }
            },
            AgentnetAction::Net { action } => match action {
                AgentnetNetAction::Create { name } => {
                    client_call("agentnet.net.create", json!({ "name": name }))
                }
                AgentnetNetAction::Invite {
                    net,
                    did,
                    ttl,
                    role,
                } => {
                    let response = request(
                        "agentnet.net.invite",
                        json!({ "net": net, "did": did, "ttl": ttl, "role": role }),
                    )?;
                    println!(
                        "{}",
                        response["invite"]
                            .as_str()
                            .context("missing agentnet invite")?
                    );
                    Ok(())
                }
                AgentnetNetAction::Join { invite } => {
                    client_call("agentnet.net.join", json!({ "invite": invite }))
                }
                AgentnetNetAction::Leave { net } => {
                    client_call("agentnet.net.leave", json!({ "net": net }))
                }
                AgentnetNetAction::Revoke { net, did } => {
                    client_call("agentnet.net.revoke", json!({ "net": net, "did": did }))
                }
                AgentnetNetAction::List => client_call("agentnet.net.list", json!({})),
                AgentnetNetAction::Policy {
                    net,
                    accept,
                    allow,
                    deny,
                    clear_allow,
                    clear_deny,
                } => {
                    let allow = (!allow.is_empty() || clear_allow).then_some(allow);
                    let deny = (!deny.is_empty() || clear_deny).then_some(deny);
                    client_call(
                        "agentnet.net.policy",
                        json!({ "net": net, "accept": accept, "allow": allow, "deny": deny }),
                    )
                }
            },
        },
        Command::Ui => open_dashboard(),
        Command::Status { brief } => status_overview(brief),
        Command::Diag { action } => {
            let result = match action {
                DiagAction::Storage => request("diag.storage", json!({}))?,
                DiagAction::Ai { model } => request("diag.ai", json!({ "model": model }))?,
            };
            println!("{}", serde_json::to_string_pretty(&result)?);
            if result["ok"] != true {
                bail!("{} check failed", result["check"].as_str().unwrap_or("the"));
            }
            Ok(())
        }
        Command::Config { action } => match action {
            ConfigAction::Show => client_call("config.show", json!({})),
            ConfigAction::Get { path } => client_call("config.get", json!({"path": path})),
            ConfigAction::Set { path, value } => {
                // Accept JSON for typed values; fall back to a plain string
                // ("30" stays a number, "native" a string). An empty value
                // (also the JSON form `""`, since some shells can't pass a
                // truly empty argument) clears optional fields.
                let value = match serde_json::from_str(&value) {
                    _ if value.is_empty() => Value::Null,
                    Ok(Value::String(s)) if s.is_empty() => Value::Null,
                    Ok(parsed) => parsed,
                    Err(_) => Value::String(value),
                };
                let response = request("config.set", json!({ "path": path, "value": value }))?;
                println!("{}", serde_json::to_string_pretty(&response)?);
                if let Some(applies) = response.get("applies").and_then(Value::as_str)
                    && applies != "next service start"
                    && applies != "applied immediately"
                {
                    if applies == "auto restart" {
                        println!(
                            "note: the daemon will restart automatically after saving, once streams and tunnel connections are idle"
                        );
                    } else {
                        println!("note: this change takes effect after a {applies}");
                    }
                }
                Ok(())
            }
        },
        Command::Update { action } => match action.unwrap_or(UpdateAction::Check) {
            UpdateAction::Check => {
                let response = request("update.check", json!({}))?;
                println!("{}", serde_json::to_string_pretty(&response)?);
                if response.get("update_available").and_then(Value::as_bool) == Some(true) {
                    let latest = response
                        .get("latest")
                        .and_then(Value::as_str)
                        .unwrap_or("?");
                    println!();
                    if response.get("asset_available").and_then(Value::as_bool) == Some(false) {
                        let notes = response
                            .get("notes_url")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        println!("  v{latest} is available but has no binary for this platform.");
                        println!("  Download it manually: {notes}");
                    } else {
                        println!("  Run `mistl update apply` to install v{latest}.");
                    }
                    println!();
                }
                Ok(())
            }
            UpdateAction::List { limit } => {
                let response = request("update.releases", json!({ "limit": limit }))?;
                println!("{:<32} {:<10} NOTES", "VERSION", "DATE");
                if let Some(releases) = response.get("releases").and_then(Value::as_array) {
                    for release in releases {
                        let mut version = release["version"].as_str().unwrap_or("?").to_string();
                        if release["current"].as_bool() == Some(true) {
                            version.push_str(" * current");
                        }
                        if release["prerelease"].as_bool() == Some(true) {
                            version.push_str(" (pre)");
                        }
                        if release["asset_available"].as_bool() == Some(false) {
                            version.push_str(" (no binary)");
                        }
                        let date = release["published_at"].as_str().unwrap_or("-");
                        let date = date.split('T').next().unwrap_or("-");
                        let notes = release["notes_url"].as_str().unwrap_or("");
                        println!("{version:<32} {date:<10} {notes}");
                    }
                }
                Ok(())
            }
            UpdateAction::Apply { version, restart } => update_apply_cli(version, restart),
            UpdateAction::Install { version, restart } => update_apply_cli(Some(version), restart),
            UpdateAction::Status => client_call("update.status", json!({})),
            UpdateAction::RestoreState { json } => crate::update::cmd_restore_state(json),
        },
        Command::Install {
            no_autostart,
            no_path,
        } => install_cli(!no_autostart, !no_path),
        Command::Uninstall => {
            crate::install::uninstall()?;
            println!("mistl uninstalled (per-user install, shortcut, and autostart removed)");
            Ok(())
        }
        Command::Autostart { action } => match action {
            AutostartAction::Enable => {
                crate::install::set_autostart(true)?;
                println!("autostart enabled: the mistl daemon will start at login");
                Ok(())
            }
            AutostartAction::Disable => {
                crate::install::set_autostart(false)?;
                println!("autostart disabled");
                Ok(())
            }
            AutostartAction::Status => {
                let on = crate::install::autostart_enabled();
                println!("autostart: {}", if on { "enabled" } else { "disabled" });
                Ok(())
            }
        },
        Command::Path { action } => match action {
            PathAction::Enable => {
                crate::install::set_cli_path(true)?;
                println!("PATH: enabled (open a new terminal to use `mistl` anywhere)");
                Ok(())
            }
            PathAction::Disable => {
                crate::install::set_cli_path(false)?;
                println!("PATH: disabled (takes effect in new terminals)");
                Ok(())
            }
            PathAction::Status => {
                let on = crate::install::cli_path_enabled();
                println!("PATH: {}", if on { "enabled" } else { "disabled" });
                Ok(())
            }
        },
    }
}

/// `mistl network on`: switch, then wait for the daemon to come back with
/// connections on, so the next command can use them right away.
fn network_on_cli() -> Result<()> {
    let response = request("network.set", json!({"enabled": true}))?;
    if response["restart_required"] != true {
        println!("{}", serde_json::to_string_pretty(&response)?);
        return Ok(());
    }
    eprintln!("mistl: turning external connections on...");
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(300));
        // Never start a second daemon while this one restarts.
        if let Ok(status) = daemon::ipc::client_request("network.status", json!({}))
            && status["state"] == "on"
        {
            println!("{}", serde_json::to_string_pretty(&status)?);
            return Ok(());
        }
    }
    println!("{}", serde_json::to_string_pretty(&response)?);
    eprintln!("mistl: still switching; check `mistl network status` in a moment");
    Ok(())
}

fn daemon_restart_cli(no_wait: bool) -> Result<()> {
    if no_wait {
        return client_call("daemon.restart", json!({}));
    }
    let status = daemon::ipc::client_request("daemon.status", json!({}))?;
    let previous = daemon_build_snapshot(&status)?;
    daemon::ipc::client_request("daemon.restart", json!({}))?;
    let current = wait_for_daemon_restart(&previous)?;
    let response = json!({
        "restarted": true,
        "pid": current["pid"],
        "version": current["version"],
        "build_id": current["build_id"],
        "previous": previous,
    });
    println!("{}", serde_json::to_string_pretty(&response)?);
    Ok(())
}

fn daemon_build_snapshot(status: &Value) -> Result<Value> {
    let pid = status["pid"]
        .as_u64()
        .context("missing PID in daemon status")?;
    Ok(json!({
        "pid": pid,
        "version": status["build"].get("version").unwrap_or(&status["version"]),
        "build_id": status["build"]["build_id"],
    }))
}

fn wait_for_daemon_restart(previous: &Value) -> Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let previous_pid = previous["pid"].as_u64();
    let (ready, response) = std::sync::mpsc::channel();
    // A blocking IPC call can outlast the remaining wait budget.
    std::thread::spawn(move || {
        while Instant::now() < deadline {
            if let Ok(status) = daemon::ipc::client_request("daemon.status", json!({}))
                && Instant::now() < deadline
                && status["pid"]
                    .as_u64()
                    .is_some_and(|pid| Some(pid) != previous_pid)
            {
                let _ = ready.send(daemon_build_snapshot(&status));
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    });
    response
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .context("the daemon did not come back within 30s; check `mistl daemon status`")?
}

fn update_apply_cli(version: Option<String>, restart: bool) -> Result<()> {
    let explicit = version
        .as_deref()
        .is_some_and(|version| !version.is_empty());
    let args = json!({ "version": version, "restart": restart });
    let response = if restart {
        let previous = daemon_build_snapshot(&request_or_start("daemon.status", json!({}))?)?;
        let response = daemon::ipc::client_request("update.apply", args)?;
        if response["restart"] == "scheduled" {
            let current = wait_for_daemon_restart(&previous)?;
            if let Some(expected) = response["to"].as_str()
                && current["version"].as_str() != Some(expected)
            {
                let actual = current["version"].as_str().unwrap_or("unknown");
                bail!(
                    "the daemon restarted with version {actual}, but the update staged {expected}"
                );
            }
        }
        response
    } else {
        request("update.apply", args)?
    };
    println!("{}", serde_json::to_string_pretty(&response)?);
    if explicit
        && response["downgrade"].as_bool() == Some(true)
        && response["auto_apply"].as_bool() == Some(true)
    {
        println!(
            "Note: auto-update is on and will move to the newest release at the next check. Turn it off with `mistl config set update.auto_apply false`."
        );
    }
    Ok(())
}

#[cfg(test)]
mod update_cli_tests {
    use super::*;

    #[test]
    fn update_list_parses_default_and_explicit_limits() {
        for (args, expected) in [
            (vec!["mistl", "update", "list"], 20),
            (vec!["mistl", "update", "list", "--limit", "5"], 5),
        ] {
            let parsed = Cli::try_parse_from(args).unwrap();
            assert!(matches!(parsed.command,
                Some(Command::Update { action: Some(UpdateAction::List { limit }) }) if limit == expected));
        }
        assert!(Cli::try_parse_from(["mistl", "update", "list", "--limit", "invalid"]).is_err());
    }

    #[test]
    fn update_apply_and_install_parse_versions_and_restart() {
        for restart in [false, true] {
            for version in [None, Some("v1.2.3-beta.1")] {
                let mut args = vec!["mistl", "update", "apply"];
                if let Some(version) = version {
                    args.extend(["--version", version]);
                }
                if restart {
                    args.push("--restart");
                }
                let parsed = Cli::try_parse_from(args).unwrap();
                assert!(matches!(parsed.command,
                    Some(Command::Update { action: Some(UpdateAction::Apply { version: actual, restart: flag }) })
                    if actual.as_deref() == version && flag == restart));
            }
            let mut args = vec!["mistl", "update", "install", "1.0.0"];
            if restart {
                args.push("--restart");
            }
            let parsed = Cli::try_parse_from(args).unwrap();
            assert!(matches!(parsed.command,
                Some(Command::Update { action: Some(UpdateAction::Install { version, restart: flag }) })
                if version == "1.0.0" && flag == restart));
        }
        assert!(Cli::try_parse_from(["mistl", "update", "install"]).is_err());
        assert!(Cli::try_parse_from(["mistl", "update", "apply", "--version"]).is_err());
        let parsed = Cli::try_parse_from(["mistl", "update"]).unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Update { action: None })
        ));
    }
}

/// `mistl install`: copy this exe into the fixed per-user location, add a
/// Start Menu shortcut, and enable login autostart (`--no-autostart` turns it off). Runs
/// in the client process directly -- it must work from a freshly-downloaded
/// exe with no daemon running yet.
fn install_cli(enable_autostart: bool, add_to_path: bool) -> Result<()> {
    let exe = crate::install::install(enable_autostart, add_to_path)?;
    println!("installed: {}", exe.display());
    if enable_autostart {
        println!("autostart: enabled (the mistl daemon starts at login)");
    }
    if crate::install::cli_path_enabled() {
        println!("PATH: enabled (open a new terminal to run `mistl` from anywhere)");
    }
    println!();
    println!("  Run `mistl` or use the Start Menu shortcut to open the dashboard.");
    println!("  You can delete the copy you just ran; the installed one is used from now on.");
    println!();
    Ok(())
}

/// One combined, human-scannable status snapshot.
fn status_overview(brief: bool) -> Result<()> {
    // The stream call goes first so its auto-start covers daemon.status
    // (which is exempt from auto-start by design).
    let stream = request("stream.status", json!({}))?;
    let daemon = daemon::ipc::client_request("daemon.status", json!({}))?;
    let ai = request("ai.status", json!({}))?;
    let update_status = daemon::ipc::client_request("update.status", json!({})).ok();
    let update = status_update(
        &crate::runtime::build_info(),
        &daemon,
        update_status.as_ref(),
    );
    if brief {
        let overview = status_brief(&daemon, &stream, &ai, &update);
        println!("{}", serde_json::to_string(&overview)?);
        return Ok(());
    }
    let overview = json!({
        "daemon": daemon,
        "stream": stream,
        "ai": ai,
        "update": update,
    });
    println!("{}", serde_json::to_string_pretty(&overview)?);
    if let Some(note) = network_off_note(&daemon) {
        eprintln!("{note}");
    }
    if let Some(note) = rooms_waiting_note(&daemon) {
        eprintln!("{note}");
    }
    if let Some(note) = local_link_note(&daemon) {
        eprintln!("{note}");
    }
    Ok(())
}

/// Next step for `mistl status` while external connections are OFF, which is
/// how a fresh install starts.
fn network_off_note(daemon: &Value) -> Option<&'static str> {
    (daemon["network"]["state"] == "off").then_some(
        "note: external connections are OFF; chat, tunnels, the AI network and sharing with \
         other PCs need them. Turn them on with `mistl network on`",
    )
}

/// Browsers without WebRTC were let in, but cannot connect.
fn local_link_note(daemon: &Value) -> Option<String> {
    let link = &daemon["peer_relay"]["local_link"];
    (daemon["network"]["state"] == "on" && link["listening"] == false).then(|| {
        format!(
            "note: not listening on {} for browsers without WebRTC. If this does not change, \
             another program uses the port: stop it, or set peer_relay.local_listen here and \
             the same port in the app",
            link["listen"].as_str().unwrap_or_default()
        )
    })
}

/// Held rooms whose session has not started, typically because no signaling
/// relay is reachable. Silent for daemons that do not report `rooms`.
fn rooms_waiting_note(daemon: &Value) -> Option<String> {
    let total = daemon["rooms"]["total"].as_u64()?;
    let joined = daemon["rooms"]["joined"].as_u64()?;
    (joined < total).then(|| {
        format!(
            "note: {joined} of {total} rooms joined; the others are waiting for a connection to \
             a signaling relay and have no peers until then. If this does not change, check the \
             network and run `mistl daemon restart`"
        )
    })
}

/// Human-readable explanation for an `ai.status` response whose external
/// connections are blocked (so zero models / no peers are not a mystery).
/// Uses the daemon's own reason, the same text `mistl ai models` fails with.
fn ai_external_note(ai: &Value) -> Option<String> {
    let external = ai.get("external")?;
    if external["enabled"] != false {
        return None;
    }
    let reason = external["reason"]
        .as_str()
        .unwrap_or("external connections are OFF");
    Some(format!(
        "note: external connections are {} ({reason}); no models or peers are available until they are on",
        external["state"].as_str().unwrap_or("off").to_uppercase()
    ))
}

fn status_update(cli_build: &Value, daemon: &Value, update_status: Option<&Value>) -> Value {
    let restart_required = cli_build["build_id"] != daemon["build"]["build_id"];
    let mut update = json!({
        "cli_version": cli_build["version"],
        "daemon_version": daemon["build"].get("version").unwrap_or(&daemon["version"]),
        "restart_required": restart_required,
    });
    if restart_required {
        update["hint"] =
            json!("run `mistl daemon restart` to switch the daemon to the CLI's version");
    }
    if let Some(status) = update_status {
        if let Some(staged) = status["staged"].as_str() {
            update["staged_version"] = json!(staged);
        }
        if let Some(auto_restart) = status["auto_restart"].as_bool() {
            update["auto_restart"] = json!(auto_restart);
        }
        // Why a staged update has not been restarted into yet.
        if let Some(waiting) = status["restart_blocked_by"]
            .as_array()
            .filter(|reasons| status["staged"].is_string() && !reasons.is_empty())
        {
            update["restart_blocked_by"] = json!(waiting);
        }
    }
    update
}

fn status_brief(daemon: &Value, stream: &Value, ai: &Value, update: &Value) -> Value {
    let model_count = |models: &Value| models.as_array().map_or(0, Vec::len);
    let remote = &ai["remote_provider"];
    let remote_provider = remote.as_object().map(|_| {
        json!({
            "node_id": remote["node_id"],
            "models": model_count(&remote["models"]),
        })
    });
    let rooms: Vec<_> = ai["rooms"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|room| {
            json!({
                "room": room["room"],
                "joined": room["joined"],
                "join_state": room["join_state"],
                "peers": room["peers"],
                "models": model_count(&room["models"]),
            })
        })
        .collect();
    let recent_errors = ai["recent_requests"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|request| request["status"] == "error")
        .count();
    json!({
        "daemon": {
            "version": update["daemon_version"],
            "pid": daemon["pid"],
            "uptime_secs": daemon["uptime_secs"],
            "network": daemon["network"]["state"],
            "rooms": daemon["rooms"],
        },
        "update": update,
        "ai": {
            "serving": ai["serving"],
            "providing": ai["providing"],
            "connected_peers": ai["connected_peers"],
            "external": ai["external"],
            "models": ai["models"],
            "remote_provider": remote_provider,
            "rooms": rooms,
            "recent_errors": recent_errors,
        },
        "stream": { "running": stream["running"] },
    })
}

#[cfg(test)]
mod status_cli_tests {
    use super::*;

    #[test]
    fn parses_restart_wait_and_status_brief_flags() {
        for flag in [false, true] {
            let mut args = vec!["mistl", "daemon", "restart"];
            if flag {
                args.push("--no-wait");
            }
            let parsed = Cli::try_parse_from(args).unwrap();
            assert!(matches!(parsed.command,
                Some(Command::Daemon { action: DaemonAction::Restart { no_wait } }) if no_wait == flag));

            let mut args = vec!["mistl", "status"];
            if flag {
                args.push("--brief");
            }
            let parsed = Cli::try_parse_from(args).unwrap();
            assert!(matches!(parsed.command, Some(Command::Status { brief }) if brief == flag));
        }
    }

    #[test]
    fn update_summary_detects_build_skew_at_the_same_version() {
        let cli_build = json!({ "version": "1.0.0", "build_id": "cli-build" });
        let daemon = json!({ "build": { "version": "1.0.0", "build_id": "daemon-build" } });
        let update = json!({ "staged": "1.1.0", "auto_restart": false, "exe_path": "/ignored" });
        assert_eq!(
            status_update(&cli_build, &daemon, Some(&update)),
            json!({
                "cli_version": "1.0.0",
                "daemon_version": "1.0.0",
                "restart_required": true,
                "hint": "run `mistl daemon restart` to switch the daemon to the CLI's version",
                "staged_version": "1.1.0",
                "auto_restart": false,
            }),
        );
        assert_eq!(
            status_update(&cli_build, &json!({ "build": cli_build }), None),
            json!({
                "cli_version": "1.0.0",
                "daemon_version": "1.0.0",
                "restart_required": false,
            }),
        );
    }

    #[test]
    fn brief_status_keeps_local_models_and_counts_remote_models_and_errors() {
        let daemon = json!({
            "pid": 42,
            "build": { "version": "1.0.0", "build_id": "old" },
            "uptime_secs": 60,
            "network": { "state": "on" },
            "rooms": { "total": 3, "joined": 1 },
            "dashboard": "http://127.0.0.1:1/",
        });
        let stream = json!({ "running": true, "share": { "active": true } });
        let mut ai = json!({
            "serving": "127.0.0.1:9000",
            "providing": true,
            "connected_peers": 2,
            "external": { "enabled": true, "state": "on", "reason": null, "error": null },
            "models": ["local"],
            "remote_provider": { "node_id": "peer", "models": ["a", "b"], "services": [] },
            "rooms": [
                { "room": "joined", "joined": true, "join_state": "waiting", "peers": 2, "models": ["a"], "owners": [] },
                { "room": "offline", "joined": false, "peers": 0, "models": null },
            ],
            "recent_requests": [{ "status": "error" }, { "status": "done" }, { "status": "error" }],
        });
        let update = status_update(
            &json!({ "version": "1.1.0", "build_id": "new" }),
            &daemon,
            None,
        );
        assert_eq!(
            status_brief(&daemon, &stream, &ai, &update),
            json!({
                "daemon": { "version": "1.0.0", "pid": 42, "uptime_secs": 60, "network": "on", "rooms": { "total": 3, "joined": 1 } },
                "update": update,
                "ai": {
                    "serving": "127.0.0.1:9000", "providing": true, "connected_peers": 2,
                    "external": { "enabled": true, "state": "on", "reason": null, "error": null },
                    "models": ["local"],
                    "remote_provider": { "node_id": "peer", "models": 2 },
                    "rooms": [
                        { "room": "joined", "joined": true, "join_state": "waiting", "peers": 2, "models": 1 },
                        { "room": "offline", "joined": false, "join_state": null, "peers": 0, "models": 0 },
                    ],
                    "recent_errors": 2,
                },
                "stream": { "running": true },
            }),
        );
        ai["remote_provider"] = Value::Null;
        assert!(status_brief(&daemon, &stream, &ai, &update)["ai"]["remote_provider"].is_null());
    }

    #[test]
    fn status_notes_rooms_that_are_not_joined_yet() {
        let rooms = |total, joined| json!({ "rooms": { "total": total, "joined": joined } });
        let note = rooms_waiting_note(&rooms(3, 1)).unwrap();
        assert!(note.contains("1 of 3 rooms joined"), "{note}");
        assert!(rooms_waiting_note(&rooms(3, 3)).is_none());
        assert!(rooms_waiting_note(&rooms(0, 0)).is_none());
        assert!(rooms_waiting_note(&json!({ "pid": 1 })).is_none());
    }

    #[test]
    fn ai_status_note_explains_off_and_stays_silent_when_on() {
        let off = json!({"external": {"enabled": false, "state": "off",
            "reason": "external connections are OFF or switching; use mistl network on"}});
        let note = ai_external_note(&off).unwrap();
        assert!(note.contains("OFF"), "{note}");
        assert!(note.contains("mistl network on"), "{note}");
        assert!(ai_external_note(&json!({"external": {"enabled": true, "state": "on"}})).is_none());
        // Older daemons without the field print nothing extra.
        assert!(ai_external_note(&json!({"models": []})).is_none());
        assert!(
            network_off_note(&json!({"network": {"state": "off"}}))
                .unwrap()
                .contains("mistl network on")
        );
        for state in ["on", "restarting"] {
            assert!(network_off_note(&json!({"network": {"state": state}})).is_none());
        }
    }

    #[test]
    fn brief_status_carries_the_external_connection_reason_when_off() {
        let daemon = json!({ "pid": 1, "build": { "version": "1.0.0", "build_id": "b" },
            "uptime_secs": 1, "network": { "state": "off" } });
        let ai = json!({
            "models": [],
            "connected_peers": 0,
            "external": { "enabled": false, "state": "off",
                "reason": "external connections are OFF or switching; use mistl network on",
                "error": null },
        });
        let update = status_update(&json!({ "build_id": "b" }), &daemon, None);
        let brief = status_brief(&daemon, &json!({}), &ai, &update);
        assert_eq!(brief["ai"]["external"], ai["external"]);
        assert_eq!(brief["ai"]["models"], json!([]));
    }
}

// -- `mistl key delegate`/`delegations`/`pair` --------------------------

fn print_key_state(response: &Value) {
    if response["blocked"] == true {
        print_key_state_warnings(response);
        return;
    }
    let own = &response["own"];
    if let Some(seq) = own["seq"].as_i64() {
        println!(
            "Own state record {seq}, signed {}",
            key_state_time(&own["ts"])
        );
        if let Some(digest) = own["digest"].as_str() {
            println!("Digest {digest}");
        }
    } else {
        println!("No own state record");
    }
    if let Some(next) = own["next"].as_str() {
        println!("Next root commitment {next}");
    }
    if own["queued"] == true {
        println!("Changes queued for the next state record");
    }
    for digest in own["conflict"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        println!("Conflicting record {digest}");
    }
    for other in response["others"].as_array().into_iter().flatten() {
        let root = other["root"].as_str().unwrap_or_default();
        let seq = other["seq"].as_i64().unwrap_or_default();
        println!("{root}  record {seq}  {}", key_state_time(&other["ts"]));
        for digest in other["conflict"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            println!("  Conflicting record {digest}");
        }
        for successor in other["successors"].as_array().into_iter().flatten() {
            if let Some(did) = successor["did"].as_str() {
                println!("  Successor seen {did}, check by another channel");
            }
        }
    }
    print_key_state_warnings(response);
}

fn print_key_devices(response: &Value) {
    if response["blocked"] == true {
        print_key_state_warnings(response);
        return;
    }
    let rows = response["devices"].as_array();
    if rows.is_none_or(Vec::is_empty) {
        println!("No devices listed");
    }
    for device in rows.into_iter().flatten() {
        let did = device["did"].as_str().unwrap_or_default();
        let kind = device["kind"].as_str().unwrap_or_default();
        let added = key_state_time(&device["added"]);
        print!("{did}  {kind}  added {added}");
        if device["revoked"].is_number() {
            print!("  revoked {}", key_state_time(&device["revoked"]));
        }
        println!();
    }
    print_key_state_warnings(response);
}

fn key_state_time(value: &Value) -> String {
    value
        .as_i64()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map_or_else(|| value.to_string(), |time| time.to_rfc3339())
}

fn render_reopen_requests(response: &Value) -> String {
    let requests = response["requests"].as_array();
    if requests.is_none_or(Vec::is_empty) {
        return "no reopen requests are waiting".to_string();
    }
    let mut lines = vec!["ID\tDEVICE\tKIND\tLAST VALID\tGRANTS BACK".to_string()];
    for item in requests.into_iter().flatten() {
        let actions: Vec<_> = item["actions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        lines.push(format!(
            "{}\t{}\t{}\t{}\ttunnel {} on {} for {:.1} h",
            item["id"].as_str().unwrap_or("-"),
            item["did"].as_str().unwrap_or("-"),
            item["kind"].as_str().unwrap_or("-"),
            key_state_time(&item["last_valid_at"]),
            actions.join(","),
            item["resource"].as_str().unwrap_or("-"),
            item["lifetime_ms"].as_i64().unwrap_or(0) as f64 / 3_600_000.0,
        ));
    }
    lines.push(
        "Check the device, then: mistl key reopen-approve <ID> or mistl key reopen-deny <ID>."
            .to_string(),
    );
    lines.join("\n")
}

fn print_key_state_warnings(response: &Value) {
    for warning in response["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        eprintln!("Warning: {warning}");
    }
}

fn key_export(out: Option<std::path::PathBuf>, passphrase: Option<String>) -> Result<()> {
    let passphrase = passphrase
        .or_else(|| std::env::var("MISTL_KEY_PASSPHRASE").ok())
        .context("provide --passphrase or set MISTL_KEY_PASSPHRASE")?;
    let response = request("key.export", json!({"passphrase": passphrase}))?;
    let envelope = response
        .get("envelope")
        .context("missing export envelope")?;
    let text = format!("{}\n", serde_json::to_string_pretty(envelope)?);
    if let Some(path) = out {
        let path = std::path::absolute(path).context("resolving export output path")?;
        crate::statefile::write_private(&path, text.as_bytes())
            .with_context(|| format!("writing {}", path.display()))?;
    } else {
        print!("{text}");
    }
    eprintln!(
        "DID: {}",
        response
            .get("did")
            .and_then(Value::as_str)
            .unwrap_or_default()
    );
    Ok(())
}

fn key_protect(method: Option<String>, yes: bool) -> Result<()> {
    if yes {
        let response = request("key.protect", json!({ "method": method, "confirm": true }))?;
        println!("{}", render_key_protection(&response));
    } else {
        let response = request("key.protection", json!({}))?;
        println!("{}", render_key_protection(&response));
        if response["protected"] != true {
            eprintln!(
                "Make an export or a spare key first (`mistl key export`, `mistl key next create`), \
                 then run again with --yes. This removes the plain files; earlier mistl releases \
                 cannot use the identity afterwards."
            );
        }
    }
    Ok(())
}

fn render_key_protection(response: &Value) -> String {
    let did = response["did"].as_str().unwrap_or("none yet");
    let plain: Vec<&str> = response["plain_files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let state = match response["method"].as_str() {
        Some(method) if plain.is_empty() => format!("protected ({method})"),
        Some(method) => format!("not fully protected ({method}); run `mistl key protect --yes`"),
        None => "not protected".to_owned(),
    };
    let mut text = format!("DID: {did}\nRoot key: {state}");
    if !plain.is_empty() {
        text.push_str("\nPlain key files in the data directory:");
        for name in plain {
            text.push_str(&format!("\n  {name}"));
        }
    }
    text
}

fn key_passphrase(passphrase: Option<String>) -> Result<String> {
    passphrase
        .or_else(|| std::env::var("MISTL_KEY_PASSPHRASE").ok())
        .context("provide --passphrase or set MISTL_KEY_PASSPHRASE")
}

/// Writes a new private file, never replacing one.
fn write_new_private(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn key_next_create(out: std::path::PathBuf, passphrase: Option<String>) -> Result<()> {
    let passphrase = key_passphrase(passphrase)?;
    anyhow::ensure!(!out.exists(), "{} already exists", out.display());
    let created = request("key.next.create", json!({"passphrase": passphrase}))?;
    let envelope = created.get("envelope").context("missing envelope")?;
    let text = format!("{}\n", serde_json::to_string_pretty(envelope)?);
    write_new_private(&out, text.as_bytes())
        .with_context(|| format!("writing {}", out.display()))?;
    let data =
        std::fs::read_to_string(&out).with_context(|| format!("reading {}", out.display()))?;
    let done = request(
        "key.next.confirm",
        json!({"data": data, "passphrase": passphrase}),
    )?;
    println!(
        "Spare key DID: {}",
        done["did"].as_str().unwrap_or_default()
    );
    println!("Root DID: {}", done["root"].as_str().unwrap_or_default());
    println!(
        "Move {} to external storage and write down the root DID; a takeover needs both.",
        out.display()
    );
    Ok(())
}

fn key_succeed(
    file: std::path::PathBuf,
    previous: String,
    at: Option<String>,
    yes: bool,
    passphrase: Option<String>,
) -> Result<()> {
    let passphrase = key_passphrase(passphrase)?;
    let data =
        std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
    let at = at
        .map(|at| crate::identity::revocation::parse_at(&at))
        .transpose()?
        .map(|at| at.timestamp_millis());
    let response = request(
        "key.succeed",
        json!({
            "data": data, "passphrase": passphrase, "previous": previous, "at": at,
            "dry_run": !yes, "confirm": yes,
        }),
    )?;
    println!("{}", serde_json::to_string_pretty(&response)?);
    if !yes {
        eprintln!("The previous root stops for good. Run again with --yes to take over.");
    } else if response["restart_required"] == true {
        eprintln!("Restart mistl (`mistl daemon restart`) to use the new root.");
    }
    Ok(())
}

fn key_succeed_devices(restore: Vec<String>) -> Result<()> {
    let response = if restore.is_empty() {
        request("key.succeed.devices", json!({}))?
    } else {
        request("key.succeed.restore", json!({"devices": restore}))?
    };
    println!("{}", serde_json::to_string_pretty(&response)?);
    Ok(())
}

fn key_import(file: String, passphrase: Option<String>, force: bool, dry_run: bool) -> Result<()> {
    let data = if file == "-" {
        std::io::read_to_string(std::io::stdin()).context("reading identity from stdin")?
    } else {
        std::fs::read_to_string(&file).with_context(|| format!("reading {file}"))?
    };
    let passphrase = passphrase.or_else(|| std::env::var("MISTL_KEY_PASSPHRASE").ok());
    let response = request(
        "key.import",
        json!({
            "data": data, "passphrase": passphrase, "force": force, "dry_run": dry_run,
        }),
    )?;
    println!("{}", render_key_import(&response, dry_run));
    Ok(())
}

fn render_key_import(response: &Value, dry_run: bool) -> String {
    let did = response
        .get("did")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let previous = response.get("previous_did").and_then(Value::as_str);
    let changed = response
        .get("changed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut lines = vec![if !changed {
        format!("Identity unchanged: {did}")
    } else if dry_run {
        format!(
            "Dry run: would import {did} (previous: {}). No files written.",
            previous.unwrap_or("none")
        )
    } else {
        format!(
            "Imported identity: {did} (previous: {})",
            previous.unwrap_or("none")
        )
    }];
    if let Some(backup) = response.get("backup_dir").and_then(Value::as_str) {
        lines.push(format!("Backup: {backup}"));
    }
    if response
        .get("restart_required")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        lines.push("Run `mistl daemon restart` to use the imported identity and node ID.".into());
    }
    lines.join("\n")
}

#[cfg(test)]
mod identity_transfer_cli_tests {
    use super::*;

    #[test]
    fn parses_identity_export_and_import_options() {
        let parsed = Cli::try_parse_from([
            "mistl",
            "key",
            "export",
            "--out",
            "identity.json",
            "--passphrase",
            "test passphrase",
        ])
        .unwrap();
        let Some(Command::Key {
            action: KeyAction::Export { out, passphrase },
        }) = parsed.command
        else {
            panic!("expected key export");
        };
        assert_eq!(out, Some(std::path::PathBuf::from("identity.json")));
        assert_eq!(passphrase.as_deref(), Some("test passphrase"));
        let parsed = Cli::try_parse_from([
            "mistl",
            "key",
            "import",
            "-",
            "--force",
            "--dry-run",
            "--passphrase",
            "test passphrase",
        ])
        .unwrap();
        let Some(Command::Key {
            action:
                KeyAction::Import {
                    file,
                    passphrase,
                    force,
                    dry_run,
                },
        }) = parsed.command
        else {
            panic!("expected key import");
        };
        assert_eq!(file, "-");
        assert_eq!(passphrase.as_deref(), Some("test passphrase"));
        assert!(force && dry_run);
        assert!(Cli::try_parse_from(["mistl", "key", "import"]).is_err());
    }

    #[test]
    fn identity_import_output_reports_backup_restart_and_dry_run() {
        let result = json!({
            "did": "new DID", "previous_did": "old DID", "changed": true,
            "restart_required": true, "backup_dir": "identity/backup/example",
        });
        let output = render_key_import(&result, false);
        assert!(output.contains("new DID") && output.contains("old DID"));
        assert!(output.contains("identity/backup/example"));
        assert!(output.contains("mistl daemon restart"));
        let result = json!({"did": "new DID", "changed": true, "restart_required": false});
        let output = render_key_import(&result, true);
        assert!(output.contains("Dry run") && output.contains("No files written"));
        assert!(!output.contains("restart"));
        let result = json!({"did": "same DID", "changed": false, "restart_required": false});
        assert_eq!(
            render_key_import(&result, false),
            "Identity unchanged: same DID"
        );
    }
}

/// `mistl key delegations`: one row per issued delegation (as returned by
/// `key.delegations`, which already tags each entry with `expired`).
/// `mistl key revoke`: the daemon signs (it holds the root key); this side
/// only reads `--from` files and writes the result. The output file is
/// checked first so a refused path does not leave a document only in the
/// daemon's record.
fn key_revoke(
    leaf: String,
    at: Option<String>,
    reason: Option<String>,
    from: Vec<std::path::PathBuf>,
    output: Option<std::path::PathBuf>,
) -> Result<()> {
    if let Some(path) = output.as_ref().filter(|path| path.exists()) {
        bail!("{} already exists; choose another -o", path.display());
    }
    let mut earlier = Vec::new();
    for path in &from {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let doc: Value = serde_json::from_str(&text)
            .with_context(|| format!("{} is not JSON", path.display()))?;
        earlier.push(doc);
    }
    let mut args = json!({ "leaf": leaf, "from": earlier });
    if let Some(at) = at {
        args["at"] = json!(at);
    }
    if let Some(reason) = reason {
        args["reason"] = json!(reason);
    }
    let doc = request("key.revoke", args)?;
    let text = crate::identity::revocation::to_pretty(&doc);
    match output {
        Some(path) => {
            use std::io::Write as _;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .and_then(|mut file| file.write_all(text.as_bytes()))
                .with_context(|| format!("writing {}", path.display()))?;
            eprintln!(
                "wrote {}\n  verifiers apply it with: mistl verify --revocations {} <file>",
                path.display(),
                path.display()
            );
        }
        None => print!("{text}"),
    }
    Ok(())
}

fn render_delegations(response: &Value) -> String {
    let entries = response.as_array().cloned().unwrap_or_default();
    if entries.is_empty() {
        return "no grants issued".to_string();
    }
    let time = |value: &Value| {
        value
            .as_i64()
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
    };
    let mut lines = vec!["ID\tUSE\tDEVICE\tEXPIRES\tSTATUS".to_string()];
    let mut legacy = false;
    lines.extend(entries.iter().map(|d| {
        let old = d["legacy"] == true;
        legacy |= old;
        let id = d["id"].as_str().unwrap_or("-");
        let purpose = d["use"].as_str().unwrap_or("-");
        let aud = d["aud"].as_str().unwrap_or_default();
        let exp = time(&d["exp"]).unwrap_or_default();
        // Legacy rows carry the revocation time as text.
        let revoked = d["revoked_at"]
            .as_str()
            .map(str::to_string)
            .or_else(|| time(&d["revoked_at"]));
        let status = if old {
            "legacy, no longer accepted".to_string()
        } else if let Some(at) = revoked {
            format!("revoked from {at}")
        } else if d["expired"] == true {
            "expired".to_string()
        } else {
            match time(&d["restored_at"]) {
                Some(at) => format!("active, reconnected {at}"),
                None => "active".to_string(),
            }
        };
        format!("{id}\t{purpose}\t{aud}\t{exp}\t{status}")
    }));
    if legacy {
        lines.push(
            "Legacy delegations are no longer accepted. Reissue with `mistl key delegate \
             --leaf <DEVICE>`, `mistl key pair` or `mistl key link-mistsign`."
                .to_string(),
        );
    }
    lines.join("\n")
}

/// `mistl key pair`: start a pairing session, print the code, then poll
/// `key.pair.status` every 2 seconds (matching did-delegation.md's
/// suggested polling cadence for this side) until the browser claims the
/// code (or it expires/is cancelled).
fn key_pair(uses: Vec<String>, ttl: Option<String>, timeout: String) -> Result<()> {
    let uses = (!uses.is_empty()).then_some(uses);
    let start = request(
        "key.pair.start",
        json!({ "uses": uses, "ttl": ttl, "timeout": timeout }),
    )?;
    let formatted = start
        .get("formatted_code")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let room = start
        .get("room")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let expires_at = start
        .get("expires_at")
        .and_then(Value::as_str)
        .unwrap_or_default();

    if let Some(notice) = start.get("notice").and_then(Value::as_str) {
        eprintln!("{notice}");
    }
    println!("pairing code: {formatted}");
    println!();
    println!("  Enter this code in the browser app's \"pair with mistl\" flow.");
    println!("  Waiting (room {room}) until {expires_at}...");
    println!();

    loop {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let status = request("key.pair.status", json!({}))?;
        match status
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("none")
        {
            "waiting" => continue,
            "issued" => {
                let leaf = status
                    .get("leaf")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let app = status
                    .get("app")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let uses: Vec<&str> = status["grants"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|grant| grant["use"].as_str())
                    .collect();
                println!("paired: granted {} to {leaf} (app: {app})", uses.join(","));
                return Ok(());
            }
            "expired" => bail!("pairing code expired before it was claimed"),
            "cancelled" => bail!("pairing was cancelled"),
            other => bail!("unexpected pairing status: {other}"),
        }
    }
}

/// `mistl key join`: ask the root for grants and wait for its answer.
fn key_join(code: String, uses: Vec<String>, yes: bool) -> Result<()> {
    let uses = (!uses.is_empty()).then_some(uses);
    let start = request(
        "key.join.start",
        json!({ "code": code, "uses": uses, "confirm": yes }),
    )?;
    if start["status"] == "confirm" {
        if let Some(root) = start["member_of"].as_str() {
            eprintln!("This mistl is already a device of {root}.");
        }
        let devices: Vec<&str> = start["devices"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !devices.is_empty() {
            eprintln!("This mistl has devices of its own:");
            for did in devices {
                eprintln!("  {did}");
            }
            eprintln!(
                "They are not revoked. They stay tied to this machine's own DID and need \
                 pairing with the root."
            );
        }
        bail!("nothing was changed; run again with --yes to join");
    }
    println!("Waiting for the root mistl...");
    // A little longer than the daemon's own timeout.
    for _ in 0..70 {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let status = request("key.join.status", json!({}))?;
        match status["status"].as_str().unwrap_or("none") {
            "waiting" => continue,
            "joined" => {
                let uses: Vec<&str> = status["uses"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let root = status["root"].as_str().unwrap_or_default();
                println!("joined {root}: {}", uses.join(","));
                return Ok(());
            }
            "failed" => bail!("join failed: {}", status["error"].as_str().unwrap_or("")),
            "expired" => bail!("no answer from the root mistl (check the code and try again)"),
            "cancelled" => bail!("join was cancelled"),
            other => bail!("unexpected join status: {other}"),
        }
    }
    request("key.join.cancel", json!({}))?;
    bail!("timed out waiting for the root mistl")
}

/// Ensure the daemon is up, then open the dashboard URL in the default
/// browser.
fn open_dashboard() -> Result<()> {
    let config = crate::config::Config::load()?;
    if !config.ui.enabled {
        bail!("the web dashboard is disabled ([ui] enabled = false in config.toml)");
    }
    if daemon::ipc::client_request("daemon.status", json!({})).is_err() {
        daemon::start_background(None)?;
    }
    let url = crate::web::dashboard_url(&config.ui.listen);

    let opened = crate::web::browser::open_in_browser(&url);

    if opened {
        println!("dashboard: {url}");
    } else {
        println!("open {url} in your browser");
    }
    if !crate::install::is_installed() {
        println!("tip: run `mistl install` to install mistl for your user and start it at login");
    }
    Ok(())
}

fn stream_vrchat_url(response: &Value) -> Option<String> {
    response
        .get("vrchat_url")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            // Older daemons only return rtsp_url.
            response
                .get("rtsp_url")
                .and_then(Value::as_str)
                .map(crate::stream::vrchat_url)
        })
}

fn mcp_pair(write: bool, destructive: bool) -> Result<()> {
    use std::io::Write as _;
    let started = daemon::ipc::client_request("mcp.pair.start", json!({}))?;
    let id = started["id"].as_str().context("missing pairing id")?;
    println!(
        "Pairing code (expires in 120 seconds): {}",
        started["code"].as_str().context("missing pairing code")?
    );
    let mut deadline = Instant::now() + Duration::from_secs(120);
    let mut paired = false;
    let mut reviewed = std::collections::HashSet::new();
    loop {
        let statuses = daemon::ipc::client_request("mcp.pair.status", json!({}))?;
        for row in statuses.as_array().context("invalid pairing status")? {
            let Some(request_id) = row["id"].as_str() else {
                continue;
            };
            if request_id != id && row["pair_id"] != id {
                continue;
            }
            let state = row["state"].as_str().unwrap_or("");
            if request_id == id && state == "paired" && !paired {
                paired = true;
                deadline = Instant::now() + Duration::from_secs(120);
                println!("Origin paired; waiting for namespace catalog.");
            }
            if matches!(state, "failed" | "rejected" | "expired" | "revoked") {
                bail!("MCP approval {state}");
            }
            if row["phase"] == "namespace" && state == "approved" {
                println!("Namespace approved: {}", row["namespace"]);
                return Ok(());
            }
            if state == "pending" && reviewed.insert(request_id.to_owned()) {
                println!("Approval request: {}", serde_json::to_string_pretty(row)?);
                if row["phase"] == "namespace" {
                    println!("Grant: read=true, write={write}, destructive={destructive}");
                }
                print!("Approve? [y/N] ");
                std::io::stdout().flush()?;
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                std::thread::spawn(move || {
                    let mut line = String::new();
                    let result = std::io::stdin().read_line(&mut line).map(|_| line);
                    let _ = tx.send(result);
                });
                let wait = Duration::from_secs(row["expires_in"].as_u64().unwrap_or(0));
                let line = rx.recv_timeout(wait).context("MCP approval timed out")??;
                let yes = matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes");
                daemon::ipc::client_request(
                    if yes {
                        "mcp.pair.approve"
                    } else {
                        "mcp.pair.reject"
                    },
                    json!({"id":request_id,"grant":{"read":true,"write":write,"destructive":destructive}}),
                )?;
                if !yes {
                    bail!("MCP approval rejected");
                }
            }
        }
        if Instant::now() >= deadline {
            bail!("MCP approval timed out");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Send one request to the daemon, transparently starting it first if it
/// isn't running (`daemon.*` commands are exempt so `daemon stop`/`status`
/// never boot a daemon just to talk to it).
pub(crate) fn request(cmd: &str, args: Value) -> Result<Value> {
    if cmd.starts_with("daemon.") {
        return daemon::ipc::client_request(cmd, args);
    }
    request_or_start(cmd, args)
}

fn request_or_start(cmd: &str, args: Value) -> Result<Value> {
    match daemon::ipc::client_request(cmd, args.clone()) {
        Err(error)
            if error.to_string().contains("daemon is not running")
                || daemon::ipc::is_between(&error) =>
        {
            eprintln!("mistl: starting daemon...");
            daemon::start_background_quiet()?;
            daemon::ipc::client_request(cmd, args)
        }
        other => other,
    }
}

/// Send one request to the daemon and pretty-print the JSON response.
fn client_call(cmd: &str, args: Value) -> Result<()> {
    let response = request(cmd, args)?;
    println!("{}", serde_json::to_string_pretty(&response)?);
    Ok(())
}

fn render_ai_chat(response: &Value, json_only: bool) -> Result<String> {
    if json_only {
        return Ok(serde_json::to_string_pretty(response)?);
    }
    Ok(response["content"]
        .as_str()
        .context("ai.chat response has no content")?
        .to_string())
}

#[cfg(test)]
mod ai_chat_cli_tests {
    use super::*;

    #[test]
    fn chat_prints_only_the_answer_unless_json_is_requested() {
        let response = json!({
            "content": "first \"line\"\n二行目",
            "via": "local",
            "provider": null,
        });
        for (args, expect_json) in [
            (vec!["mistl", "ai", "chat", "hi"], false),
            (vec!["mistl", "ai", "chat", "hi", "--json"], true),
        ] {
            let parsed = Cli::try_parse_from(args).unwrap();
            let Some(Command::Ai {
                action: AiAction::Chat { json, .. },
            }) = parsed.command
            else {
                panic!("expected ai chat");
            };
            assert_eq!(json, expect_json);
            let output = render_ai_chat(&response, json).unwrap();
            if expect_json {
                assert_eq!(serde_json::from_str::<Value>(&output).unwrap(), response);
            } else {
                assert_eq!(output, "first \"line\"\n二行目");
            }
        }
        assert!(render_ai_chat(&json!({}), false).is_err());
    }
}

fn render_mcp_status(response: &Value, json_only: bool) -> Result<String> {
    let providers = response.as_array().context("invalid MCP provider list")?;
    if json_only {
        return Ok(serde_json::to_string_pretty(response)?);
    }
    if providers.is_empty() {
        return Ok("No paired MCP providers.".into());
    }
    let mut lines = Vec::new();
    for provider in providers {
        let namespace = provider["namespace"]
            .as_str()
            .unwrap_or("(namespace not yet approved)");
        let origin = provider["origin"].as_str().unwrap_or("unknown origin");
        let connected = if provider["connected"] == true {
            "yes"
        } else {
            "no"
        };
        let last_seen = provider["last_seen"]
            .as_i64()
            .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
            .map(|ts| ts.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            .unwrap_or_else(|| "unknown".into());
        lines.push(format!("{namespace}  {origin}"));
        lines.push(format!(
            "  Connected: {connected}  |  Last seen: {last_seen}"
        ));
        let catalog = if provider["catalog_ready"] == true {
            "published"
        } else if provider["catalog_known"] == true {
            "last approved (not currently published)"
        } else {
            "not yet approved"
        };
        lines.push(format!("  Catalog: {catalog}"));
        if let Some(tools) = provider["tools"].as_array() {
            for tool in tools {
                let name = tool["name"].as_str().unwrap_or("unknown");
                let risk = tool["risk"].as_str().unwrap_or("unknown");
                let availability = if tool["available"] == true {
                    "available"
                } else if tool["allowed"] != true {
                    "not granted"
                } else {
                    "unavailable"
                };
                lines.push(format!("    {name} [{risk}] ({availability})"));
            }
        }
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod mcp_cli_tests {
    use super::*;

    #[test]
    fn mcp_status_parses_and_renders() {
        let cli = Cli::try_parse_from(["mistl", "mcp", "status", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Mcp {
                action: Some(McpAction::Status { json: true })
            })
        ));
        let response = json!([
            {"namespace":"world","origin":"https://example.test","connected":true,"catalog_ready":true,"catalog_known":true,"last_seen":0,
             "tools":[{"name":"group.list","risk":"read","allowed":true,"available":true},{"name":"project.create","risk":"write","allowed":false,"available":false}]},
            {"namespace":"offline","origin":"https://offline.example","connected":false,"catalog_ready":false,"catalog_known":true,
             "tools":[{"name":"item.delete","risk":"destructive","allowed":true,"available":false}]},
            {"namespace":null,"origin":"https://new.example","connected":false,"catalog_ready":false,"catalog_known":false,"tools":[]}
        ]);
        let rendered = render_mcp_status(&response, false).unwrap();
        for expected in [
            "world  https://example.test",
            "Connected: yes",
            "Last seen: 1970-01-01T00:00:00Z",
            "group.list [read] (available)",
            "project.create [write] (not granted)",
            "Connected: no",
            "last approved (not currently published)",
            "item.delete [destructive] (unavailable)",
            "(namespace not yet approved)",
        ] {
            assert!(rendered.contains(expected), "missing {expected}");
        }
        assert_eq!(
            serde_json::from_str::<Value>(&render_mcp_status(&response, true).unwrap()).unwrap(),
            response
        );
        assert_eq!(
            render_mcp_status(&json!([]), false).unwrap(),
            "No paired MCP providers."
        );
    }
}

fn print_vm_pool_status(response: &Value) {
    if response["joined"] != true {
        println!("This node is not in a VM pool.");
        return;
    }
    println!(
        "VM pool {} ({})",
        response["pool_id"].as_str().unwrap_or("?"),
        response["room"].as_str().unwrap_or("?"),
    );
    let Some(members) = response["members"].as_array() else {
        return;
    };
    println!(
        "{:<16} {:<8} {:<6} {:>4} {:>9} {:>9} {:>7} {:>10}  NAME",
        "NODE", "STATE", "ACCEL", "CPUS", "FREE MiB", "FREE GiB", "VMS", "SCORE"
    );
    for member in members {
        let status = if member["self"] == true {
            "self"
        } else if member["online"] == true {
            "online"
        } else {
            "offline"
        };
        let vms = format!("{}/{}", member["running_vms"], member["max_vms"]);
        let score = member["score"]
            .as_f64()
            .map_or_else(|| "-".into(), |score| format!("{score:.2}"));
        println!(
            "{:<16} {status:<8} {:<6} {:>4} {:>9} {:>9} {vms:>7} {score:>10}  {}",
            member["node"].as_str().unwrap_or("?"),
            member["accel"].as_str().unwrap_or("-"),
            member["cpus"].as_u64().unwrap_or_default(),
            member["mem_free_mb"].as_u64().unwrap_or_default(),
            member["disk_free_gb"].as_u64().unwrap_or_default(),
            member["name"].as_str().unwrap_or_default(),
        );
    }
}

fn web_action(action: WebAction, json_output: bool) -> Result<()> {
    let target_args = |target: String| {
        if target.starts_with("did:") {
            json!({ "did": target })
        } else {
            json!({ "site": target })
        }
    };
    match action {
        WebAction::Ls => web_call("web.ls", json!({}), json_output),
        WebAction::Status => web_call("web.status", json!({}), json_output),
        WebAction::Install { site, trust } => web_call(
            "web.install",
            json!({ "site": site, "trust": trust }),
            json_output,
        ),
        WebAction::Rm { site } => web_call("web.rm", json!({ "site": site }), json_output),
        WebAction::Trust { target } => web_call("web.trust", target_args(target), json_output),
        WebAction::Untrust { target } => web_call("web.untrust", target_args(target), json_output),
        WebAction::Url { site } => web_call("web.url", json!({ "site": site }), json_output),
        WebAction::Open { site } => {
            let response = request("web.url", json!({ "site": site }))?;
            let url = response["url"].as_str().context("missing site URL")?;
            if json_output {
                println!("{}", serde_json::to_string_pretty(&response)?);
            } else {
                println!("{url}");
            }
            if !crate::web::browser::open_in_browser(url) {
                eprintln!("Could not open a browser; open the URL above manually.");
            }
            Ok(())
        }
    }
}

/// Send a `web.*` request and print JSON or the human rendering.
fn web_call(cmd: &str, mut args: Value, json_output: bool) -> Result<()> {
    if let Some(args) = args.as_object_mut() {
        args.retain(|_, value| !value.is_null());
    }
    let response = request(cmd, args)?;
    if json_output {
        println!("{}", serde_json::to_string_pretty(&response)?);
        return Ok(());
    }
    match cmd {
        "web.publish" => print!("{}", render_web_publish(&response)),
        "web.ls" => print!("{}", render_web_ls(&response)),
        "web.status" => {
            println!(
                "Web hosting: {}",
                if response["enabled"] == true {
                    "enabled"
                } else {
                    "disabled"
                }
            );
            println!(
                "Listen:      {}",
                response["listen"].as_str().unwrap_or("?")
            );
            if let Some(base) = response["base_url"].as_str() {
                println!("Index:       {base}");
            }
            println!(
                "Network:     {}{}",
                if response["network"] == true {
                    "on"
                } else {
                    "off"
                },
                if response["room_joined"] == true {
                    " (room joined)"
                } else {
                    ""
                }
            );
            println!("Sites:       {}", response["sites"].as_u64().unwrap_or(0));
        }
        "web.install" => web_install_wait(&response)?,
        "web.rm" => println!("Removed {}", response["site"].as_str().unwrap_or("?")),
        "web.trust" | "web.untrust" => {
            let target = response["site"]
                .as_str()
                .or_else(|| response["did"].as_str())
                .unwrap_or("?");
            if response["trusted"] == true {
                println!("Trusted {target}");
            } else {
                println!("No longer trusted: {target}");
            }
        }
        "web.url" => println!("{}", response["url"].as_str().unwrap_or("?")),
        _ => println!("{}", serde_json::to_string_pretty(&response)?),
    }
    Ok(())
}

fn render_web_publish(r: &Value) -> String {
    let name = r["name"].as_str().unwrap_or("?");
    let files = r["files"].as_u64().unwrap_or(0);
    let size = authz_size(r["size"].as_u64().unwrap_or(0));
    let url = r["url"].as_str().unwrap_or("?");
    let mut out = String::new();
    for skipped in r["skipped"].as_array().into_iter().flatten() {
        out.push_str(&format!("Skipped {}\n", skipped.as_str().unwrap_or("?")));
    }
    if r["dry_run"] == true {
        out.push_str(&format!("Would upload {name} ({files} files, {size})\n"));
        out.push_str(&format!("Play:  {url}\n"));
        out.push_str("Dry run: nothing uploaded.\n");
        return out;
    }
    out.push_str(&format!(
        "Uploaded {name} ({files} files, {size}), version {}\n",
        r["seq"].as_u64().unwrap_or(0)
    ));
    out.push_str(&format!("Play:  {url}\n"));
    out.push_str("GDM World: use this URL as the work's URL.\n");
    if r["announced"] != true {
        out.push_str("Not announced (network off) — peers will find it when you go online.\n");
    }
    out
}

fn web_site_state(site: &Value) -> String {
    let progress = &site["progress"];
    if progress["state"] == "installing" {
        let total = progress["total_bytes"].as_u64().unwrap_or(0).max(1);
        let done = progress["done_bytes"].as_u64().unwrap_or(0);
        return format!("installing {}%", done.saturating_mul(100) / total);
    }
    if progress["state"] == "failed" {
        return "failed".into();
    }
    let base = if site["own"] == true {
        "own"
    } else if site["installed"] == true {
        "installed"
    } else {
        "not installed"
    };
    if site["trusted"] == true {
        base.into()
    } else {
        format!("{base}, untrusted")
    }
}

fn render_web_ls(r: &Value) -> String {
    let sites = r["sites"].as_array().map(Vec::as_slice).unwrap_or_default();
    if sites.is_empty() {
        return "No sites. Upload one with `mistl upload <dir>`.\n".into();
    }
    let mut out = format!(
        "{:<24} {:<24} {:>10} {:>6}  URL\n",
        "NAME", "STATE", "SIZE", "FILES"
    );
    for site in sites {
        out.push_str(&format!(
            "{:<24} {:<24} {:>10} {:>6}  {}\n",
            site["name"].as_str().unwrap_or("?"),
            web_site_state(site),
            authz_size(site["size"].as_u64().unwrap_or(0)),
            site["files"].as_u64().unwrap_or(0),
            site["url"].as_str().unwrap_or("?"),
        ));
    }
    out
}

/// After `web.install`: poll `web.ls` until the site is installed or failed.
fn web_install_wait(first: &Value) -> Result<()> {
    let site = first["site"].as_str().context("missing site")?.to_string();
    let name = first["name"].as_str().unwrap_or("?").to_string();
    let url = first["url"].as_str().unwrap_or("?").to_string();
    let mut last = String::new();
    loop {
        let response = request("web.ls", json!({}))?;
        let Some(view) = response["sites"]
            .as_array()
            .and_then(|sites| sites.iter().find(|s| s["site"] == site.as_str()))
            .cloned()
        else {
            bail!("site {site} was removed during install");
        };
        let progress = &view["progress"];
        if progress["state"] == "failed" {
            eprintln!();
            bail!(
                "installing {name} failed: {}",
                progress["error"].as_str().unwrap_or("unknown error")
            );
        }
        if view["installed"] == true && progress.is_null() {
            if !last.is_empty() {
                eprintln!();
            }
            println!("Installed {name}");
            println!("Play:  {url}");
            return Ok(());
        }
        let state = web_site_state(&view);
        if state != last {
            eprint!("\r{name}: {state}   ");
            last = state;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn vm_call(action: VmAction, json_output: bool) -> Result<()> {
    let (cmd, mut args) = match action {
        VmAction::Ha { action } => match action {
            VmHaAction::Enable {
                id,
                peers,
                witnesses,
                interval,
            } => (
                "vm.ha.enable",
                json!({"id": id, "peers": peers, "witnesses": witnesses, "checkpoint_secs": interval}),
            ),
            VmHaAction::Join { token } => ("vm.ha.join", json!({"token": token})),
            VmHaAction::Status { id } => ("vm.ha.status", json!({"id": id})),
            VmHaAction::Disable { id } => ("vm.ha.disable", json!({"id": id})),
        },
        VmAction::Pool { action } => match action {
            VmPoolAction::Create => ("vm.pool.create", json!({})),
            VmPoolAction::Join { code } => ("vm.pool.join", json!({"code": code})),
            VmPoolAction::Leave => ("vm.pool.leave", json!({})),
            VmPoolAction::Status => ("vm.pool.status", json!({})),
            VmPoolAction::Invite => ("vm.pool.invite", json!({})),
        },
        VmAction::Protect { id } => ("vm.protect", json!({"id": id})),
        VmAction::Move { id, to } => ("vm.move", json!({"id": id, "to": to})),
        VmAction::Doctor => ("vm.doctor", json!({})),
        VmAction::Key => ("vm.key", json!({})),
        VmAction::Templates => ("vm.templates", json!({})),
        VmAction::Create {
            name,
            template,
            model,
            board,
            memory,
            cpus,
            disk,
            ssh_keys,
            allow,
            autostart,
            no_start,
        } => {
            let ssh_keys = ssh_keys
                .into_iter()
                .map(|input| vm_public_key(&input))
                .collect::<Result<Vec<_>>>()?;
            (
                "vm.create",
                json!({
                    "name": name, "memory_mb": memory, "cpus": cpus, "disk_gb": disk,
                    "template": template.map(|name| json!({"name":name, "model":model, "board":board})),
                    "ssh_keys": ssh_keys, "allow": allow, "autostart": autostart, "start": !no_start,
                }),
            )
        }
        VmAction::Ls => ("vm.list", json!({})),
        VmAction::Status { id } => ("vm.status", json!({ "id": id })),
        VmAction::Start { id } => ("vm.start", json!({ "id": id })),
        VmAction::Stop { id, force } => ("vm.stop", json!({ "id": id, "force": force })),
        VmAction::Checkpoint { id } => ("vm.checkpoint", json!({ "id": id })),
        VmAction::Checkpoints { id } => ("vm.checkpoints", json!({ "id": id })),
        VmAction::Restore { id, seq } => ("vm.restore", json!({ "id": id, "seq": seq })),
        VmAction::Rm { id } => ("vm.rm", json!({ "id": id })),
        VmAction::Logs { id, lines } => ("vm.logs", json!({ "id": id, "lines": lines })),
        VmAction::Ssh { id, node, extra } => return vm_ssh(id, node, extra),
    };
    if let Some(args) = args.as_object_mut() {
        args.retain(|_, value| !value.is_null());
    }
    if cmd == "vm.ha.enable" {
        eprintln!("Keep this join token secret. It contains the VM encryption key.");
    }
    if matches!(cmd, "vm.pool.create" | "vm.pool.invite") {
        eprintln!("Keep this invite code secret. It grants access to the VM pool.");
    }
    if json_output {
        return client_call(cmd, args);
    }
    let response = request(cmd, args)?;
    match cmd {
        "vm.ha.enable" => println!(
            "{}",
            response["token"]
                .as_str()
                .context("missing VM join token")?
        ),
        "vm.ha.join" | "vm.ha.status" | "vm.ha.disable" | "vm.move" => {
            println!("{}", serde_json::to_string_pretty(&response)?)
        }
        "vm.pool.create" | "vm.pool.invite" => {
            println!(
                "{}",
                response["invite"]
                    .as_str()
                    .context("missing VM pool invite")?
            );
        }
        "vm.pool.join" => println!(
            "Joined VM pool {} ({})",
            response["pool_id"].as_str().unwrap_or("?"),
            response["room"].as_str().unwrap_or("?"),
        ),
        "vm.pool.leave" => println!("Left the VM pool."),
        "vm.pool.status" => print_vm_pool_status(&response),
        "vm.protect" => {
            println!("VM {}", response["server_id"].as_str().unwrap_or("?"));
            if let Some(members) = response["members"].as_array() {
                for member in members {
                    let status = if member["joined"] == true {
                        "joined"
                    } else {
                        member["error"].as_str().unwrap_or("join failed")
                    };
                    println!(
                        "{}\t{}\t{status}",
                        member["node"].as_str().unwrap_or("?"),
                        member["role"].as_str().unwrap_or("?"),
                    );
                }
            }
        }
        "vm.doctor" => {
            let ready = if response["ready"] == true {
                "ready"
            } else {
                "not ready"
            };
            let os = response["os"].as_str().unwrap_or("?");
            let arch = response["arch"].as_str().unwrap_or("?");
            let qemu = response["qemu_version"].as_str().unwrap_or("unavailable");
            let accel = response["accel"].as_str().unwrap_or("-");
            let network = response["network"].as_str().unwrap_or("-");
            println!("VM host {ready} ({os}/{arch})");
            println!("QEMU: {qemu} | Acceleration: {accel} | Network: {network}");
            for (field, label) in [("problems", "Problem"), ("warnings", "Warning")] {
                if let Some(messages) = response[field].as_array() {
                    for message in messages.iter().filter_map(Value::as_str) {
                        println!("{label}: {message}");
                    }
                }
            }
        }
        "vm.key" => {
            let key = response["public_key"]
                .as_str()
                .context("missing public key")?;
            println!("{key}");
        }
        "vm.templates" => {
            for template in response["templates"]
                .as_array()
                .context("missing VM templates")?
            {
                let text = |key: &str| template[key].as_str().unwrap_or("?");
                println!("{}  {}", text("name"), text("description"));
                let size = &template["defaults"];
                println!(
                    "  Defaults  {} MB, {} CPUs, {} GB disk",
                    size["memory_mb"], size["cpus"], size["disk_gb"]
                );
                for input in template["inputs"].as_array().into_iter().flatten() {
                    let required = if input["required"] == true {
                        " (required)"
                    } else {
                        ""
                    };
                    println!(
                        "  {}{required}  {}",
                        input["flag"].as_str().unwrap_or("?"),
                        input["description"].as_str().unwrap_or("?")
                    );
                }
                let models = template["models"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>();
                println!(
                    "  Models  {}",
                    if models.is_empty() {
                        "none".into()
                    } else {
                        models.join(", ")
                    }
                );
                for issue in template["problems"].as_array().into_iter().flatten() {
                    println!(
                        "  {}. Run `{}`",
                        issue["message"].as_str().unwrap_or("?"),
                        issue["fix"].as_str().unwrap_or("?")
                    );
                }
            }
        }
        "vm.create" => {
            let vm = &response["vm"];
            println!("{}", vm_status_row(vm));
            if let Some(channel) = vm["template"]["board"].as_str() {
                let id = vm["server_id"].as_str().unwrap_or("?");
                if vm["state"] == "stopped" {
                    println!("Start installation with `mistl vm start {id}`");
                }
                println!("Follow installation with `mistl vm status {id}`");
                println!("Give it work with `mistl board task add {channel} \"...\"`");
                println!("Check results with `mistl board task ls {channel} --all`");
            }
            if let Some(node) = response["node"].as_str() {
                println!("Host node {node}");
            }
        }
        "vm.list" => match response["vms"].as_array().filter(|vms| !vms.is_empty()) {
            Some(vms) => {
                let grouped = vms.iter().any(|vm| vm["holder"].is_string());
                let holder_column = if grouped { "\tHOLDER" } else { "" };
                println!("ID\tNAME\tSTATE\tMEMORY\tCPUS\tDISK\tSSH{holder_column}");
                for vm in vms {
                    let row = vm_status_row(vm);
                    if grouped {
                        println!("{row}\t{}", vm["holder"].as_str().unwrap_or("-"));
                    } else {
                        println!("{row}");
                    }
                }
            }
            None => println!("no virtual machines"),
        },
        "vm.status" => {
            println!("{}", vm_status_row(&response));
            if response["template"].is_object() {
                let field = |key: &str| response["template"][key].as_str().unwrap_or("?");
                println!(
                    "Template {} | Model {} | Board {} | Agent {}",
                    field("name"),
                    field("model"),
                    field("board"),
                    field("agent")
                );
                println!(
                    "Phase {} | Forward {} | Updated {}",
                    field("phase"),
                    field("forward"),
                    field("updated_at")
                );
                if !field("message").is_empty() {
                    println!("{}", field("message"));
                }
            }
            if let Some(holder) = response["holder"].as_str() {
                println!("Holder {holder}");
            }
            if let Some(pid) = response["pid"].as_u64() {
                let uptime = response["uptime_secs"].as_u64().unwrap_or_default();
                println!("PID {pid} | Uptime {uptime}s");
            }
            if let Some(fingerprint) = response["host_key_fingerprint"].as_str() {
                println!("SSH host key {fingerprint}");
            }
        }
        "vm.checkpoint" => println!(
            "Checkpoint {} | {} chunks ({} new) | {} bytes ({} new) | Pause {} ms",
            response["seq"],
            response["chunks"],
            response["new_chunks"],
            response["bytes"],
            response["new_bytes"],
            response["pause_ms"],
        ),
        "vm.checkpoints" => match response["checkpoints"]
            .as_array()
            .filter(|rows| !rows.is_empty())
        {
            Some(rows) => {
                println!("SEQ\tEPOCH\tCREATED\tBYTES");
                for row in rows {
                    println!(
                        "{}\t{}\t{}\t{}",
                        row["seq"],
                        row["epoch"],
                        row["created_at"].as_str().unwrap_or("?"),
                        row["disk_bytes"],
                    );
                }
            }
            None => println!("no checkpoints"),
        },
        "vm.rm" => println!("VM removed"),
        "vm.logs" => {
            if let Some(lines) = response["lines"].as_array() {
                for line in lines.iter().filter_map(Value::as_str) {
                    println!("{line}");
                }
            }
        }
        _ => println!("{}", vm_status_row(&response)),
    }
    // stderr keeps stdout limited to the invite or the join line.
    if let Some(hint) = response["tunnel_room_hint"].as_str() {
        eprintln!("{hint}");
    }
    Ok(())
}

fn vm_status_row(vm: &Value) -> String {
    let id = vm["server_id"].as_str().unwrap_or("?");
    let name = vm["name"].as_str().unwrap_or("?");
    let state = vm["state"].as_str().unwrap_or("?");
    let memory = vm["memory_mb"].as_u64().unwrap_or_default();
    let cpus = vm["cpus"].as_u64().unwrap_or_default();
    let disk = vm["disk_gb"].as_u64().unwrap_or_default();
    let ssh = if vm["published"] == true {
        vm["ssh_target"].as_str().unwrap_or("-")
    } else {
        "-"
    };
    format!("{id}\t{name}\t{state}\t{memory} MB\t{cpus}\t{disk} GB\t{ssh}")
}

fn vm_public_key(input: &str) -> Result<String> {
    let input = input.trim();
    if is_ssh_public_key_line(input) {
        return Ok(input.to_owned());
    }
    let contents = std::fs::read_to_string(input).context("reading --ssh-key public key file")?;
    let key = contents.trim();
    if !is_ssh_public_key_line(key) {
        bail!("--ssh-key file must contain one OpenSSH public key");
    }
    Ok(key.to_owned())
}

fn is_ssh_public_key_line(line: &str) -> bool {
    let mut fields = line.split_whitespace();
    let kind = fields.next().unwrap_or_default();
    !line.contains(['\r', '\n', '\u{85}', '\u{2028}', '\u{2029}'])
        && ["ssh-", "ecdsa-", "sk-"]
            .iter()
            .any(|prefix| kind.starts_with(prefix))
        && fields.next().is_some()
}

fn vm_ssh(id: String, node: Option<String>, extra: Vec<std::ffi::OsString>) -> Result<()> {
    let mut args = json!({ "id": id });
    if let Some(node) = node {
        args["node"] = json!(node);
    }
    let response = request("vm.connect", args)?;
    let target = match response["local"].as_bool() {
        Some(true) => None,
        Some(false) => Some(
            response["target"]
                .as_str()
                .context("missing VM SSH target")?,
        ),
        None => bail!("missing VM SSH connection type"),
    };
    let status = vm_ssh_command(&response, &extra)
        .and_then(|mut command| command.status().context("running ssh"));
    if let Some(target) = target
        && let Err(error) =
            daemon::ipc::client_request("vm.disconnect", json!({ "target": target }))
    {
        eprintln!("mistl: could not remove VM SSH forward: {error:#}");
    }

    let status = status?;
    if !status.success() {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(unix)]
        let code = status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal));
        #[cfg(not(unix))]
        let code = status.code();
        std::process::exit(code.unwrap_or(1));
    }
    Ok(())
}

fn vm_ssh_command(
    connection: &Value,
    extra: &[std::ffi::OsString],
) -> Result<std::process::Command> {
    crate::vm::sshkey::ssh_command(connection, &[], extra)
}

#[cfg(test)]
mod vm_cli_tests {
    use super::*;
    use crate::vm::sshkey::ssh_path_token;
    use std::ffi::OsStr;

    #[test]
    fn parses_vm_protect() {
        let id = "0123456789abcdef";
        let cli = Cli::try_parse_from(["mistl", "vm", "protect", id]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Vm { action: VmAction::Protect { id: value }, .. }) if value == id
        ));
    }

    #[test]
    fn parses_vm_templates_and_inputs() {
        let cli = Cli::try_parse_from(["mistl", "vm", "templates", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Vm {
                json: true,
                action: VmAction::Templates
            })
        ));
        let cli = Cli::try_parse_from([
            "mistl",
            "vm",
            "create",
            "--template",
            "openclaw",
            "--model",
            "a/b",
            "--board",
            "work",
        ])
        .unwrap();
        assert!(
            matches!(cli.command, Some(Command::Vm { action: VmAction::Create {
            template: Some(t), model: Some(m), board: Some(b), .. }, .. }) if t=="openclaw" && m=="a/b" && b=="work")
        );
        assert!(Cli::try_parse_from(["mistl", "vm", "create", "--model", "a"]).is_err());
    }

    #[test]
    fn parses_vm_create_flags() {
        let cli = Cli::try_parse_from([
            "mistl",
            "vm",
            "create",
            "--json",
            "--name",
            "guest",
            "--memory",
            "4096",
            "--cpus",
            "2",
            "--disk",
            "30",
            "--ssh-key",
            "guest.pub",
            "--ssh-key",
            "ssh-ed25519 AAAA guest",
            "--allow",
            "did:key:owner",
            "--allow",
            "did:key:guest",
            "--autostart",
            "--no-start",
        ])
        .unwrap();
        let Some(Command::Vm {
            json: true,
            action:
                VmAction::Create {
                    name,
                    memory,
                    cpus,
                    disk,
                    ssh_keys,
                    allow,
                    autostart,
                    no_start,
                    ..
                },
        }) = cli.command
        else {
            panic!("expected vm create --json");
        };
        assert_eq!(name.as_deref(), Some("guest"));
        assert_eq!((memory, cpus, disk), (Some(4096), Some(2), Some(30)));
        assert_eq!(ssh_keys, ["guest.pub", "ssh-ed25519 AAAA guest"]);
        assert_eq!(allow, ["did:key:owner", "did:key:guest"]);
        assert!(autostart && no_start);
        assert_eq!(vm_public_key(&ssh_keys[1]).unwrap(), ssh_keys[1]);
        assert!(!is_ssh_public_key_line(
            "ssh-ed25519 AAAA\nssh-ed25519 BBBB"
        ));
    }

    #[test]
    fn passes_ssh_args_after_the_destination() {
        let cli = Cli::try_parse_from([
            "mistl",
            "vm",
            "ssh",
            "0123456789abcdef",
            "--node",
            "fedcba9876543210",
            "--",
            "-tt",
            "printf",
            "%s\\n",
            "--json",
        ])
        .unwrap();
        let Some(Command::Vm {
            json: false,
            action: VmAction::Ssh { id, node, extra },
        }) = cli.command
        else {
            panic!("expected vm ssh");
        };
        assert_eq!(id, "0123456789abcdef");
        assert_eq!(node.as_deref(), Some("fedcba9876543210"));
        let command = vm_ssh_command(
            &json!({
                "port": 22200,
                "user": "mistl",
                "key": "vm keys/id_ed25519",
                "known_hosts": "vm keys/known_hosts",
                "host_key_alias": "mistl-vm-0123456789abcdef",
            }),
            &extra,
        )
        .unwrap();
        assert_eq!(command.get_program(), OsStr::new("ssh"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "-i",
                "vm keys/id_ed25519",
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "HostKeyAlias=mistl-vm-0123456789abcdef",
                "-o",
                "UserKnownHostsFile=\"vm keys/known_hosts\"",
                "-o",
                "StrictHostKeyChecking=accept-new",
                "-o",
                "HashKnownHosts=no",
                "-p",
                "22200",
                "mistl@127.0.0.1",
                "-tt",
                "printf",
                "%s\\n",
                "--json",
            ]
            .map(OsStr::new),
        );
    }

    #[test]
    fn quotes_known_hosts_and_keeps_the_identity_as_one_argument() {
        let key = r"C:\Users\Alice\AppData\Roaming\mistl keys\id_ed25519";
        let known_hosts = r"C:\Users\Alice\AppData\Roaming\mistl keys\O'Brien%h\known_hosts";
        let command = vm_ssh_command(
            &json!({
                "port": 22200,
                "user": "mistl",
                "key": key,
                "known_hosts": known_hosts,
                "host_key_alias": "mistl-vm-0123456789abcdef",
            }),
            &[],
        )
        .unwrap();
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(&args[..2], &["-i", key].map(OsStr::new));
        assert_eq!(
            args[7],
            OsStr::new(
                r#"UserKnownHostsFile="C:\\Users\\Alice\\AppData\\Roaming\\mistl keys\\O'Brien%%h\\known_hosts""#
            )
        );

        let command = vm_ssh_command(
            &json!({
                "port": 22200,
                "user": "mistl",
                "key": "/tmp/id_ed25519",
                "known_hosts": r#"/tmp/quote"name/known_hosts"#,
                "host_key_alias": "mistl-vm-0123456789abcdef",
            }),
            &[],
        )
        .unwrap();
        assert_eq!(
            command.get_args().nth(7).unwrap(),
            OsStr::new(r#"UserKnownHostsFile="/tmp/quote\"name/known_hosts""#)
        );
    }

    #[test]
    fn plain_known_hosts_path_stays_unquoted() {
        assert_eq!(
            ssh_path_token(r"C:\Users\a\AppData\Roaming\vm\ssh\known_hosts"),
            r"C:\Users\a\AppData\Roaming\vm\ssh\known_hosts"
        );
        assert_eq!(ssh_path_token("/home/a/100%/kh"), "/home/a/100%%/kh");
    }
}

fn parse_authz_ttl(value: &str) -> std::result::Result<u64, String> {
    let (number, multiplier) = match value.as_bytes().last() {
        Some(b's') => (&value[..value.len() - 1], 1),
        Some(b'm') => (&value[..value.len() - 1], 60),
        Some(b'h') => (&value[..value.len() - 1], 60 * 60),
        Some(b'd') => (&value[..value.len() - 1], 24 * 60 * 60),
        _ => return Err("expected a duration such as 30s, 10m, 12h, or 7d".into()),
    };
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err("duration must be a whole number followed by s, m, h, or d".into());
    }
    number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(multiplier))
        .filter(|n| *n <= i64::MAX as u64)
        .ok_or_else(|| "duration is too large".into())
}

fn parse_authz_size(value: &str) -> std::result::Result<u64, String> {
    let (number, multiplier) = if let Some(n) = value.strip_suffix("KiB") {
        (n, 1024_u64)
    } else if let Some(n) = value.strip_suffix("MiB") {
        (n, 1024_u64.pow(2))
    } else if let Some(n) = value.strip_suffix("GiB") {
        (n, 1024_u64.pow(3))
    } else {
        (value, 1)
    };
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err("expected whole bytes or a KiB, MiB, or GiB suffix".into());
    }
    number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(multiplier))
        .ok_or_else(|| "size is too large".into())
}

fn parse_authz_expiry(value: &str) -> std::result::Result<String, String> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|_| value.to_owned())
        .map_err(|_| "expected an RFC3339 timestamp".into())
}

impl AuthzLimitArgs {
    fn any(&self) -> bool {
        self.period.is_some() || self.max_requests.is_some() || self.max_output_chars.is_some()
    }

    fn apply(&self, limits: &mut Value) -> Result<()> {
        let fields = limits
            .as_object_mut()
            .context("invalid limits in daemon response")?;
        if let Some(period) = self.period {
            fields.insert("period".into(), json!(period.as_str()));
        }
        if let Some(max) = self.max_requests {
            fields.insert("max_requests".into(), json!(max));
        }
        if let Some(max) = self.max_output_chars {
            fields.insert("max_output_chars".into(), json!(max));
        }
        Ok(())
    }
}

enum AuthzOutput {
    Show,
    Policy,
    Usage(Option<AuthzService>),
    Reset,
    Tokens,
    Token,
    Deleted,
    Secret,
    Peers,
    CapIssued,
    CapImported,
    Caps,
    CapRevoked,
    CapRemoved,
    CapVerified,
}

fn read_authz_cap(source: &str, stdin: &mut impl std::io::Read) -> Result<String> {
    use std::io::Read;
    let max = mist_auth::grant::MAX_BYTES;
    let read = |reader: &mut dyn Read| std::io::read_to_string(reader.take(max as u64 + 1));
    let text = if source == "-" {
        read(stdin).context("reading Grant from stdin")?
    } else if source.trim_start().starts_with('{') {
        source.to_owned()
    } else {
        let mut file = std::fs::File::open(source).with_context(|| format!("opening {source}"))?;
        read(&mut file).with_context(|| format!("reading {source}"))?
    };
    anyhow::ensure!(text.len() <= max, "Grant exceeds 8 KiB");
    Ok(text)
}

fn authz_rule_request(allow: bool, action: AuthzRuleAction) -> (&'static str, Value, AuthzOutput) {
    match action {
        AuthzRuleAction::Add {
            service,
            subject,
            ttl,
            expires,
            note,
        } => (
            if allow {
                "authz.allow.add"
            } else {
                "authz.deny.add"
            },
            json!({"service": service.as_str(), "subject": subject, "ttl_secs": ttl,
                   "expires_at": expires, "note": note}),
            AuthzOutput::Policy,
        ),
        AuthzRuleAction::Rm { service, subject } => (
            if allow {
                "authz.allow.remove"
            } else {
                "authz.deny.remove"
            },
            json!({"service": service.as_str(), "subject": subject}),
            AuthzOutput::Policy,
        ),
    }
}

fn authz_request(
    action: AuthzAction,
    get: impl FnMut(&str, Value) -> Result<Value>,
) -> Result<(&'static str, Value, AuthzOutput)> {
    authz_request_with_input(action, get, std::io::stdin().lock())
}

fn authz_request_with_input(
    action: AuthzAction,
    mut get: impl FnMut(&str, Value) -> Result<Value>,
    mut stdin: impl std::io::Read,
) -> Result<(&'static str, Value, AuthzOutput)> {
    Ok(match action {
        AuthzAction::Show => ("authz.show", json!({}), AuthzOutput::Show),
        AuthzAction::Mode { service, mode } => (
            "authz.mode.set",
            json!({"service": service.as_str(), "mode": mode.as_str()}),
            AuthzOutput::Policy,
        ),
        AuthzAction::Allow { action } => authz_rule_request(true, action),
        AuthzAction::Deny { action } => authz_rule_request(false, action),
        AuthzAction::Limits {
            service,
            subject,
            limits,
            max_stored,
            clear,
        } => {
            let value = if clear {
                if subject.is_some() {
                    Value::Null
                } else {
                    json!({})
                }
            } else {
                let current = get("authz.show", json!({}))?;
                let policy = current
                    .get("policy")
                    .and_then(|p| p.get(service.as_str()))
                    .context("missing service policy in daemon response")?;
                let default = policy
                    .get("limits")
                    .context("missing default limits in daemon response")?;
                let mut value = subject
                    .as_ref()
                    .and_then(|subject| {
                        policy
                            .get("overrides")
                            .and_then(Value::as_array)
                            .and_then(|entries| {
                                entries.iter().find(|entry| {
                                    entry.get("subject").and_then(Value::as_str)
                                        == Some(subject.as_str())
                                })
                            })
                            .and_then(|entry| entry.get("limits"))
                    })
                    .unwrap_or(default)
                    .clone();
                limits.apply(&mut value)?;
                if let Some(max) = max_stored {
                    value["max_stored_bytes"] = json!(max);
                }
                value
            };
            (
                "authz.limits.set",
                json!({"service": service.as_str(), "subject": subject, "limits": value}),
                AuthzOutput::Policy,
            )
        }
        AuthzAction::Usage {
            service,
            action: None,
        } => (
            "authz.usage",
            json!({"service": service.map(AuthzService::as_str)}),
            AuthzOutput::Usage(service),
        ),
        AuthzAction::Usage {
            action: Some(AuthzUsageAction::Reset { service, account }),
            ..
        } => (
            "authz.usage.reset",
            json!({"service": service.as_str(), "account": account}),
            AuthzOutput::Reset,
        ),
        AuthzAction::Api {
            action: AuthzApiAction::RequireToken { value },
        } => (
            "authz.api.set",
            json!({"require_token": matches!(value, AuthzSwitch::On)}),
            AuthzOutput::Policy,
        ),
        AuthzAction::Token { action } => match action {
            AuthzTokenAction::Create {
                name,
                models,
                scopes,
                limits,
                ttl,
                expires,
            } => {
                let mut value = json!({});
                limits.apply(&mut value)?;
                let mut args = json!({"name": name, "models": models, "limits": value,
                    "ttl_secs": ttl, "expires_at": expires});
                if !scopes.is_empty() {
                    args["scopes"] = json!(scopes);
                }
                ("authz.token.create", args, AuthzOutput::Secret)
            }
            AuthzTokenAction::List => ("authz.token.list", json!({}), AuthzOutput::Tokens),
            AuthzTokenAction::Update {
                id,
                name,
                models,
                clear_models,
                limits,
                expires,
                clear_expiry,
            } => {
                let mut args = json!({"id": id});
                if let Some(name) = name {
                    args["name"] = json!(name);
                }
                if !models.is_empty() || clear_models {
                    args["models"] = json!(models);
                }
                if limits.any() {
                    let tokens = get("authz.token.list", json!({}))?;
                    let token = tokens
                        .as_array()
                        .context("invalid token list in daemon response")?
                        .iter()
                        .find(|token| token.get("id").and_then(Value::as_str) == Some(id.as_str()))
                        .context("unknown API token id")?;
                    let mut value = token
                        .get("limits")
                        .context("missing token limits in daemon response")?
                        .clone();
                    limits.apply(&mut value)?;
                    args["limits"] = value;
                }
                if let Some(expires) = expires {
                    args["expires_at"] = json!(expires);
                }
                if clear_expiry {
                    args["expires_at"] = Value::Null;
                }
                ("authz.token.update", args, AuthzOutput::Token)
            }
            AuthzTokenAction::Revoke { id } => {
                ("authz.token.revoke", json!({"id": id}), AuthzOutput::Token)
            }
            AuthzTokenAction::Delete { id } => (
                "authz.token.delete",
                json!({"id": id}),
                AuthzOutput::Deleted,
            ),
        },
        AuthzAction::Cap { action } => match action {
            AuthzCapAction::Issue {
                aud_did,
                purpose,
                rel,
                actions,
                resource,
                ttl,
                expires,
                to,
                limits,
                parent,
                deliver,
            } => {
                let purpose = purpose.purpose();
                let resource = match resource {
                    Some(resource) => resource,
                    None if purpose == mist_auth::grant::Purpose::Escrow => {
                        bail!("escrow requires --resource")
                    }
                    None => "*".into(),
                };
                let actions = if actions.is_empty() {
                    vec![purpose.actions()[0]]
                } else {
                    actions.iter().map(|action| action.as_str()).collect()
                };
                let mut args = json!({
                    "aud": aud_did,
                    "use": purpose.as_str(),
                    "rel": rel.as_str(),
                    "actions": actions,
                    "resource": resource,
                    "deliver": deliver,
                });
                if let Some(ttl) = ttl {
                    args["ttl_secs"] = json!(ttl);
                }
                if let Some(expires) = expires {
                    args["expires_at"] = json!(expires);
                }
                if !to.is_empty() {
                    args["to"] = json!(to);
                }
                if limits.any() {
                    let mut value = json!({});
                    limits.apply(&mut value)?;
                    args["limits"] = value;
                }
                if let Some(parent) = parent {
                    args["parent"] = json!(parent);
                }
                ("authz.cap.issue", args, AuthzOutput::CapIssued)
            }
            AuthzCapAction::Import { source } => (
                "authz.cap.import",
                json!({"cap": read_authz_cap(&source, &mut stdin)?}),
                AuthzOutput::CapImported,
            ),
            AuthzCapAction::List => ("authz.cap.list", json!({}), AuthzOutput::Caps),
            AuthzCapAction::Revoke { id, local } => (
                "authz.cap.revoke",
                json!({"id": id, "local": local}),
                AuthzOutput::CapRevoked,
            ),
            AuthzCapAction::Remove { id } => (
                "authz.cap.remove",
                json!({"id": id}),
                AuthzOutput::CapRemoved,
            ),
            AuthzCapAction::Verify {
                source,
                purpose,
                action,
                resource,
            } => (
                "authz.cap.verify",
                json!({"cap": read_authz_cap(&source, &mut stdin)?,
                       "use": purpose.map(|use_| use_.purpose().as_str()),
                       "action": action.map(AuthzCapabilityAction::as_str),
                       "resource": resource}),
                AuthzOutput::CapVerified,
            ),
        },
        AuthzAction::Issuer { action } => match action {
            AuthzIssuerAction::Add { service, did } => (
                "authz.issuer.add",
                json!({"service": service.as_str(), "did": did}),
                AuthzOutput::Policy,
            ),
            AuthzIssuerAction::Rm { service, did } => (
                "authz.issuer.remove",
                json!({"service": service.as_str(), "did": did}),
                AuthzOutput::Policy,
            ),
        },
        AuthzAction::Peers => ("authz.peers", json!({}), AuthzOutput::Peers),
    })
}

fn authz_call(action: AuthzAction, json_output: bool) -> Result<()> {
    let (cmd, args, output) = authz_request(action, request)?;
    let response = request(cmd, args)?;
    if matches!(output, AuthzOutput::Secret) {
        let token = response
            .get("token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .context("token missing from daemon response")?;
        eprintln!("Store this token now; it will not be shown again.");
        println!("{token}");
    } else if matches!(output, AuthzOutput::CapIssued) {
        let cap = response
            .get("cap")
            .filter(|cap| cap.is_object())
            .context("Grant missing from daemon response")?;
        let delivered = response["delivered"]
            .as_bool()
            .context("delivery status missing from daemon response")?;
        eprintln!("Issued: {}", authz_cap_summary(cap));
        if let Some(notice) = response["notice"].as_str() {
            eprintln!("{notice}");
        }
        eprintln!("delivered: {}", if delivered { "yes" } else { "no" });
        println!("{}", serde_json::to_string(cap)?);
    } else if json_output {
        println!("{}", serde_json::to_string_pretty(&response)?);
    } else {
        let rendered = match output {
            AuthzOutput::Show => render_authz_show(&response),
            AuthzOutput::Policy => render_authz_policy(&response),
            AuthzOutput::Usage(service) => render_authz_usage(&response, service),
            AuthzOutput::Reset => format!(
                "Reset {} usage account(s).",
                response["reset"].as_u64().unwrap_or(0)
            ),
            AuthzOutput::Tokens => render_authz_tokens(&response),
            AuthzOutput::Token => render_authz_tokens(&json!([response])),
            AuthzOutput::Deleted => "Token deleted.".to_string(),
            AuthzOutput::Peers => render_authz_peers(&response),
            AuthzOutput::CapImported => format!("Imported: {}", authz_cap_summary(&response)),
            AuthzOutput::Caps => render_authz_caps(&response),
            AuthzOutput::CapRevoked => format!("Revoked: {}", authz_yes_no(&response["revoked"])),
            AuthzOutput::CapRemoved => {
                format!("Removed: {}", authz_yes_no(&response["removed"]))
            }
            AuthzOutput::CapVerified => render_authz_cap_verification(&response),
            AuthzOutput::Secret | AuthzOutput::CapIssued => unreachable!(),
        };
        println!("{rendered}");
    }
    Ok(())
}

fn authz_text(value: &Value, key: &str) -> String {
    let mut result = String::new();
    for c in value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("-")
        .chars()
    {
        if c.is_control() {
            result.extend(c.escape_debug());
        } else {
            result.push(c);
        }
    }
    result
}

fn authz_subject(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    if value.starts_with("did:key:") && chars.len() > 20 {
        format!(
            "{}…{}",
            chars[..12].iter().collect::<String>(),
            chars[chars.len() - 4..].iter().collect::<String>()
        )
    } else {
        value.to_string()
    }
}

fn authz_number(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_u64)
        .map(|n| n.to_string())
        .unwrap_or_else(|| "unlimited".into())
}

fn authz_size(bytes: u64) -> String {
    for (unit, scale) in [
        ("GiB", 1024_u64.pow(3)),
        ("MiB", 1024_u64.pow(2)),
        ("KiB", 1024_u64),
    ] {
        if bytes >= scale {
            return if bytes.is_multiple_of(scale) {
                format!("{} {unit}", bytes / scale)
            } else {
                format!("{:.1} {unit}", bytes as f64 / scale as f64)
            };
        }
    }
    format!("{bytes} B")
}

fn authz_size_limit(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_u64)
        .map(authz_size)
        .unwrap_or_else(|| "unlimited".into())
}

fn authz_limits_text(limits: &Value) -> String {
    format!(
        "period={} requests={} chars={} stored={}",
        authz_text(limits, "period"),
        authz_number(limits.get("max_requests")),
        authz_number(limits.get("max_output_chars")),
        authz_size_limit(limits.get("max_stored_bytes"))
    )
}

fn render_authz_policy(policy: &Value) -> String {
    let mut lines = vec![format!(
        "API token required: {}",
        if policy["api"]["require_token"].as_bool().unwrap_or(false) {
            "on"
        } else {
            "off"
        }
    )];
    for service in ["ai", "escrow"] {
        let section = &policy[service];
        lines.push(format!(
            "\n{} mode: {}",
            service.to_ascii_uppercase(),
            authz_text(section, "mode")
        ));
        lines.push(format!(
            "  default: {}",
            authz_limits_text(&section["limits"])
        ));
        lines.push(format!(
            "  {:<23}  {:<6}  {:<25}  {}",
            "SUBJECT", "RULE", "EXPIRES", "NOTE"
        ));
        let mut count = 0;
        for kind in ["allow", "deny"] {
            if let Some(rules) = section[kind].as_array() {
                for rule in rules {
                    lines.push(format!(
                        "  {:<23}  {:<6}  {:<25}  {}",
                        authz_subject(&authz_text(rule, "subject")),
                        kind,
                        authz_text(rule, "expires_at"),
                        authz_text(rule, "note")
                    ));
                    count += 1;
                }
            }
        }
        if count == 0 {
            lines.push("  (no rules)".into());
        }
        if let Some(overrides) = section["overrides"]
            .as_array()
            .filter(|items| !items.is_empty())
        {
            lines.push("  limit overrides:".into());
            for entry in overrides {
                lines.push(format!(
                    "    {:<23}  {}",
                    authz_subject(&authz_text(entry, "subject")),
                    authz_limits_text(&entry["limits"])
                ));
            }
        }
        if let Some(issuers) = section["issuers"]
            .as_array()
            .filter(|items| !items.is_empty())
        {
            lines.push("  trusted issuers:".into());
            for issuer in issuers {
                if let Some(did) = issuer.as_str() {
                    lines.push(format!("    {}", did.escape_debug()));
                }
            }
        }
    }
    lines.join("\n")
}

fn render_authz_show(response: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(local) = response.get("local") {
        lines.push(format!(
            "Local: {}  {}",
            authz_text(local, "node"),
            authz_subject(&authz_text(local, "did"))
        ));
    }
    for fault in response["recovery"].as_array().into_iter().flatten() {
        let effect = if fault["restricted"] == true {
            "access stays refused until it is repaired and the daemon restarted"
        } else {
            "started without its contents"
        };
        lines.push(format!(
            "WARNING: authz/{} is {}; {effect} (docs/authorization.md)",
            authz_text(fault, "file"),
            authz_text(fault, "problem")
        ));
    }
    lines.push(render_authz_policy(&response["policy"]));
    lines.push(format!("\n{}", render_authz_tokens(&response["tokens"])));
    lines.join("\n")
}

fn render_authz_usage(response: &Value, service: Option<AuthzService>) -> String {
    let mut lines = Vec::new();
    if service != Some(AuthzService::Escrow) {
        lines.push(format!(
            "AI usage\n{:<23}  {:<23}  {:<6}  {:<21}  {}",
            "ACCOUNT", "DID", "PERIOD", "REQUESTS/LIMIT", "CHARS/LIMIT"
        ));
        if let Some(rows) = response["ai"].as_array() {
            for row in rows {
                let limits = &row["limits"];
                let requests = format!(
                    "{}/{}",
                    row["requests"].as_u64().unwrap_or(0),
                    authz_number(limits.get("max_requests"))
                );
                let chars = format!(
                    "{}/{}",
                    row["output_chars"].as_u64().unwrap_or(0),
                    authz_number(limits.get("max_output_chars"))
                );
                lines.push(format!(
                    "{:<23}  {:<23}  {:<6}  {:<21}  {}",
                    authz_text(row, "account"),
                    authz_subject(&authz_text(row, "did")),
                    authz_text(row, "period"),
                    requests,
                    chars
                ));
            }
        }
    }
    if service != Some(AuthzService::Ai) {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push(format!(
            "Escrow usage\n{:<16}  {:<23}  {}",
            "NODE", "DID", "STORED/LIMIT"
        ));
        if let Some(rows) = response["escrow"].as_array() {
            for row in rows {
                lines.push(format!(
                    "{:<16}  {:<23}  {}/{}",
                    authz_text(row, "node"),
                    authz_subject(&authz_text(row, "did")),
                    authz_size(row["stored_bytes"].as_u64().unwrap_or(0)),
                    authz_size_limit(row.get("limit"))
                ));
            }
        }
    }
    lines.join("\n")
}

fn render_authz_tokens(response: &Value) -> String {
    let mut lines = vec![format!(
        "Tokens\n{:<12}  {:<16}  {:<10}  {:<25}  {:<18}  {}",
        "ID", "NAME", "STATUS", "EXPIRES", "SCOPES", "MODELS"
    )];
    if let Some(tokens) = response.as_array() {
        for token in tokens {
            let status = if !token["revoked_at"].is_null() {
                "revoked"
            } else if token["expires_at"]
                .as_str()
                .and_then(|date| chrono::DateTime::parse_from_rfc3339(date).ok())
                .is_some_and(|date| date <= chrono::Utc::now())
            {
                "expired"
            } else {
                "active"
            };
            let models = token["models"]
                .as_array()
                .map(|models| {
                    models
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|model| {
                            model
                                .chars()
                                .flat_map(char::escape_debug)
                                .collect::<String>()
                        })
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .filter(|models| !models.is_empty())
                .unwrap_or_else(|| "all".into());
            let scopes = token["scopes"]
                .as_array()
                .map(|scopes| {
                    scopes
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_else(|| "infer".into());
            lines.push(format!(
                "{:<12}  {:<16}  {:<10}  {:<25}  {:<18}  {}",
                authz_text(token, "id"),
                authz_text(token, "name"),
                status,
                authz_text(token, "expires_at"),
                scopes,
                models
            ));
            lines.push(format!(
                "  {}  {}",
                authz_text(token, "hint"),
                authz_limits_text(&token["limits"])
            ));
        }
    }
    lines.join("\n")
}

fn render_authz_peers(response: &Value) -> String {
    let mut lines = vec![format!("{:<16}  {:<23}  {}", "NODE", "DID", "ROOM")];
    if let Some(peers) = response.as_array() {
        for peer in peers {
            lines.push(format!(
                "{:<16}  {:<23}  {}",
                authz_text(peer, "node"),
                authz_subject(&authz_text(peer, "did")),
                authz_text(peer, "room")
            ));
        }
    }
    lines.join("\n")
}

fn authz_yes_no(value: &Value) -> &'static str {
    match value.as_bool() {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    }
}

fn authz_cap_time(value: &Value, key: &str) -> String {
    value[key]
        .as_i64()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|date| date.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|| "-".into())
}

fn authz_cap_actions(cap: &Value) -> String {
    cap["act"]
        .as_array()
        .map(|actions| {
            actions
                .iter()
                .filter_map(Value::as_str)
                .map(|action| action.escape_debug().to_string())
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|actions| !actions.is_empty())
        .unwrap_or_else(|| "-".into())
}

fn authz_cap_summary(cap: &Value) -> String {
    format!(
        "id={} audience={} use={} relationship={} action={} resource={} expires={}",
        authz_text(cap, "id"),
        authz_text(cap, "aud"),
        authz_text(cap, "use"),
        authz_text(cap, "rel"),
        authz_cap_actions(cap),
        authz_text(cap, "res"),
        authz_cap_time(cap, "exp")
    )
}

fn render_authz_caps(response: &Value) -> String {
    let mut lines = Vec::new();
    for (key, title) in [
        ("issued", "Issued"),
        ("held", "Held"),
        ("presented", "Presented"),
    ] {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push(title.into());
        lines.push(format!(
            "{:<32}  {:<6}  {:<10}  {:<16}  {:<23}  {:<23}  {:<20}  {}",
            "ID", "USE", "ACTIONS", "RESOURCE", "HOLDER", "ISSUER", "EXPIRES", "STATUS/NODE"
        ));
        let rows = response[key].as_array();
        if rows.is_none_or(|rows| rows.is_empty()) {
            lines.push("(none)".into());
        }
        for row in rows.into_iter().flatten() {
            let cap = if key == "held" { row } else { &row["cap"] };
            let status = match key {
                "issued" if row["revoked"] == true => "revoked".to_string(),
                "issued" => "active".to_string(),
                "presented" => authz_text(row, "node"),
                _ => "-".to_string(),
            };
            lines.push(format!(
                "{:<32}  {:<6}  {:<10}  {:<16}  {:<23}  {:<23}  {:<20}  {}",
                authz_text(cap, "id"),
                authz_text(cap, "use"),
                authz_cap_actions(cap),
                authz_text(cap, "res"),
                authz_subject(&authz_text(cap, "aud")),
                authz_subject(&authz_text(cap, "iss")),
                authz_cap_time(cap, "exp"),
                status
            ));
        }
    }
    lines.push(String::new());
    lines.push("Revoked locally".into());
    lines.push(format!("{:<32}  {}", "ID", "BLOCKED AT"));
    let revoked = response["revoked"].as_array();
    if revoked.is_none_or(|rows| rows.is_empty()) {
        lines.push("(none)".into());
    }
    for row in revoked.into_iter().flatten() {
        lines.push(format!(
            "{:<32}  {}",
            authz_text(row, "id"),
            authz_cap_time(row, "at")
        ));
    }
    if let Some(notice) = response["notice"].as_str() {
        lines.push(String::new());
        lines.push(notice.to_owned());
    }
    lines.join("\n")
}

fn render_authz_cap_verification(response: &Value) -> String {
    let mut lines = vec![format!("Valid: {}", authz_yes_no(&response["ok"]))];
    if !response["reason"].is_null() {
        lines.push(format!("Reason: {}", authz_text(response, "reason")));
    }
    lines.push(format!("Root: {}", authz_text(response, "root")));
    if response["person"].is_string() {
        lines.push(format!("Person: {}", authz_text(response, "person")));
    }
    let chain = response["chain"]
        .as_array()
        .map(|chain| {
            chain
                .iter()
                .filter_map(Value::as_str)
                .map(|id| id.escape_debug().to_string())
                .collect::<Vec<_>>()
                .join(" -> ")
        })
        .filter(|chain| !chain.is_empty())
        .unwrap_or_else(|| "-".into());
    lines.push(format!("Chain: {chain}"));
    lines.join("\n")
}

#[cfg(test)]
mod authz_cli_tests {
    use super::*;

    #[test]
    fn show_warns_about_state_that_needs_repair() {
        let policy = json!({"ai": {}, "escrow": {}, "api": {}});
        let healthy = render_authz_show(&json!({"policy": policy, "tokens": []}));
        assert!(!healthy.contains("WARNING"));
        let damaged = render_authz_show(&json!({"policy": policy, "tokens": [], "recovery": [
            {"file": "policy.json", "problem": "corrupt", "restricted": true},
            {"file": "usage.json", "problem": "unreadable", "restricted": false}]}));
        assert!(damaged.contains("authz/policy.json is corrupt; access stays refused"));
        assert!(damaged.contains("authz/usage.json is unreadable; started without"));
    }

    fn parse(args: &[&str]) -> (bool, AuthzAction) {
        let mut argv = vec!["mistl", "authz"];
        argv.extend_from_slice(args);
        match Cli::try_parse_from(argv).unwrap().command.unwrap() {
            Command::Authz { json, action } => (json, action),
            _ => panic!("expected authz command"),
        }
    }

    fn request_without_read(action: AuthzAction) -> (&'static str, Value, AuthzOutput) {
        authz_request(action, |_, _| panic!("unexpected read")).unwrap()
    }

    #[test]
    fn parses_cap_issue_with_limits_verifiers_and_delivery() {
        let (_, action) = parse(&[
            "cap",
            "issue",
            "did:key:holder",
            "escrow",
            "--action",
            "read",
            "--action",
            "write",
            "--resource",
            "room/*",
            "--ttl",
            "7d",
            "--to",
            "did:key:first",
            "--to",
            "did:key:second",
            "--period",
            "month",
            "--max-requests",
            "100",
            "--max-output-chars",
            "20000",
            "--parent",
            "parent-id",
            "--deliver",
        ]);
        let (cmd, args, output) = request_without_read(action);
        assert_eq!(cmd, "authz.cap.issue");
        assert!(matches!(output, AuthzOutput::CapIssued));
        assert_eq!(
            args,
            json!({"aud":"did:key:holder", "use":"escrow", "rel":"guest", "actions":["read","write"],
                "resource":"room/*", "ttl_secs":604800, "to":["did:key:first","did:key:second"],
                "limits":{"period":"month","max_requests":100,"max_output_chars":20000},
                "parent":"parent-id", "deliver":true})
        );

        let (_, action) = parse(&["cap", "issue", "did:key:holder", "ai"]);
        assert_eq!(
            request_without_read(action).1,
            json!({"aud":"did:key:holder", "use":"ai", "rel":"guest", "actions":["infer"],
                "resource":"*", "deliver":false})
        );
        let (_, action) = parse(&[
            "cap",
            "issue",
            "did:key:holder",
            "escrow",
            "--resource",
            "*",
        ]);
        assert_eq!(request_without_read(action).1["actions"], json!(["read"]));
        assert!(
            Cli::try_parse_from(["mistl", "authz", "cap", "issue", "did:key:holder", "escrow"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "mistl",
                "authz",
                "cap",
                "issue",
                "did:key:holder",
                "ai",
                "--ttl",
                "7d",
                "--expires",
                "2030-01-01T00:00:00Z"
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_cap_import_from_stdin_and_verify_json() {
        let (_, action) = parse(&["cap", "import", "-"]);
        let (cmd, args, output) = authz_request_with_input(
            action,
            |_, _| panic!("unexpected daemon read"),
            std::io::Cursor::new(b"{\"id\":\"from-stdin\"}"),
        )
        .unwrap();
        assert_eq!(cmd, "authz.cap.import");
        assert!(matches!(output, AuthzOutput::CapImported));
        assert_eq!(args, json!({"cap":r#"{"id":"from-stdin"}"#}));

        let (_, action) = parse(&[
            "cap",
            "verify",
            " {\"id\":\"inline\"}",
            "--service",
            "escrow",
            "--action",
            "read",
            "--resource",
            "room/slot",
        ]);
        let (cmd, args, output) = request_without_read(action);
        assert_eq!(cmd, "authz.cap.verify");
        assert!(matches!(output, AuthzOutput::CapVerified));
        assert_eq!(
            args,
            json!({"cap":r#" {"id":"inline"}"#, "use":"escrow", "action":"read", "resource":"room/slot"})
        );
    }

    #[test]
    fn parses_cap_management_and_issuer_commands() {
        for (argv, expected, args) in [
            (vec!["cap", "list"], "authz.cap.list", json!({})),
            (
                vec!["cap", "remove", "id"],
                "authz.cap.remove",
                json!({"id":"id"}),
            ),
            (
                vec!["cap", "revoke", "id", "--local"],
                "authz.cap.revoke",
                json!({"id":"id", "local":true}),
            ),
            (
                vec!["issuer", "add", "ai", "did:key:issuer"],
                "authz.issuer.add",
                json!({"service":"ai", "did":"did:key:issuer"}),
            ),
            (
                vec!["issuer", "rm", "escrow", "did:key:issuer"],
                "authz.issuer.remove",
                json!({"service":"escrow", "did":"did:key:issuer"}),
            ),
        ] {
            let (_, action) = parse(&argv);
            let (cmd, actual, _) = request_without_read(action);
            assert_eq!(cmd, expected);
            assert_eq!(actual, args);
        }
    }

    #[test]
    fn renders_capability_lists_and_verification() {
        let cap = json!({"id":"0123456789abcdef0123456789abcdef", "aud":"did:key:holder",
            "iss":"did:key:issuer", "use":"ai", "rel":"guest", "act":["infer"], "res":"*", "exp":1893456000000_i64});
        let output = render_authz_caps(&json!({"issued":[{"cap":cap, "revoked":true}],
            "held":[cap], "presented":[{"node":"1234567890abcdef", "cap":cap}],
            "revoked":[{"id":cap["id"], "at":1893450000000_i64, "exp":1893456000000_i64}]}));
        for text in [
            "Issued",
            "Held",
            "Presented",
            "Revoked",
            "1234567890abcdef",
            "revoked",
            "2030-01-01T00:00:00Z",
        ] {
            assert!(output.contains(text), "missing {text} in {output}");
        }
        let output = render_authz_cap_verification(
            &json!({"ok":false, "reason":"untrusted capability root", "root":"did:key:issuer", "chain":["child", "root"]}),
        );
        assert!(output.contains("Valid: no"));
        assert!(output.contains("untrusted capability root"));
        assert!(output.contains("child -> root"));
    }

    #[test]
    fn parses_allow_add_ttl_and_rule_commands() {
        let (_, action) = parse(&[
            "allow",
            "add",
            "ai",
            "0123456789abcdef",
            "--ttl",
            "7d",
            "--note",
            "friend",
        ]);
        let (cmd, args, _) = request_without_read(action);
        assert_eq!(cmd, "authz.allow.add");
        assert_eq!(args["ttl_secs"], 604800);
        assert_eq!(args["service"], "ai");
        assert_eq!(args["subject"], "0123456789abcdef");
        assert_eq!(args["note"], "friend");
        let (_, action) = parse(&["deny", "rm", "escrow", "0123456789abcdef"]);
        assert_eq!(request_without_read(action).0, "authz.deny.remove");
        assert!(
            Cli::try_parse_from([
                "mistl",
                "authz",
                "allow",
                "add",
                "ai",
                "a",
                "--ttl",
                "7d",
                "--expires",
                "2030-01-01T00:00:00Z"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "mistl",
                "authz",
                "allow",
                "add",
                "ai",
                "a",
                "--expires",
                "tomorrow"
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_sizes_and_merges_limits_without_dropping_other_fields() {
        let (_, action) = parse(&[
            "limits",
            "escrow",
            "--subject",
            "0123456789abcdef",
            "--period",
            "month",
            "--max-stored",
            "1GiB",
        ]);
        let (cmd, args, _) = authz_request(action, |cmd, _| {
            assert_eq!(cmd, "authz.show");
            Ok(json!({"policy":{"escrow":{"limits":{"period":"day", "max_requests":12, "max_output_chars":42, "max_stored_bytes":null},"overrides":[]}}}))
        }).unwrap();
        assert_eq!(cmd, "authz.limits.set");
        assert_eq!(
            args["limits"],
            json!({"period":"month", "max_requests":12, "max_output_chars":42, "max_stored_bytes":1073741824_u64})
        );
        let (_, action) = parse(&["limits", "ai", "--subject", "0123456789abcdef", "--clear"]);
        let (_, args, _) = request_without_read(action);
        assert!(args["limits"].is_null());
        let (_, action) = parse(&["limits", "ai", "--clear"]);
        assert_eq!(request_without_read(action).1["limits"], json!({}));
        assert!(
            Cli::try_parse_from([
                "mistl",
                "authz",
                "limits",
                "ai",
                "--clear",
                "--max-requests",
                "1"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "mistl",
                "authz",
                "limits",
                "escrow",
                "--max-stored",
                "18446744073709551615GiB"
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_token_create_models_and_update_preserves_limits() {
        let (json, action) = parse(&[
            "token",
            "create",
            "app",
            "--model",
            "first",
            "--model",
            "second",
            "--period",
            "day",
            "--max-requests",
            "100",
            "--ttl",
            "30d",
            "--json",
        ]);
        assert!(json);
        let (cmd, args, output) = request_without_read(action);
        assert_eq!(cmd, "authz.token.create");
        assert!(matches!(output, AuthzOutput::Secret));
        assert_eq!(args["models"], json!(["first", "second"]));
        assert_eq!(args["limits"], json!({"period":"day", "max_requests":100}));
        assert_eq!(args["ttl_secs"], 2_592_000);
        let (_, action) = parse(&[
            "token",
            "update",
            "abc",
            "--max-requests",
            "9",
            "--clear-models",
            "--clear-expiry",
        ]);
        let (cmd, args, _) = authz_request(action, |cmd, _| {
            assert_eq!(cmd, "authz.token.list");
            Ok(json!([{"id":"abc", "limits":{"period":"month", "max_requests":3, "max_output_chars":45, "max_stored_bytes":null}}]))
        }).unwrap();
        assert_eq!(cmd, "authz.token.update");
        assert_eq!(args["models"], json!([]));
        assert_eq!(args["expires_at"], Value::Null);
        assert_eq!(
            args["limits"],
            json!({"period":"month", "max_requests":9, "max_output_chars":45, "max_stored_bytes":null})
        );
        let (_, action) = parse(&["token", "update", "abc", "--name", "new"]);
        let (_, args, _) = request_without_read(action);
        assert_eq!(args, json!({"id":"abc", "name":"new"}));
        assert!(
            Cli::try_parse_from([
                "mistl",
                "authz",
                "token",
                "update",
                "abc",
                "--model",
                "m",
                "--clear-models"
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_usage_reset_modes_tokens_and_peers() {
        for (argv, expected) in [
            (vec!["show"], "authz.show"),
            (vec!["mode", "ai", "allowlist"], "authz.mode.set"),
            (vec!["usage"], "authz.usage"),
            (vec!["usage", "ai"], "authz.usage"),
            (
                vec!["usage", "reset", "ai", "--account", "node:123"],
                "authz.usage.reset",
            ),
            (vec!["api", "require-token", "on"], "authz.api.set"),
            (vec!["token", "list"], "authz.token.list"),
            (vec!["token", "revoke", "id"], "authz.token.revoke"),
            (vec!["token", "delete", "id"], "authz.token.delete"),
            (vec!["peers"], "authz.peers"),
        ] {
            let (_, action) = parse(&argv);
            assert_eq!(request_without_read(action).0, expected);
        }
        let (_, action) = parse(&["usage", "reset", "escrow", "--account", "node:123"]);
        assert_eq!(
            request_without_read(action).1,
            json!({"service":"escrow", "account":"node:123"})
        );
        let (json, action) = parse(&["usage", "reset", "ai", "--json"]);
        assert!(json);
        assert_eq!(request_without_read(action).0, "authz.usage.reset");
        let (_, action) = parse(&["api", "require-token", "off"]);
        assert_eq!(
            request_without_read(action).1,
            json!({"require_token":false})
        );
        assert!(Cli::try_parse_from(["mistl", "authz", "usage", "ai", "reset", "escrow"]).is_err());
    }

    #[test]
    fn durations_and_sizes_are_checked_and_usage_is_readable() {
        assert_eq!(parse_authz_ttl("30s").unwrap(), 30);
        assert_eq!(parse_authz_ttl("10m").unwrap(), 600);
        assert_eq!(parse_authz_ttl("12h").unwrap(), 43200);
        assert!(parse_authz_ttl("2w").is_err());
        assert!(parse_authz_ttl("18446744073709551615d").is_err());
        assert_eq!(parse_authz_size("42").unwrap(), 42);
        assert_eq!(parse_authz_size("2KiB").unwrap(), 2048);
        assert_eq!(parse_authz_size("3MiB").unwrap(), 3 * 1024 * 1024);
        assert!(parse_authz_size("-1").is_err());
        let did = "did:key:z6Mkxxxxxxxxxxxxxxxxxxxxabcd";
        let output = render_authz_usage(
            &json!({"ai":[{"account":"node:123", "did":did, "period":"day", "requests":2, "output_chars":50, "limits":{"max_requests":10,"max_output_chars":100}}], "escrow":[{"node":"123", "did":did, "stored_bytes":1024, "limit":2147483648_u64}]}),
            None,
        );
        assert!(output.contains("did:key:z6Mk…abcd"));
        assert!(output.contains("2/10") && output.contains("50/100"));
        assert!(output.contains("1 KiB/2 GiB"));
        let policy = json!({"api":{"require_token":true},"ai":{"mode":"allowlist", "limits":{"period":"day"},"allow":[{"subject":did,"expires_at":"2030-01-01T00:00:00Z"}],"deny":[],"overrides":[]},"escrow":{"mode":"open", "limits":{"period":"day"},"allow":[],"deny":[],"overrides":[]}});
        let output = render_authz_policy(&policy);
        assert!(output.contains("did:key:z6Mk…abcd") && output.contains("2030-01-01T00:00:00Z"));
        assert!(output.contains("API token required: on") && output.contains("allowlist"));
    }
}

fn nostr_scope_answer(answer: &str) -> Result<&'static str> {
    match answer.trim().to_ascii_lowercase().as_str() {
        "common" => Ok("common"),
        "standalone" => Ok("standalone"),
        _ => bail!("cancelled; the relay was not started"),
    }
}

fn render_nostr_status(response: &Value, json_only: bool) -> Result<String> {
    if json_only {
        return Ok(serde_json::to_string_pretty(response)?);
    }
    if !response
        .get("running")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok("nostr relay: stopped".to_string());
    }
    let mut lines = vec!["nostr relay: running".to_string()];
    if let Some(url) = response.get("url").and_then(Value::as_str) {
        lines.push(format!("url: {url}"));
    }
    if let Some(tls) = response.get("tls").filter(|value| value.is_object()) {
        let source = tls
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let fingerprint = tls
            .get("sha256")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let path = tls
            .get("cert_path")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        lines.push(format!(
            "tls: {source}\n  sha256: {fingerprint}\n  certificate: {path}"
        ));
        if source == "self-signed" {
            lines.push("  Clients must trust or pin this certificate; public clients need cert_path and key_path.".to_string());
        }
    } else {
        lines.push("tls: disabled".to_string());
    }
    let number = |name| response.get(name).and_then(Value::as_u64).unwrap_or(0);
    lines.push(format!(
        "events: {}  connections: {}  subscriptions: {}  accepted: {}  rejected: {}",
        number("events"),
        number("connections"),
        number("subscriptions"),
        number("accepted"),
        number("rejected")
    ));
    let mesh = response.get("mesh").filter(|value| !value.is_null());
    let rooms = response.get("rooms").and_then(Value::as_array);
    let mesh_rooms = mesh
        .and_then(|mesh| mesh.get("rooms"))
        .and_then(Value::as_array);
    let mut room_names: Vec<&str> = rooms
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    for entry in mesh_rooms.into_iter().flatten() {
        if let Some(room) = entry.get("room").and_then(Value::as_str)
            && !room_names.contains(&room)
        {
            room_names.push(room);
        }
    }
    if rooms.is_some() || mesh_rooms.is_some() {
        if room_names.is_empty() {
            lines.push("mesh rooms: (none)".to_string());
        } else {
            lines.push("mesh rooms:".to_string());
            for room in room_names {
                let entry = mesh_rooms
                    .into_iter()
                    .flatten()
                    .find(|entry| entry.get("room").and_then(Value::as_str) == Some(room));
                if let Some(entry) = entry {
                    let number = |key: &str| {
                        entry
                            .get(key)
                            .and_then(Value::as_u64)
                            .map_or_else(|| "?".to_string(), |n| n.to_string())
                    };
                    let role = entry
                        .get("role")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let leader = entry.get("leader").and_then(Value::as_str).unwrap_or("-");
                    let epoch = entry.get("epoch").and_then(Value::as_str).unwrap_or("-");
                    lines.push(format!(
                        "  {room}  {} peer(s)  role: {role}  leader: {leader}  members: {}  epoch:seq {epoch}:{}",
                        number("peers"),
                        number("members"),
                        number("seq")
                    ));
                } else {
                    lines.push(format!("  {room}  (not joined)"));
                }
            }
        }
    }
    if let Some(mesh) = mesh {
        let count = |key: &str| mesh.get(key).and_then(Value::as_u64).unwrap_or(0);
        lines.push(format!(
            "mesh: sent {}  received {}  syncs requested {}  served {}",
            count("sent"),
            count("received"),
            count("sync_requests"),
            count("sync_served")
        ));
        if let Some(peers) = mesh.get("interest_peers").and_then(Value::as_u64) {
            lines.push(format!("interest peers: {peers}"));
        }
    }
    let upstreams = response.get("upstreams").filter(|value| value.is_object());
    if mesh.is_some() || upstreams.is_some() {
        let gateway = mesh
            .and_then(|value| value.get("gateway"))
            .and_then(Value::as_bool)
            .or_else(|| {
                upstreams
                    .and_then(|value| value.get("gateway"))
                    .and_then(Value::as_bool)
            });
        lines.push(format!(
            "gateway: {}",
            match gateway {
                Some(true) => "yes",
                Some(false) => "no",
                None => "unknown",
            }
        ));
    }
    if let Some(interest) = upstreams
        .and_then(|value| value.get("interest"))
        .and_then(Value::as_u64)
    {
        lines.push(format!("interest: {interest} filter(s)"));
    }
    if let Some(relays) = upstreams
        .and_then(|value| value.get("relays"))
        .and_then(Value::as_array)
    {
        lines.push("upstream relays:".to_string());
        for relay in relays {
            let url = relay.get("url").and_then(Value::as_str).unwrap_or("?");
            let role = relay
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let state = relay
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let number = |key: &str| {
                relay
                    .get(key)
                    .and_then(Value::as_u64)
                    .map_or_else(|| "?".to_string(), |n| n.to_string())
            };
            let error = relay.get("error").and_then(Value::as_str).unwrap_or("-");
            lines.push(format!(
                "  {url}  role: {role}  {state}  received/published {}/{}  error: {error}",
                number("received"),
                number("published")
            ));
        }
    }
    Ok(lines.join("\n"))
}

fn render_nostr_events(response: &Value, json_only: bool) -> Result<String> {
    if json_only {
        return Ok(serde_json::to_string_pretty(response)?);
    }
    let mut lines = Vec::new();
    if let Some(events) = response.get("events").and_then(Value::as_array) {
        for event in events {
            let timestamp = event.get("created_at").and_then(Value::as_i64);
            let date = timestamp
                .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
                .map(|date| {
                    date.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M:%S %z")
                        .to_string()
                })
                .unwrap_or_else(|| timestamp.map_or_else(|| "?".to_string(), |n| n.to_string()));
            let kind = event.get("kind").and_then(Value::as_u64).unwrap_or(0);
            let pubkey: String = event
                .get("pubkey")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .chars()
                .take(12)
                .collect();
            let mut content = String::new();
            for c in event
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .chars()
                .take(80)
            {
                if c.is_control() {
                    content.extend(c.escape_debug());
                } else {
                    content.push(c);
                }
            }
            lines.push(format!("{date}  kind {kind}  {pubkey}  {content}"));
        }
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod nostr_cli_tests {
    use super::*;

    #[test]
    fn nostr_start_scope_is_explicit_and_exclusive() {
        let parse = |args: &[&str]| {
            let cli = Cli::try_parse_from(["mistl", "nostr", "start"].iter().chain(args))?;
            let Some(Command::Nostr {
                action:
                    NostrAction::Start {
                        common, standalone, ..
                    },
            }) = cli.command
            else {
                panic!("not nostr start")
            };
            Ok::<_, clap::Error>((common, standalone))
        };
        assert_eq!(parse(&[]).unwrap(), (false, false));
        assert_eq!(parse(&["--common"]).unwrap(), (true, false));
        assert_eq!(parse(&["--standalone"]).unwrap(), (false, true));
        assert!(parse(&["--common", "--standalone"]).is_err());

        assert_eq!(nostr_scope_answer(" Common\n").unwrap(), "common");
        assert_eq!(nostr_scope_answer("standalone\r\n").unwrap(), "standalone");
        for cancelled in ["", "\n", "y\n"] {
            assert!(nostr_scope_answer(cancelled).is_err());
        }
    }

    #[test]
    fn parses_nostr_actions_and_repeated_query_options() {
        let cli = Cli::try_parse_from(["mistl", "nostr", "status", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Nostr {
                action: NostrAction::Status { json: true }
            })
        ));
        let cli = Cli::try_parse_from([
            "mistl",
            "nostr",
            "query",
            "--filter",
            "{}",
            "--filter",
            "{\"since\":1}",
            "--kind",
            "1",
            "--kind",
            "3",
            "--author",
            "abcd",
            "--author",
            "efgh",
            "--limit",
            "5",
            "--json",
        ])
        .unwrap();
        let Some(Command::Nostr {
            action:
                NostrAction::Query {
                    filters,
                    kinds,
                    authors,
                    limit,
                    json,
                },
        }) = cli.command
        else {
            panic!("expected nostr query");
        };
        assert_eq!(filters, ["{}", "{\"since\":1}"]);
        assert_eq!(kinds, [1, 3]);
        assert_eq!(authors, ["abcd", "efgh"]);
        assert_eq!(limit, Some(5));
        assert!(json);
    }

    #[test]
    fn renders_status_with_mesh_rooms_and_counters() {
        let status = json!({"running":true, "url":"wss://127.0.0.1:7447", "tls":{"source":"self-signed","sha256":"AA:BB","cert_path":"cert.pem"}, "events":2, "connections":3, "subscriptions":4, "accepted":5, "rejected":6, "rooms":["room-a","room-b"], "mesh":{"rooms":[{"room":"room-a","peers":3}],"sent":7,"received":8,"sync_requests":9,"sync_served":10}});
        let rendered = render_nostr_status(&status, false).unwrap();
        for part in [
            "running",
            "wss://127.0.0.1:7447",
            "AA:BB",
            "cert.pem",
            "trust or pin",
            "events: 2",
            "connections: 3",
            "subscriptions: 4",
            "accepted: 5",
            "rejected: 6",
            "room-a  3 peer(s)",
            "room-b  (not joined)",
            "mesh: sent 7  received 8  syncs requested 9  served 10",
        ] {
            assert!(rendered.contains(part), "missing {part}: {rendered}");
        }
        assert!(rendered.contains("role: unknown  leader: -  members: ?  epoch:seq -:?"));
        assert!(rendered.contains("gateway: unknown"));
        assert_eq!(
            serde_json::from_str::<Value>(&render_nostr_status(&status, true).unwrap()).unwrap(),
            status
        );
        assert!(
            render_nostr_status(&json!({"running":false}), false)
                .unwrap()
                .contains("stopped")
        );
    }

    #[test]
    fn renders_cluster_and_upstream_status() {
        let status = json!({
            "running": true,
            "tls": null,
            "mesh": {
                "gateway": false,
                "interest_peers": 2,
                "rooms": [
                    {"room":"one", "peers":2, "role":"follower", "leader":"0123456789abcdef", "members":3, "epoch":"abc", "seq":42},
                    {"room":"two", "peers":0, "role":"candidate", "leader":null, "members":1, "epoch":null, "seq":0}
                ]
            },
            "upstreams": {
                "gateway": false,
                "interest": 3,
                "relays": [
                    {"url":"wss://relay.example.com", "role":"upstream", "state":"backoff", "received":12, "published":7, "error":"connection failed"},
                    {"url":"ws://relay.example.net", "role":"bridge", "state":"idle", "received":0, "published":0, "error":null}
                ]
            }
        });
        let rendered = render_nostr_status(&status, false).unwrap();
        for part in [
            "tls: disabled",
            "one  2 peer(s)  role: follower  leader: 0123456789abcdef  members: 3  epoch:seq abc:42",
            "two  0 peer(s)  role: candidate  leader: -  members: 1  epoch:seq -:0",
            "gateway: no",
            "interest peers: 2",
            "interest: 3 filter(s)",
            "wss://relay.example.com  role: upstream  backoff  received/published 12/7  error: connection failed",
            "ws://relay.example.net  role: bridge  idle  received/published 0/0  error: -",
        ] {
            assert!(rendered.contains(part), "missing {part}: {rendered}");
        }
    }

    #[test]
    fn renders_standalone_gateway_and_missing_upstream_fields() {
        let status = json!({"running":true, "upstreams":{"gateway":true, "relays":[{}]}});
        let rendered = render_nostr_status(&status, false).unwrap();
        assert!(rendered.contains("gateway: yes"));
        assert!(rendered.contains("?  role: unknown  unknown  received/published ?/?  error: -"));
        assert!(!rendered.contains("interest:"));
        assert!(!rendered.contains("interest peers:"));

        let zero = json!({"running":true, "mesh":{"interest_peers":0}, "upstreams":{"interest":0}});
        let rendered = render_nostr_status(&zero, false).unwrap();
        assert!(rendered.contains("interest peers: 0"));
        assert!(rendered.contains("interest: 0 filter(s)"));
    }

    #[test]
    fn renders_events_without_splitting_unicode_or_lines() {
        let content = format!("{}\n{}", "猫".repeat(78), "tail");
        let response = json!({"events":[{"created_at":0,"kind":1,"pubkey":"abcdefghijklmnop","content":content}]});
        let rendered = render_nostr_events(&response, false).unwrap();
        assert_eq!(rendered.lines().count(), 1);
        assert!(rendered.contains("kind 1  abcdefghijkl"));
        assert!(rendered.contains("\\nt"));
        assert!(!rendered.contains("tail"));
        assert_eq!(
            serde_json::from_str::<Value>(&render_nostr_events(&response, true).unwrap()).unwrap(),
            response
        );
    }
}

fn escrow_slots_request(room: String) -> (&'static str, Value) {
    ("escrow.auto.slots", json!({"room": room}))
}

fn render_escrow_status(response: &Value, json_only: bool) -> Result<String> {
    let mut text = serde_json::to_string_pretty(response)?;
    if !json_only {
        if let Some(rooms) = response.get("rooms").and_then(Value::as_array) {
            for room in rooms {
                let Some(auto) = room.get("auto").filter(|v| v.is_object()) else {
                    continue;
                };
                let providers = auto.get("providers").and_then(Value::as_array);
                let total = providers.map_or(0, Vec::len);
                let online = providers.map_or(0, |items| {
                    items
                        .iter()
                        .filter(|p| p.get("online").and_then(Value::as_bool) == Some(true))
                        .count()
                });
                let number = |key| auto.get(key).and_then(Value::as_u64).unwrap_or(0);
                let room_name = room.get("room").and_then(Value::as_str).unwrap_or("-");
                text.push_str(&format!(
                    "\n{room_name}:\n  auto: {total} providers ({online} online), target {} - {} healthy, {} replicating, {} degraded, {} conflicts",
                    number("target"), number("healthy"), number("replicating"), number("degraded"), number("conflicts")
                ));
            }
        }
    }
    Ok(text)
}

fn render_escrow_slots(response: &Value) -> String {
    let mut lines = vec![format!(
        "{:<12}  {:>8}  {:<12}  {}",
        "SLOT", "SEQ", "STATE", "CONFIRMED/TARGET"
    )];
    if let Some(slots) = response.get("slots").and_then(Value::as_array) {
        for slot in slots {
            let id: String = slot
                .get("slot")
                .and_then(Value::as_str)
                .unwrap_or("-")
                .chars()
                .take(12)
                .collect();
            let seq = slot.get("seq").and_then(Value::as_u64).unwrap_or(0);
            let state = slot.get("state").and_then(Value::as_str).unwrap_or("-");
            let confirmed = slot.get("confirmed").and_then(Value::as_u64).unwrap_or(0);
            let target = slot.get("target").and_then(Value::as_u64).unwrap_or(0);
            lines.push(format!(
                "{id:<12}  {seq:>8}  {state:<12}  {confirmed}/{target}"
            ));
        }
    }
    lines.join("\n")
}

// -- `mistl store`: tc-storage-cli-style human output --------------------
//
// tc-storage's `storage-cli` prints plain human text by default and never
// JSON (see its `cmd/tc-storage/main.go`): `put-file` prints just the CID,
// `get-file` prints "name\t<size> bytes\t<checksum>", `parse-link` prints
// "type=... room=... folder=... file=... cid=...", `sandbox-list` prints
// one entry per line, and every command reports failure as "error: <msg>"
// on stderr with a non-zero exit. `mistl store` matches that by default
// (formatting client-side from the daemon's unchanged JSON response) and
// falls back to the previous pretty-JSON behavior under `--json`.

/// Print "error: <msg>" to stderr and exit 1, tc-storage-cli's error
/// convention -- used for every `mistl store` command instead of the rest
/// of the CLI's default anyhow-chain formatting.
fn store_error(error: anyhow::Error) -> ! {
    eprintln!("error: {error}");
    std::process::exit(1);
}

/// Resolve the existing parent while preserving a not-yet-created export filename.
fn escrow_export_path(path: &str) -> Result<std::path::PathBuf> {
    let path = std::path::Path::new(path);
    let name = path
        .file_name()
        .context("export path requires a file name")?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let parent = std::fs::canonicalize(parent).context("export parent directory must exist")?;
    anyhow::ensure!(parent.is_dir(), "export parent must be a directory");
    Ok(parent.join(name))
}

/// Resolve `path` to an absolute path, or exit via [`store_error`] with the
/// same "error: <msg>" convention as every other `store` failure (rather
/// than propagating a differently-formatted error through the rest of the
/// CLI's anyhow chain).
fn canonicalize_or_die(path: &str) -> std::path::PathBuf {
    match std::fs::canonicalize(path) {
        Ok(abs) => abs,
        Err(_) => store_error(anyhow::anyhow!("file not found: {path}")),
    }
}

/// The daemon writes `--output` files from its own working directory, so a
/// relative path is resolved here, against the directory the user typed it in.
fn caller_output(output: Option<String>) -> Option<String> {
    output.map(|path| match std::path::absolute(&path) {
        Ok(abs) => abs.to_string_lossy().into_owned(),
        Err(_) => path,
    })
}

/// Send a `store.*` request and print either pretty JSON (`--json`) or a
/// human-rendered line built by `render` from the response. Errors (from
/// the request itself, or from JSON formatting) go through [`store_error`].
fn store_call(
    cmd: &str,
    args: Value,
    json: bool,
    render: impl FnOnce(&Value) -> String,
) -> Result<()> {
    let response = match request(cmd, args) {
        Ok(response) => response,
        Err(error) => store_error(error),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&response)?);
    } else {
        println!("{}", render(&response));
    }
    Ok(())
}

fn sandbox_import(path: String, json: bool) -> Result<()> {
    let abs = canonicalize_or_die(&path);
    store_call(
        "store.sandbox.import",
        json!({ "path": abs.to_string_lossy() }),
        json,
        render_sandbox_import,
    )
}

fn sandbox_list(json: bool) -> Result<()> {
    store_call("store.sandbox.ls", json!({}), json, render_sandbox_ls)
}

/// `mistl store connect`: like [`store_call`], but the peer count also
/// decides the exit code (tc-storage-cli's `connect` prints its
/// node/room/peer summary either way, then fails if zero peers connected).
fn store_connect(room: Option<String>, json: bool) -> Result<()> {
    let response = match request("store.connect", json!({ "room": room })) {
        Ok(response) => response,
        Err(error) => store_error(error),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&response)?);
    } else {
        println!("{}", render_connect(&response));
    }
    let peer_count = response
        .get("peers")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if peer_count == 0 {
        store_error(anyhow::anyhow!("no peers connected"));
    }
    Ok(())
}

/// `mistl store folder-get`: like [`store_call`], but also flushes the
/// response's batched `progress` lines to stderr (prefixed "… ", matching
/// tc-storage-cli) before the primary output, and any `skipped` files after
/// it -- see `storage::folder_share`'s module doc for why progress is
/// batched rather than streamed.
fn store_folder_get(url: String, json: bool) -> Result<()> {
    let response = match request("store.folder-get", json!({ "url": url })) {
        Ok(response) => response,
        Err(error) => store_error(error),
    };
    if let Some(lines) = response.get("progress").and_then(Value::as_array) {
        for line in lines.iter().filter_map(Value::as_str) {
            eprintln!("… {line}");
        }
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&response)?);
    } else {
        println!("{}", render_folder_get(&response));
    }
    if let Some(skipped) = response.get("skipped").and_then(Value::as_array) {
        for entry in skipped.iter().filter_map(Value::as_str) {
            eprintln!("  skipped: {entry}");
        }
    }
    Ok(())
}

fn render_cid(response: &Value) -> String {
    response
        .get("cid")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn render_get(response: &Value) -> String {
    let name = response
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let size = response
        .get("size")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let output = response
        .get("output")
        .and_then(Value::as_str)
        .unwrap_or_default();
    format!("saved {name} ({size} bytes) to {output}")
}

fn render_ls(response: &Value) -> String {
    let entries = response.as_array().cloned().unwrap_or_default();
    if entries.is_empty() {
        return "(empty)".to_string();
    }
    entries
        .iter()
        .map(|entry| {
            let cid = entry.get("cid").and_then(Value::as_str).unwrap_or_default();
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let size = entry
                .get("size")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            let stored_at = entry
                .get("stored_at")
                .and_then(Value::as_str)
                .unwrap_or_default();
            format!("{cid}\t{name}\t{size} bytes\t{stored_at}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Matches tc-storage-cli's `get-file` line exactly
/// (`"%s\t%d bytes\t%s\n", file.Name, file.Size, file.Checksum`). Unlike
/// tc-storage's version (metadata only), mistl's `store.get-file` also
/// materializes the file -- noted separately on stderr so the primary
/// stdout line stays script-compatible with tc-storage's.
fn render_get_file(response: &Value) -> String {
    let name = response
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let size = response
        .get("size")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let checksum = response
        .get("checksum")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Some(output) = response.get("output").and_then(Value::as_str) {
        eprintln!("saved to {output}");
    }
    if response.get("checksum_ok").and_then(Value::as_bool) == Some(false) {
        eprintln!("warning: checksum mismatch");
    }
    if let Some(note) = response.get("note").and_then(Value::as_str) {
        eprintln!("note: {note}");
    }
    format!("{name}\t{size} bytes\t{checksum}")
}

/// Matches tc-storage-cli's `parse-link` line exactly
/// (`"type=%s room=%s folder=%s file=%s cid=%s\n"`).
fn render_parse_link(response: &Value) -> String {
    let field = |key: &str| {
        response
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    format!(
        "type={} room={} folder={} file={} cid={}",
        field("type"),
        field("room_id"),
        field("folder_id"),
        field("file_id"),
        field("cid"),
    )
}

fn render_sandbox_import(response: &Value) -> String {
    response
        .get("imported")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Guidance shown when `store sandbox ls` finds nothing. Without it an empty
/// sandbox prints nothing at all, which looks the same as a failure.
const SANDBOX_EMPTY_HINT: &str =
    "sandbox is empty. Add files with `mistl store sandbox import <path>`.";

/// One file name per line, unchanged for scripts. When the sandbox is empty the
/// guidance goes to stderr (like the other `store` notes, e.g. `saved to ...`)
/// so stdout stays exactly what it was and a script reading it line by line
/// never mistakes the guidance for a file name.
fn render_sandbox_ls(response: &Value) -> String {
    let entries = response
        .get("entries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    if let Some(hint) = sandbox_ls_hint(&entries) {
        eprintln!("{hint}");
    }
    entries.join("\n")
}

fn sandbox_ls_hint(entries: &[&str]) -> Option<&'static str> {
    entries.is_empty().then_some(SANDBOX_EMPTY_HINT)
}

fn render_sandbox_rm(response: &Value) -> String {
    response
        .get("removed")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn render_sandbox_export(response: &Value) -> String {
    let name = response
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let size = response
        .get("size")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    let output = response
        .get("output")
        .and_then(Value::as_str)
        .unwrap_or_default();
    format!("exported {name} ({size} bytes) to {output}")
}

/// Matches tc-storage-cli's `connect` output
/// (`"node=%s room=%s peers=%d\n"` + one `"peer %s"` line each) when the
/// response carries a single `room` -- i.e. an explicit `--room` was given,
/// or exactly one room was involved (one `storage.room_ids` entry
/// configured, or none). This single-room shape is frozen: it is the
/// contract tc-storage-cli's own `connect` output must keep matching byte
/// for byte, so existing scripts parsing it don't break now that the store
/// can join several rooms at once.
///
/// When there is no single `room` (zero or several rooms joined, none of
/// them singled out), the response instead carries a `rooms` array and this
/// renders `"node=%s rooms=%s,%s,... peers=%d\n"` (comma-joined, in the
/// order the daemon returned them -- sorted), followed by the same `peer
/// %s` lines.
fn render_connect(response: &Value) -> String {
    let node_id = response
        .get("node_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let peers = response
        .get("peers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let header = if let Some(room) = response.get("room").and_then(Value::as_str) {
        format!("node={node_id} room={room} peers={}", peers.len())
    } else if let Some(rooms) = response.get("rooms").and_then(Value::as_array) {
        let rooms = rooms
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(",");
        format!("node={node_id} rooms={rooms} peers={}", peers.len())
    } else {
        format!("node={node_id} room= peers={}", peers.len())
    };
    let mut lines = vec![header];
    lines.extend(
        peers
            .iter()
            .filter_map(Value::as_str)
            .map(|id| format!("peer {id}")),
    );
    lines.join("\n")
}

/// Matches tc-storage-cli's `folder-get` output
/// (`"folder: %s\nsaved %d file(s):\n"` + one `"  %s"` line each).
fn render_folder_get(response: &Value) -> String {
    let folder_name = response
        .get("folder_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let files = response
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut lines = vec![
        format!("folder: {folder_name}"),
        format!("saved {} file(s):", files.len()),
    ];
    lines.extend(
        files
            .iter()
            .filter_map(Value::as_str)
            .map(|path| format!("  {path}")),
    );
    lines.join("\n")
}

/// `mistl store folder-share start`: publish a directory, print its link.
fn store_folder_share_start(
    path: String,
    passphrase: String,
    name: Option<String>,
    room: Option<String>,
    json: bool,
) -> Result<()> {
    let abs = canonicalize_or_die(&path);
    let response = match request(
        "store.folder-share",
        json!({
            "path": abs.to_string_lossy(),
            "passphrase": passphrase,
            "name": name,
            "room": room,
        }),
    ) {
        Ok(response) => response,
        Err(error) => store_error(error),
    };
    flush_progress(&response);
    if json {
        println!("{}", serde_json::to_string_pretty(&response)?);
    } else {
        println!("{}", render_folder_share_start(&response));
    }
    Ok(())
}

/// Flush a response's batched `progress` lines to stderr ("… " prefixed,
/// matching tc-storage-cli), shared by the folder-get/share commands
/// (folder-sync registers instantly and has no synchronous progress to
/// flush -- see [`render_folder_sync_start`]).
fn flush_progress(response: &Value) {
    if let Some(lines) = response.get("progress").and_then(Value::as_array) {
        for line in lines.iter().filter_map(Value::as_str) {
            eprintln!("… {line}");
        }
    }
}

/// A folder sync's display destination: its managed sandbox subdirectory
/// (the normal case) if `sandbox_dir` is set, else its raw `local_dir` (a
/// legacy entry, or one registered with an explicit `--dir` override).
fn folder_sync_destination(sync: &Value) -> String {
    match sync.get("sandbox_dir").and_then(Value::as_str) {
        Some(sandbox_dir) if !sandbox_dir.is_empty() => format!("sandbox/{sandbox_dir}"),
        _ => sync
            .get("local_dir")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    }
}

/// `mistl store folder-sync start`: the daemon persists a `"connecting"`
/// entry and returns immediately -- the access-grant handshake and first
/// fetch run in the background (retried automatically if the owner is
/// offline), so this only ever prints a registration confirmation, never
/// sync progress.
fn render_folder_sync_start(response: &Value) -> String {
    let sync = response.get("sync").cloned().unwrap_or_default();
    format!(
        "registered sync for folder {:?} ({}) into {}\nconnecting and fetching in the background \
         -- run `mistl store folder-sync ls` for status, `mistl store sandbox export` to extract files",
        sync.get("folder_name")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        sync.get("folder_id")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        folder_sync_destination(&sync),
    )
}

fn render_folder_sync_ls(response: &Value) -> String {
    let syncs = response
        .get("syncs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if syncs.is_empty() {
        return "no active folder syncs".to_string();
    }
    let mut lines = vec![format!("{} folder sync(s):", syncs.len())];
    lines.extend(syncs.iter().map(|sync| {
        let status = sync
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("synced");
        let mut line = format!(
            "  {} {:?} -> {} (room {}, status {status}, last sync {})",
            sync.get("folder_id")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            sync.get("folder_name")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            folder_sync_destination(sync),
            sync.get("room_id")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            sync.get("last_synced_at")
                .and_then(Value::as_str)
                .unwrap_or("never"),
        );
        if let Some(error) = sync.get("last_error").and_then(Value::as_str) {
            line.push_str(&format!(" [error: {error}]"));
        }
        line
    }));
    lines.join("\n")
}

fn render_folder_share_start(response: &Value) -> String {
    format!(
        "sharing folder {} in room {} ({} file(s) published)\nshare link:\n{}",
        response
            .get("folder_id")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        response
            .get("room_id")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        response
            .get("files_published")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        response
            .get("share_url")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    )
}

fn render_folder_share_ls(response: &Value) -> String {
    let shares = response
        .get("shares")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if shares.is_empty() {
        return "no shared folders".to_string();
    }
    let mut lines = vec![format!("{} shared folder(s):", shares.len())];
    lines.extend(shares.iter().map(|share| {
        format!(
            "  {} {:?} from {} (room {}, last published {})",
            share
                .get("folder_id")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            share
                .get("folder_name")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            share
                .get("local_dir")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            share
                .get("room_id")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            share
                .get("last_published_at")
                .and_then(Value::as_str)
                .unwrap_or("never"),
        )
    }));
    lines.join("\n")
}

fn render_stopped(response: &Value) -> String {
    if response
        .get("stopped")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        "stopped".to_string()
    } else {
        "not found".to_string()
    }
}

// -- `mistl sched`: human-readable job/run rendering ----------------------

/// `mistl sched ls`: one row per job, tab-separated, sorted by name (as
/// returned by `sched.ls`). `next_run` prints "-" when null (job disabled or
/// otherwise not scheduled). A final line names the time zone schedules are
/// read in (when the daemon reports one).
fn render_sched_ls(response: &Value) -> String {
    let jobs = response
        .get("jobs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if jobs.is_empty() {
        return with_sched_zone_line("no scheduled jobs".to_string(), response);
    }
    let mut lines = vec!["ID\tNAME\tENABLED\tSCHEDULE\tNEXT RUN".to_string()];
    lines.extend(jobs.iter().map(|job| {
        let id = job.get("id").and_then(Value::as_str).unwrap_or_default();
        let name = job.get("name").and_then(Value::as_str).unwrap_or_default();
        let enabled = job.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let schedule = job
            .get("schedule")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let next_run = job.get("next_run").and_then(Value::as_str).unwrap_or("-");
        format!("{id}\t{name}\t{enabled}\t{schedule}\t{next_run}")
    }));
    with_sched_zone_line(lines.join("\n"), response)
}

fn with_sched_zone_line(mut text: String, response: &Value) -> String {
    let zone = &response["timezone"];
    if let Some(offset) = zone["offset"].as_str() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("Schedule time zone: ");
        match zone["name"].as_str() {
            Some(name) => text.push_str(&format!("{name} (UTC{offset})")),
            None => text.push_str(&format!("UTC{offset}")),
        }
    }
    text
}

/// `sched add/set/enable`: print the saved job exactly as before, then note
/// on stderr when an enabled job will not run automatically yet.
fn sched_save_call(cmd: &str, args: Value) -> Result<()> {
    let job = request(cmd, args)?;
    println!("{}", serde_json::to_string_pretty(&job)?);
    if job.get("enabled").and_then(Value::as_bool) == Some(true)
        && let Ok(listed) = request("sched.ls", json!({}))
        && let Some(note) = sched_paused_note(&listed)
    {
        eprintln!("{note}");
    }
    Ok(())
}

/// Why `sched.ls`'s `next_run` times will not fire right now (the
/// `auto_run_paused` field), or `None` when automatic runs are active.
fn sched_paused_note(response: &Value) -> Option<&'static str> {
    match response.get("auto_run_paused").and_then(Value::as_str)? {
        "external_connections_off" => Some(
            "note: external connections are OFF, so jobs do not run (neither on schedule nor \
             with `mistl sched run`): a job runs an arbitrary command and mistl cannot tell \
             whether it connects externally. Jobs are saved; NEXT RUN shows the schedule only. \
             Use `mistl network on` to run them; times that pass while OFF are skipped.",
        ),
        "scheduler_disabled" => Some(
            "note: automatic runs are off (scheduler.enabled = false); NEXT RUN shows the \
             schedule only. `mistl sched run <id>` still runs a job now.",
        ),
        _ => None,
    }
}

/// `mistl sched logs`: one block per run (newest first, as returned by
/// `sched.logs`), separated by a blank line.
fn render_sched_logs(response: &Value) -> String {
    let runs = response
        .get("runs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if runs.is_empty() {
        return "no runs recorded".to_string();
    }
    runs.iter()
        .map(render_sched_run)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Render one run record: a header line (start time, job name, OK/FAIL plus
/// exit code, duration if both timestamps parse) followed by its output,
/// indented and capped at [`SCHED_LOG_OUTPUT_LINES`] lines.
fn render_sched_run(run: &Value) -> String {
    let job_name = run
        .get("job_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let started_at = run
        .get("started_at")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let ended_at = run.get("ended_at").and_then(Value::as_str);
    let ok = run.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let exit_code = run.get("exit_code").and_then(Value::as_i64);
    let outcome = if ok {
        "OK".to_string()
    } else {
        match exit_code {
            Some(code) => format!("FAIL({code})"),
            None => "FAIL".to_string(),
        }
    };
    let mut header = format!("{started_at}  {job_name}  {outcome}");
    if let Some(ended_at) = ended_at
        && let Some(duration) = sched_duration(started_at, ended_at)
    {
        header.push_str(&format!("  ({duration})"));
    }
    let output = run
        .get("output")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut lines = vec![header];
    lines.extend(
        truncate_sched_output(output)
            .into_iter()
            .map(|line| format!("    {line}")),
    );
    lines.join("\n")
}

/// Elapsed wall-clock time between two RFC3339 timestamps, formatted to one
/// decimal place of seconds, or `None` if either fails to parse.
fn sched_duration(started_at: &str, ended_at: &str) -> Option<String> {
    let started = chrono::DateTime::parse_from_rfc3339(started_at).ok()?;
    let ended = chrono::DateTime::parse_from_rfc3339(ended_at).ok()?;
    let seconds = (ended - started).num_milliseconds().max(0) as f64 / 1000.0;
    Some(format!("{seconds:.1}s"))
}

/// Max output lines shown per run in `sched logs` before truncating.
const SCHED_LOG_OUTPUT_LINES: usize = 10;

/// Split `output` into lines, capping at [`SCHED_LOG_OUTPUT_LINES`] and
/// appending a "… (truncated)" marker line if more remain.
fn truncate_sched_output(output: &str) -> Vec<String> {
    if output.is_empty() {
        return Vec::new();
    }
    let lines: Vec<&str> = output.lines().collect();
    if lines.len() <= SCHED_LOG_OUTPUT_LINES {
        return lines.into_iter().map(str::to_string).collect();
    }
    let mut truncated: Vec<String> = lines[..SCHED_LOG_OUTPUT_LINES]
        .iter()
        .map(|line| line.to_string())
        .collect();
    truncated.push("… (truncated)".to_string());
    truncated
}

/// `mistl sched next`: one upcoming RFC3339 time per line.
fn render_sched_next(response: &Value) -> String {
    let times = response
        .get("times")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    with_sched_zone_line(times, response)
}

// -- `mistl bot`: human-readable pipeline/run rendering --------------------
//
// Same shape as the `sched` renderers above: `bot list` is a
// `render_sched_ls`-style tab-separated table, `bot logs` is a
// `render_sched_run`-style one-block-per-run listing. `bot run`/`status`/
// `enable`/`disable`/`items` stay pretty-JSON via `client_call`, matching
// the Wave 2 brief's CLI UX spec.

/// `mistl bot list`: one row per pipeline, tab-separated
/// (`ID ENABLED SCHEDULE NEXT RUN LAST RUN LAST STATUS`). `LAST STATUS` is
/// `"OK (N delivered)"`, `"FAIL: <error>"`, or `"-"` when the pipeline has
/// never run.
fn render_bot_ls(response: &Value) -> String {
    let pipelines = response
        .get("pipelines")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if pipelines.is_empty() {
        return "no bot pipelines configured".to_string();
    }
    let mut lines = vec!["ID\tENABLED\tSCHEDULE\tNEXT RUN\tLAST RUN\tLAST STATUS".to_string()];
    lines.extend(pipelines.iter().map(|pipeline| {
        let id = pipeline
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let enabled = pipeline
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let schedule = pipeline
            .get("schedule")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let next_run = pipeline
            .get("next_run")
            .and_then(Value::as_str)
            .unwrap_or("-");
        let (last_run_at, last_status) = bot_last_run_columns(pipeline.get("last_run"));
        format!("{id}\t{enabled}\t{schedule}\t{next_run}\t{last_run_at}\t{last_status}")
    }));
    lines.join("\n")
}

/// `(LAST RUN, LAST STATUS)` for one `bot.list` pipeline entry's `last_run`
/// (a `RunRecord` or `null`).
fn bot_last_run_columns(last_run: Option<&Value>) -> (String, String) {
    let Some(run) = last_run.filter(|v| !v.is_null()) else {
        return ("-".to_string(), "-".to_string());
    };
    let started_at = run
        .get("started_at")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let status = if run.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let delivered = run
            .get("delivered_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        format!("OK ({delivered} delivered)")
    } else {
        let error = run
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        format!("FAIL: {error}")
    };
    (started_at, status)
}

/// `mistl bot logs`: one block per run (newest first, as returned by
/// `bot.logs`), separated by a blank line.
fn render_bot_logs(response: &Value) -> String {
    let runs = response
        .get("runs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if runs.is_empty() {
        return "no bot runs recorded".to_string();
    }
    runs.iter()
        .map(render_bot_run)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Render one `RunRecord`: a header line (start time, pipeline id, OK/FAIL,
/// duration if both timestamps parse) followed by fetched/delivered counts
/// and, on failure, the error.
fn render_bot_run(run: &Value) -> String {
    let pipeline_id = run
        .get("pipeline_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let started_at = run
        .get("started_at")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let ended_at = run.get("ended_at").and_then(Value::as_str);
    let ok = run.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let fetched = run
        .get("fetched_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let delivered = run
        .get("delivered_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let mut header = format!(
        "{started_at}  {pipeline_id}  {}",
        if ok { "OK" } else { "FAIL" }
    );
    if let Some(ended_at) = ended_at
        && let Some(duration) = sched_duration(started_at, ended_at)
    {
        header.push_str(&format!("  ({duration})"));
    }
    let mut lines = vec![
        header,
        format!("    fetched={fetched} delivered={delivered}"),
    ];
    if let Some(error) = run.get("error").and_then(Value::as_str) {
        lines.push(format!("    error: {error}"));
    }
    lines.join("\n")
}

// -- `mistl tunnel`: human-readable forward/trust/rule rendering ----------
//
// Same `render_sched_ls`-style tab-separated table shape as the renderers
// above. The renderers read IPC response fields defensively rather than
// asserting they're present; a missing field renders as an empty column.

fn start_tunnel_room(room: Option<&str>) -> Result<String> {
    let result = match room {
        Some(room) => request("tunnel.room.join", json!({"room":room}))?,
        None => request("tunnel.start", json!({}))?,
    };
    Ok(result["room"]
        .as_str()
        .context("missing tunnel room")?
        .to_string())
}

fn tunnel_room_column(response: &Value, row: Option<&Value>) -> String {
    if response["rooms"]
        .as_array()
        .is_some_and(|rooms| rooms.len() > 1)
    {
        format!(
            "{}\t",
            row.map_or("ROOM", |r| r["room"].as_str().unwrap_or("-"))
        )
    } else {
        String::new()
    }
}

/// `mistl tunnel ls`: one row per entry in `tunnel.status`'s `forwards` list.
fn render_tunnel_forwards(response: &Value) -> String {
    let forwards = response
        .get("forwards")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if forwards.is_empty() {
        return if response["running"] == false {
            "the tunnel is stopped; `mistl tunnel start` restores saved forwards".to_string()
        } else {
            "no forwards configured".to_string()
        };
    }
    let mut lines = vec![format!(
        "{}DIRECTION\tPROTO\tADDR\tLISTEN\tTARGET\tSTATE\tCONNS\tTX\tRX",
        tunnel_room_column(response, None)
    )];
    lines.extend(forwards.iter().map(|f| {
        let direction = f
            .get("direction")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let proto = f.get("proto").and_then(Value::as_str).unwrap_or_default();
        let addr = f.get("addr").and_then(Value::as_str).unwrap_or_default();
        let listen_port = f
            .get("listen_port")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        let target = f.get("target").and_then(Value::as_str).unwrap_or_default();
        let state = tunnel_forward_state(f);
        let conns = f
            .get("active_conns")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let bytes_tx = f
            .get("bytes_out")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let bytes_rx = f
            .get("bytes_in")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        format!(
            "{}{direction}\t{proto}\t{addr}\t{listen_port}\t{target}\t{state}\t{conns}\t{bytes_tx}\t{bytes_rx}", tunnel_room_column(response,Some(f))
        )
    }));
    lines.join("\n")
}

/// The STATE column of `mistl tunnel ls`: the listener state, with the
/// host's decision on a connect forward folded in.
fn tunnel_forward_state(forward: &Value) -> String {
    let state = forward["state"].as_str().unwrap_or_default();
    if state == "error" {
        return match forward["error"].as_str() {
            Some(error) => format!("error: {error}"),
            None => "error".to_string(),
        };
    }
    if forward["awaiting_approval"] == true {
        return "waiting for the host to approve".to_string();
    }
    if forward["denied_at_ms"].is_u64() {
        return "denied by the host".to_string();
    }
    if forward["active_conns"].as_u64().is_some_and(|n| n > 0) {
        return "connected".to_string();
    }
    state.to_string()
}

/// One `mistl tunnel invite` argument: the service key to put in the link
/// and, when this node does not serve it yet, the `tunnel.forward.add` args
/// that serve it the same way `mistl tunnel serve` does. Accepts the
/// `tunnel serve` form (`8080`, `udp://9000`, `127.0.0.1:8080`) and the key
/// form `tunnel ls` prints (`tcp:8080`).
fn invite_target(target: &str, status: &Value) -> (String, Option<Value>) {
    let (proto, addr, _) = forward_args::parse_forward(target);
    let (key, addr) = if forward_args::is_valid_remote_target(addr) {
        let key = forward_args::split_node_scope(addr).0.to_string();
        let port = key.rsplit(':').next().unwrap_or_default().to_string();
        (key, port)
    } else {
        (forward_args::forward_key(proto, addr), addr.to_string())
    };
    // Leave anything that is not a service to the daemon's own error.
    if !forward_args::is_valid_remote_target(&key) {
        return (key, None);
    }
    let served = status["forwards"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|f| {
            f["direction"] == "serve"
                && f["target"]
                    .as_str()
                    .is_some_and(|t| forward_args::split_node_scope(t).0 == key)
        });
    if served {
        return (key, None);
    }
    let proto = key.split(':').next().unwrap_or("tcp").to_string();
    let forward = json!({
        "direction": "serve",
        "proto": proto,
        "addr": addr,
        "listen_port": -1,
        "target": key,
    });
    (key, Some(forward))
}

/// `mistl tunnel approve` / `deny` without an id: the connection requests
/// waiting for this node's decision, with the commands that answer them.
fn render_tunnel_pending(response: &Value) -> String {
    let pending: Vec<&Value> = response["pending_auth"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    if pending.is_empty() {
        return "no connection requests are waiting".to_string();
    }
    let mut lines = vec![format!(
        "{}ID\tPEER\tSERVICE\tVERIFIED\tHOLDER DID\tPERSON DID",
        tunnel_room_column(response, None)
    )];
    for item in &pending {
        lines.push(format!(
            "{}{}\t{}\t{}\t{}\t{}\t{}",
            tunnel_room_column(response, Some(item)),
            item["id"],
            item["peer_id"].as_str().unwrap_or("-"),
            item["forward_key"].as_str().unwrap_or("-"),
            if item["verified"] == false {
                "no"
            } else {
                "yes"
            },
            item["did"].as_str().unwrap_or("-"),
            item["person"].as_str().unwrap_or("-"),
        ));
    }
    lines.push(
        "Check the peer and the service, then: mistl tunnel approve <ID> [--remember] \
         or mistl tunnel deny <ID>. --remember is not kept for unverified peers."
            .to_string(),
    );
    lines.join("\n")
}

/// `mistl tunnel join`: what to open, and what to expect next.
fn render_tunnel_join(response: &Value) -> String {
    let mut lines = Vec::new();
    match response["name"].as_str().filter(|name| !name.is_empty()) {
        Some(name) => lines.push(format!("joined: {name}")),
        None => lines.push("joined".to_string()),
    }
    for service in response["services"].as_array().into_iter().flatten() {
        lines.push(format!(
            "open {} ({} port {} on the host)",
            service["local"].as_str().unwrap_or("-"),
            service["proto"].as_str().unwrap_or("-"),
            service["port"],
        ));
    }
    lines.push(
        "The host may have to approve your first connection. `mistl tunnel ls` shows its state."
            .to_string(),
    );
    lines.join("\n")
}

/// `mistl tunnel trust` (no `--revoke`): one row per entry in
/// `tunnel.status`'s `trust` list, plus a reminder of the `--revoke` syntax
/// (`<peer_id>@<forward_key>`, matched against the PEER/TARGET columns
/// printed here -- see `TunnelAction::Trust`).
fn render_tunnel_trust(response: &Value) -> String {
    let trust = response
        .get("trust")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if trust.is_empty() {
        return "no trust entries".to_string();
    }
    let mut lines = vec!["PEER\tTARGET\tDECISION".to_string()];
    lines.extend(trust.iter().map(|entry| {
        let peer_id = entry
            .get("peer_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let target = entry
            .get("target")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let decision = entry
            .get("decision")
            .and_then(Value::as_str)
            .unwrap_or_default();
        format!("{peer_id}\t{target}\t{decision}")
    }));
    lines.push(String::new());
    lines.push("revoke with: mistl tunnel trust --revoke <peer_id>@<target>".to_string());
    lines.join("\n")
}

fn tunnel_rule_request(action: TunnelRuleAction) -> (&'static str, Value) {
    match action {
        TunnelRuleAction::Ls => ("tunnel.rules.list", json!({})),
        TunnelRuleAction::Add {
            action,
            peer,
            proto,
            ports,
            hosts,
            note,
        } => {
            let mut args = serde_json::Map::new();
            args.insert("action".to_string(), action.into());
            for (key, value) in [
                ("peer", peer),
                ("proto", proto),
                ("ports", ports),
                ("hosts", hosts),
                ("note", note),
            ] {
                if let Some(value) = value {
                    args.insert(key.to_string(), value.into());
                }
            }
            ("tunnel.rules.add", Value::Object(args))
        }
        TunnelRuleAction::Rm { id } => ("tunnel.rules.remove", json!({ "id": id })),
    }
}

/// `mistl tunnel rule ls`: one row per entry in `tunnel.rules.list`.
fn render_tunnel_rules(response: &Value) -> String {
    let rules = response
        .get("rules")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if rules.is_empty() {
        return "no proposal rules".to_string();
    }
    let mut lines = vec!["ID\tACTION\tPEER\tPROTO\tPORTS\tHOSTS\tNOTE".to_string()];
    lines.extend(rules.iter().map(|rule| {
        ["id", "action", "peer", "proto", "ports", "hosts", "note"]
            .iter()
            .map(|key| {
                let mut field = String::new();
                for c in rule
                    .get(*key)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .chars()
                {
                    if c.is_control() {
                        field.extend(c.escape_debug());
                    } else {
                        field.push(c);
                    }
                }
                field
            })
            .collect::<Vec<_>>()
            .join("\t")
    }));
    lines.join("\n")
}

#[cfg(test)]
mod tunnel_invite_cli_tests {
    use super::*;

    #[test]
    fn tunnel_rooms_and_room_columns() {
        for args in [
            vec!["room", "--join"],
            vec!["room", "--join", "second"],
            vec!["room", "--leave", "second"],
            vec!["serve", "--room", "second", "22"],
            vec!["rm", "--room", "second", "tcp:22"],
            vec!["propose", "--room", "second", "peer", "10022:22"],
            vec!["invite", "--room", "second", "22"],
        ] {
            Cli::try_parse_from(["mistl", "tunnel"].into_iter().chain(args)).unwrap();
        }
        assert!(
            Cli::try_parse_from(["mistl", "tunnel", "room", "--join", "a", "--leave", "b"])
                .is_err()
        );
        let status = json!({"rooms":[{"room":"first"},{"room":"second"}],
            "forwards":[{"room":"second","target":"tcp:22"}],
            "pending_auth":[{"room":"second","id":4}]});
        assert!(render_tunnel_forwards(&status).contains("second\t"));
        assert!(render_tunnel_pending(&status).contains("second\t4"));
    }

    #[test]
    fn parses_invite_and_join() {
        let parsed =
            Cli::try_parse_from(["mistl", "tunnel", "invite", "8080", "--name", "Demo"]).unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Tunnel { action: TunnelAction::Invite { targets, name: Some(name), json: false, room: None } })
                if targets == ["8080"] && name == "Demo"
        ));
        let parsed =
            Cli::try_parse_from(["mistl", "tunnel", "join", "-", "--port", "8081", "--json"])
                .unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Tunnel { action: TunnelAction::Join { link, port: Some(8081), json: true } })
                if link == "-"
        ));
        assert!(Cli::try_parse_from(["mistl", "tunnel", "join"]).is_err());
        assert!(Cli::try_parse_from(["mistl", "tunnel", "join", "-", "--port", "0"]).is_err());
    }

    #[test]
    fn join_output_names_the_address_without_claiming_to_leave() {
        let mut response = json!({
            "name": "Demo", "previous_room": "dummy-room",
            "services": [{ "proto": "tcp", "port": 8080, "local": "127.0.0.1:8081" }],
        });
        let text = render_tunnel_join(&response);
        assert!(text.contains("joined: Demo") && text.contains("open 127.0.0.1:8081"));
        assert!(!text.contains("dummy-room"));
        response["previous_room"] = Value::Null;
        assert!(!render_tunnel_join(&response).contains("go back"));
    }

    #[test]
    fn invite_serves_a_named_service_that_is_not_served_yet() {
        let status = json!({ "forwards": [
            { "direction": "serve", "target": "tcp:8080" },
            { "direction": "connect", "target": "udp:9000@dummy-node" },
        ] });
        // Already served, in either form: nothing to add.
        assert_eq!(invite_target("8080", &status), ("tcp:8080".into(), None));
        assert_eq!(
            invite_target("tcp:8080", &status),
            ("tcp:8080".into(), None)
        );
        // A connect forward is not a served service.
        let (key, serve) = invite_target("udp://9000", &status);
        assert_eq!(key, "udp:9000");
        assert_eq!(
            serve.unwrap(),
            json!({ "direction": "serve", "proto": "udp", "addr": "9000",
                    "listen_port": -1, "target": "udp:9000" })
        );
        let (key, serve) = invite_target("tcp:3000", &status);
        assert_eq!(
            (key.as_str(), serve.unwrap()["addr"].clone()),
            ("tcp:3000", json!("3000"))
        );
        // Not a service: left to the daemon's error, never served.
        assert_eq!(invite_target("vm:demo", &status).1, None);
        assert_eq!(invite_target("0", &status).1, None);
    }

    #[test]
    fn approve_without_an_id_lists_the_waiting_requests() {
        let parsed = Cli::try_parse_from(["mistl", "tunnel", "approve"]).unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Tunnel {
                action: TunnelAction::Approve {
                    id: None,
                    remember: false
                }
            })
        ));
        let parsed =
            Cli::try_parse_from(["mistl", "tunnel", "approve", "3", "--remember"]).unwrap();
        assert!(matches!(
            parsed.command,
            Some(Command::Tunnel {
                action: TunnelAction::Approve {
                    id: Some(3),
                    remember: true
                }
            })
        ));
        assert_eq!(
            render_tunnel_pending(&json!({ "pending_auth": [] })),
            "no connection requests are waiting"
        );
        let text = render_tunnel_pending(&json!({ "pending_auth": [
            { "id": 3, "peer_id": "dummy-peer", "forward_key": "tcp:8080", "verified": false },
        ] }));
        assert!(text.contains("3\tdummy-peer\ttcp:8080\tno"), "{text}");
        assert!(text.contains("mistl tunnel approve <ID>"), "{text}");
    }

    #[test]
    fn ls_shows_the_hosts_decision_and_traffic() {
        let forward = |extra: Value| {
            let mut f = json!({ "direction": "connect", "proto": "tcp", "addr": "127.0.0.1:8080",
                "listen_port": 8080, "target": "tcp:8080@dummy-node", "state": "listening",
                "active_conns": 0, "bytes_in": 7, "bytes_out": 5 });
            f.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            f
        };
        let row = |extra| render_tunnel_forwards(&json!({ "forwards": [forward(extra)] }));
        assert!(row(json!({})).ends_with("\tlistening\t0\t5\t7"));
        assert!(
            row(json!({ "awaiting_approval": true })).contains("waiting for the host to approve")
        );
        assert!(row(json!({ "denied_at_ms": 1 })).contains("denied by the host"));
        assert!(row(json!({ "active_conns": 1 })).contains("\tconnected\t1"));
        assert!(
            row(json!({ "state": "error", "error": "port in use" })).contains("error: port in use")
        );
        assert!(
            render_tunnel_forwards(&json!({ "running": false, "forwards": [] }))
                .contains("stopped")
        );
    }
}

#[cfg(test)]
mod tunnel_rule_cli_tests {
    use super::*;

    fn parse_rule(args: &[&str]) -> TunnelRuleAction {
        let parsed = Cli::try_parse_from(args).unwrap();
        let Some(Command::Tunnel {
            action: TunnelAction::Rule { action },
        }) = parsed.command
        else {
            panic!("expected tunnel rule command");
        };
        action
    }

    #[test]
    fn proposal_rule_commands_build_ipc_requests() {
        assert_eq!(
            tunnel_rule_request(parse_rule(&["mistl", "tunnel", "rule", "ls"])),
            ("tunnel.rules.list", json!({}))
        );
        assert_eq!(
            tunnel_rule_request(parse_rule(&["mistl", "tunnel", "rule", "add", "allow"])),
            ("tunnel.rules.add", json!({ "action": "allow" }))
        );
        assert_eq!(
            tunnel_rule_request(parse_rule(&[
                "mistl",
                "tunnel",
                "rule",
                "add",
                "deny",
                "--peer",
                "0123456789abcdef",
                "--proto",
                "udp",
                "--ports",
                "22, 80,8000-8100",
                "--hosts",
                "host1,host2",
                "--note",
                "test rule",
            ])),
            (
                "tunnel.rules.add",
                json!({
                    "action": "deny", "peer": "0123456789abcdef", "proto": "udp",
                    "ports": "22, 80,8000-8100", "hosts": "host1,host2", "note": "test rule"
                })
            )
        );
        assert_eq!(
            tunnel_rule_request(parse_rule(&["mistl", "tunnel", "rule", "rm", "r-1234"])),
            ("tunnel.rules.remove", json!({ "id": "r-1234" }))
        );
        assert!(Cli::try_parse_from(["mistl", "tunnel", "rule", "add"]).is_err());
        assert!(Cli::try_parse_from(["mistl", "tunnel", "rule", "add", "maybe"]).is_err());
        assert!(Cli::try_parse_from(["mistl", "tunnel", "rule", "rm"]).is_err());
    }

    #[test]
    fn proposal_rules_render_empty_and_missing_lists() {
        assert_eq!(
            render_tunnel_rules(&json!({ "rules": [] })),
            "no proposal rules"
        );
        assert_eq!(render_tunnel_rules(&json!({})), "no proposal rules");
    }

    #[test]
    fn proposal_rules_render_all_columns_and_escape_controls() {
        let response = json!({ "rules": [
            {
                "id": "r-1234", "action": "allow", "peer": "0123456789abcdef",
                "proto": "tcp", "ports": "22,80", "hosts": "loopback",
                "note": "SSH\tand\nweb\u{1b}"
            },
            { "id": "r-5678", "action": "deny", "peer": "*", "proto": "*",
              "ports": "*", "hosts": "*", "note": "日本語" }
        ] });
        assert_eq!(
            render_tunnel_rules(&response),
            "ID\tACTION\tPEER\tPROTO\tPORTS\tHOSTS\tNOTE\n\
             r-1234\tallow\t0123456789abcdef\ttcp\t22,80\tloopback\tSSH\\tand\\nweb\\u{1b}\n\
             r-5678\tdeny\t*\t*\t*\t*\t日本語"
        );
    }
}

#[cfg(test)]
mod store_output_tests {
    use super::*;

    #[test]
    fn relative_output_paths_resolve_against_the_callers_directory() {
        let cwd = std::env::current_dir().unwrap();
        let resolved = caller_output(Some("restored/notes.md".into())).unwrap();
        assert_eq!(
            std::path::Path::new(&resolved),
            cwd.join("restored").join("notes.md")
        );
        let absolute = cwd
            .join("already-absolute.md")
            .to_string_lossy()
            .into_owned();
        assert_eq!(caller_output(Some(absolute.clone())), Some(absolute));
        assert_eq!(caller_output(None), None);
    }
}

#[cfg(test)]
mod bot_render_tests {
    use super::*;

    #[test]
    fn render_bot_logs_reports_no_runs() {
        assert_eq!(
            render_bot_logs(&json!({ "runs": [] })),
            "no bot runs recorded"
        );
    }

    #[test]
    fn render_bot_logs_formats_a_successful_run_with_duration_and_counts() {
        let response = json!({
            "runs": [{
                "pipeline_id": "news-audio",
                "started_at": "2026-07-12T00:00:00Z",
                "ended_at": "2026-07-12T00:00:02Z",
                "ok": true,
                "error": null,
                "fetched_count": 2,
                "delivered_count": 2,
            }]
        });
        let rendered = render_bot_logs(&response);
        assert!(
            rendered.starts_with("2026-07-12T00:00:00Z  news-audio  OK  (2.0s)"),
            "{rendered}"
        );
        assert!(rendered.contains("fetched=2 delivered=2"), "{rendered}");
    }

    #[test]
    fn render_bot_logs_shows_the_error_line_for_a_failed_run() {
        let response = json!({
            "runs": [{
                "pipeline_id": "news-audio",
                "started_at": "2026-07-12T00:00:00Z",
                "ended_at": "2026-07-12T00:00:01Z",
                "ok": false,
                "error": "source failed: could not join room",
                "fetched_count": 0,
                "delivered_count": 0,
            }]
        });
        let rendered = render_bot_logs(&response);
        assert!(rendered.contains("FAIL"), "{rendered}");
        assert!(
            rendered.contains("error: source failed: could not join room"),
            "{rendered}"
        );
    }

    #[test]
    fn render_bot_logs_separates_multiple_runs_with_a_blank_line() {
        let response = json!({
            "runs": [
                {
                    "pipeline_id": "news-audio",
                    "started_at": "2026-07-12T00:00:00Z",
                    "ended_at": "2026-07-12T00:00:01Z",
                    "ok": true,
                    "error": null,
                    "fetched_count": 1,
                    "delivered_count": 1,
                },
                {
                    "pipeline_id": "news-audio",
                    "started_at": "2026-07-11T00:00:00Z",
                    "ended_at": "2026-07-11T00:00:01Z",
                    "ok": true,
                    "error": null,
                    "fetched_count": 1,
                    "delivered_count": 1,
                },
            ]
        });
        let rendered = render_bot_logs(&response);
        assert_eq!(rendered.matches("\n\n").count(), 1);
    }
}

#[cfg(test)]
mod store_render_tests {
    use super::*;

    #[test]
    fn render_connect_matches_tc_storage_format() {
        let response = json!({
            "node_id": "abc123",
            "room": "tc-storage-cli",
            "peers": ["peer1", "peer2"],
        });
        assert_eq!(
            render_connect(&response),
            "node=abc123 room=tc-storage-cli peers=2\npeer peer1\npeer peer2"
        );
    }

    #[test]
    fn render_sandbox_ls_empty_keeps_stdout_empty_and_hints_on_stderr() {
        for response in [json!({ "entries": [] }), json!({})] {
            assert_eq!(render_sandbox_ls(&response), "");
        }
        let hint = sandbox_ls_hint(&[]).expect("empty sandbox should be explained");
        assert!(hint.contains("empty"), "{hint}");
        assert!(hint.contains("mistl store sandbox import <path>"), "{hint}");
    }

    #[test]
    fn render_sandbox_ls_lists_one_file_per_line_without_a_hint() {
        let response = json!({ "entries": ["a.txt", "docs/b.md"] });
        assert_eq!(render_sandbox_ls(&response), "a.txt\ndocs/b.md");
        assert_eq!(sandbox_ls_hint(&["a.txt", "docs/b.md"]), None);

        let single = json!({ "entries": ["only.txt"] });
        assert_eq!(render_sandbox_ls(&single), "only.txt");
    }

    #[test]
    fn render_connect_renders_multiple_rooms_comma_joined() {
        // No `room` field: several `storage.room_ids` joined at once, none
        // singled out by an explicit `--room`.
        let response = json!({
            "node_id": "abc123",
            "rooms": ["a", "b"],
            "peers": ["peer1"],
        });
        assert_eq!(
            render_connect(&response),
            "node=abc123 rooms=a,b peers=1\npeer peer1"
        );
    }

    #[test]
    fn render_folder_sync_start_shows_the_sandbox_destination() {
        let response = json!({
            "sync": {
                "folder_id": "folder-1",
                "folder_name": "Fixture Folder",
                "local_dir": "C:\\Users\\testuser\\AppData\\Local\\mistl\\sandbox\\Fixture Folder",
                "sandbox_dir": "Fixture Folder",
            }
        });
        let rendered = render_folder_sync_start(&response);
        assert!(
            rendered.contains("into sandbox/Fixture Folder"),
            "{rendered}"
        );
    }

    #[test]
    fn render_folder_sync_start_falls_back_to_local_dir_for_a_dir_override() {
        let response = json!({
            "sync": {
                "folder_id": "folder-1",
                "folder_name": "Fixture Folder",
                "local_dir": "D:\\my-sync-target",
                "sandbox_dir": "",
            }
        });
        let rendered = render_folder_sync_start(&response);
        assert!(rendered.contains("into D:\\my-sync-target"), "{rendered}");
    }

    #[test]
    fn render_folder_sync_ls_shows_sandbox_destination_and_status() {
        let response = json!({
            "syncs": [{
                "folder_id": "folder-1",
                "folder_name": "Fixture Folder",
                "local_dir": "C:\\data\\sandbox\\Fixture Folder",
                "sandbox_dir": "Fixture Folder",
                "room_id": "room-1",
                "status": "synced",
                "last_synced_at": "2026-07-09T00:00:00Z",
            }]
        });
        let rendered = render_folder_sync_ls(&response);
        assert!(rendered.contains("sandbox/Fixture Folder"), "{rendered}");
        assert!(rendered.contains("status synced"), "{rendered}");
    }

    #[test]
    fn render_folder_sync_ls_reports_errors() {
        let response = json!({
            "syncs": [{
                "folder_id": "folder-1",
                "folder_name": "Fixture Folder",
                "local_dir": "C:\\data\\sandbox\\Fixture Folder",
                "sandbox_dir": "Fixture Folder",
                "room_id": "room-1",
                "status": "error",
                "last_synced_at": null,
                "last_error": "owner offline",
            }]
        });
        let rendered = render_folder_sync_ls(&response);
        assert!(rendered.contains("[error: owner offline]"), "{rendered}");
    }
}

#[cfg(test)]
mod sched_render_tests {
    use super::*;

    #[test]
    fn render_sched_ls_reports_no_jobs() {
        assert_eq!(render_sched_ls(&json!({ "jobs": [] })), "no scheduled jobs");
    }

    #[test]
    fn render_sched_ls_lists_jobs_with_next_run() {
        let response = json!({
            "jobs": [{
                "id": "job-042117",
                "name": "backup",
                "schedule": "@daily",
                "command": "backup.sh",
                "enabled": true,
                "created_at": "2026-07-01T00:00:00Z",
                "updated_at": "2026-07-01T00:00:00Z",
                "next_run": "2026-07-11T00:00:00Z",
            }]
        });
        let rendered = render_sched_ls(&response);
        assert_eq!(
            rendered,
            "ID\tNAME\tENABLED\tSCHEDULE\tNEXT RUN\n\
             job-042117\tbackup\ttrue\t@daily\t2026-07-11T00:00:00Z"
        );
    }

    #[test]
    fn sched_paused_note_explains_offline_and_keeps_the_table_unchanged() {
        let job = json!({
            "id": "job-042117",
            "name": "backup",
            "schedule": "@daily",
            "enabled": true,
            "next_run": "2026-07-11T00:00:00Z",
        });
        let offline = json!({ "jobs": [job], "auto_run_paused": "external_connections_off" });
        let note = sched_paused_note(&offline).unwrap();
        assert!(note.contains("OFF"), "{note}");
        assert!(note.contains("mistl network on"), "{note}");
        assert!(note.contains("arbitrary command"), "{note}");
        // stdout stays the same table; the note goes to stderr.
        assert_eq!(
            render_sched_ls(&offline),
            render_sched_ls(&json!({ "jobs": [job] }))
        );
        assert!(
            sched_paused_note(&json!({ "auto_run_paused": "scheduler_disabled" }))
                .unwrap()
                .contains("scheduler.enabled")
        );
        assert!(sched_paused_note(&json!({ "jobs": [], "auto_run_paused": null })).is_none());
        // Older daemons without the field print no note.
        assert!(sched_paused_note(&json!({ "jobs": [] })).is_none());
    }

    #[test]
    fn render_sched_ls_names_the_time_zone_when_reported() {
        let response = json!({
            "jobs": [{
                "id": "job-042117",
                "name": "backup",
                "schedule": "@daily",
                "enabled": true,
                "next_run": "2026-07-11T00:00:00+09:00",
            }],
            "timezone": {
                "name": "Asia/Tokyo",
                "offset": "+09:00",
            },
        });
        assert_eq!(
            render_sched_ls(&response),
            "ID\tNAME\tENABLED\tSCHEDULE\tNEXT RUN\n\
             job-042117\tbackup\ttrue\t@daily\t2026-07-11T00:00:00+09:00\n\
             Schedule time zone: Asia/Tokyo (UTC+09:00)"
        );
        // Also with no jobs: the zone is still worth knowing before adding one.
        assert_eq!(
            render_sched_ls(&json!({
                "jobs": [],
                "timezone": { "name": null, "offset": "-05:00" },
            })),
            "no scheduled jobs\nSchedule time zone: UTC-05:00"
        );
    }

    #[test]
    fn render_sched_next_lists_times_then_the_time_zone() {
        let response = json!({
            "times": ["2026-07-11T00:00:00+09:00", "2026-07-12T00:00:00+09:00"],
            "timezone": {
                "name": "Asia/Tokyo",
                "offset": "+09:00",
            },
        });
        assert_eq!(
            render_sched_next(&response),
            "2026-07-11T00:00:00+09:00\n2026-07-12T00:00:00+09:00\n\
             Schedule time zone: Asia/Tokyo (UTC+09:00)"
        );
        assert_eq!(
            render_sched_next(&json!({
                "times": [],
                "timezone": { "name": null, "offset": "+00:00" },
            })),
            "Schedule time zone: UTC+00:00"
        );
        assert_eq!(
            render_sched_next(&json!({ "times": ["2026-07-11T00:00:00Z"] })),
            "2026-07-11T00:00:00Z"
        );
    }

    #[test]
    fn sched_add_help_explains_the_time_zone_and_dst() {
        use clap::CommandFactory;
        let mut command = Cli::command();
        let add = command
            .find_subcommand_mut("sched")
            .and_then(|sched| sched.find_subcommand_mut("add"))
            .expect("sched add exists");
        // Collapse line wraps so the check does not depend on terminal width.
        let help = add
            .render_long_help()
            .to_string()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            help.contains("local time zone of the machine running the mistl daemon"),
            "{help}"
        );
        assert!(help.contains("daylight saving time"), "{help}");
        assert!(help.contains("first occurrence"), "{help}");
        assert!(help.contains("skip missing times"), "{help}");
    }

    #[test]
    fn render_sched_logs_reports_no_runs() {
        assert_eq!(
            render_sched_logs(&json!({ "runs": [] })),
            "no runs recorded"
        );
    }

    #[test]
    fn render_sched_logs_formats_a_successful_run_with_duration() {
        let response = json!({
            "runs": [{
                "job_id": "job-1",
                "job_name": "backup",
                "started_at": "2026-07-10T00:00:00Z",
                "ended_at": "2026-07-10T00:00:02Z",
                "exit_code": 0,
                "ok": true,
                "output": "done\n",
            }]
        });
        let rendered = render_sched_logs(&response);
        assert!(
            rendered.starts_with("2026-07-10T00:00:00Z  backup  OK  (2.0s)"),
            "{rendered}"
        );
        assert!(rendered.contains("    done"), "{rendered}");
    }

    #[test]
    fn render_sched_logs_formats_a_failed_run_with_exit_code() {
        let response = json!({
            "runs": [{
                "job_id": "job-1",
                "job_name": "backup",
                "started_at": "2026-07-10T00:00:00Z",
                "ended_at": "2026-07-10T00:00:01Z",
                "exit_code": 1,
                "ok": false,
                "output": "error: disk full\n",
            }]
        });
        let rendered = render_sched_logs(&response);
        assert!(rendered.contains("FAIL(1)"), "{rendered}");
    }

    #[test]
    fn render_sched_logs_truncates_long_output() {
        let output = (1..=15)
            .map(|n| format!("line{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let response = json!({
            "runs": [{
                "job_id": "job-1",
                "job_name": "chatty",
                "started_at": "2026-07-10T00:00:00Z",
                "ended_at": "2026-07-10T00:00:01Z",
                "exit_code": 0,
                "ok": true,
                "output": output,
            }]
        });
        let rendered = render_sched_logs(&response);
        assert!(rendered.contains("line10"), "{rendered}");
        assert!(!rendered.contains("line11"), "{rendered}");
        assert!(rendered.contains("… (truncated)"), "{rendered}");
    }

    #[test]
    fn render_sched_logs_handles_missing_ended_at_without_a_duration() {
        let response = json!({
            "runs": [{
                "job_id": "job-1",
                "job_name": "still-running",
                "started_at": "2026-07-10T00:00:00Z",
                "ended_at": null,
                "exit_code": null,
                "ok": false,
                "output": "",
            }]
        });
        let rendered = render_sched_logs(&response);
        assert_eq!(rendered, "2026-07-10T00:00:00Z  still-running  FAIL");
    }
}

#[cfg(test)]
mod escrow_membership_cli_tests {
    use super::*;

    #[test]
    fn escrow_mesh_cli_status_and_slots() {
        let parsed = Cli::try_parse_from(["mistl", "escrow", "slots", "room-a"]).unwrap();
        let Some(Command::Escrow {
            action: EscrowAction::Slots { room },
        }) = parsed.command
        else {
            panic!("expected slots command")
        };
        assert_eq!(
            escrow_slots_request(room),
            ("escrow.auto.slots", json!({"room":"room-a"}))
        );
        assert!(Cli::try_parse_from(["mistl", "escrow", "slots"]).is_err());
        assert!(matches!(
            Cli::try_parse_from(["mistl", "escrow", "status-json"])
                .unwrap()
                .command,
            Some(Command::Escrow {
                action: EscrowAction::StatusJson
            })
        ));
        let status = json!({"rooms":[{"room":"mesh", "auto": {"target":3,
            "providers":[{"online":true},{"online":true},{"online":false}],
            "healthy":120,"replicating":3,"degraded":1,"conflicts":0}}, {"room":"raft"}]});
        let text = render_escrow_status(&status, false).unwrap();
        assert!(text.contains("mesh:\n  auto: 3 providers (2 online), target 3 - 120 healthy, 3 replicating, 1 degraded, 0 conflicts"));
        assert!(
            !render_escrow_status(&status, true)
                .unwrap()
                .contains("  auto:")
        );
        let slots = render_escrow_slots(
            &json!({"slots":[{"slot":"abcdefghijklmnop","seq":7,"state":"replicating","confirmed":2,"target":3}]}),
        );
        assert!(slots.contains("abcdefghijkl") && !slots.contains("abcdefghijklmnop"));
        assert!(slots.contains("replicating") && slots.contains("2/3"));
        assert!(
            render_escrow_slots(&json!({"slots":[{"slot":"日本語abcdefghi"}]})).contains("日本語")
        );
    }

    #[test]
    fn escrow_transfer_cli_parses_rooms_and_force() {
        let parsed = Cli::try_parse_from([
            "mistl",
            "escrow",
            "export",
            "out.mistl-escrow",
            "--room",
            "a",
            "--room",
            "b",
            "--force",
        ])
        .unwrap();
        let Some(Command::Escrow {
            action: EscrowAction::Export { file, rooms, force },
        }) = parsed.command
        else {
            panic!("expected export command")
        };
        assert_eq!(file, "out.mistl-escrow");
        assert_eq!(rooms, ["a", "b"]);
        assert!(force);
        let parsed = Cli::try_parse_from(["mistl", "escrow", "export", "out"]).unwrap();
        assert!(
            matches!(parsed.command, Some(Command::Escrow { action: EscrowAction::Export { rooms, force: false, .. } }) if rooms.is_empty())
        );
        for rooms_args in [vec![], vec!["--room", "a", "--room", "b"]] {
            let mut args = vec!["mistl", "escrow", "import", "in.mistl-escrow"];
            args.extend(rooms_args);
            let parsed = Cli::try_parse_from(args).unwrap();
            let Some(Command::Escrow {
                action: EscrowAction::Import { file, rooms },
            }) = parsed.command
            else {
                panic!("expected import command")
            };
            assert_eq!(file, "in.mistl-escrow");
            assert!(rooms.is_empty() || rooms == ["a", "b"]);
        }
        assert!(Cli::try_parse_from(["mistl", "escrow", "import", "in", "--force"]).is_err());
        assert!(Cli::try_parse_from(["mistl", "escrow", "export"]).is_err());
    }

    #[test]
    fn escrow_export_cli_resolves_parent_of_new_file() {
        let name = format!("escrow-cli-{:016x}.mistl-escrow", rand::random::<u64>());
        let cwd = std::fs::canonicalize(".").unwrap();
        assert_eq!(escrow_export_path(&name).unwrap(), cwd.join(&name));
        assert_eq!(
            escrow_export_path(cwd.join(&name).to_str().unwrap()).unwrap(),
            cwd.join(&name)
        );
        assert!(!cwd.join(&name).exists());
        assert!(escrow_export_path(&format!("{name}/missing/export")).is_err());
    }

    #[test]
    fn explicit_membership_preserves_isolated_instance_and_list_arguments() {
        let parsed = Cli::try_parse_from([
            "mistl",
            "--instance",
            "backup",
            "--state-dir",
            "state",
            "escrow",
            "membership",
            "room-a",
            "--voters",
            "0000000000000001,0000000000000002,0000000000000003",
            "--learners",
            "0000000000000004,0000000000000005",
        ])
        .unwrap();
        assert_eq!(parsed.instance.as_deref(), Some("backup"));
        assert_eq!(parsed.state_dir, Some(std::path::PathBuf::from("state")));
        let Some(Command::Escrow {
            action:
                EscrowAction::Membership {
                    room,
                    voters,
                    learners,
                },
        }) = parsed.command
        else {
            panic!("expected membership command")
        };
        assert_eq!(room, "room-a");
        assert_eq!(voters.len(), 3);
        assert_eq!(learners.len(), 2);
        assert!(Cli::try_parse_from(["mistl", "escrow", "membership", "room-a"]).is_err());
    }
}
