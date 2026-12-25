//! Self-update from GitHub Releases: list, check, verify, and stage binaries.
//! Explicit versions may install older releases or prereleases; automatic
//! updates and apply without a version remain upgrade-only. Prerelease
//! builds follow the prerelease track even with `[update] prerelease` off.
//!
//! Policy is "download & stage": `update.apply` (and the background task
//! when `[update] auto_apply` is on) downloads the release binary for this
//! build's target triple, verifies its SHA-256 against the release's
//! `SHA256SUMS.txt`, runs it once, and swaps the on-disk executable in place
//! (see [`swap`]). The compressed archive is preferred; the binary unpacked
//! from it ([`archive`]) must match the same checksum as the raw one. The
//! staged version takes effect on the next daemon start. With
//! `[update] auto_restart`, a background auto-stage waits until
//! [`restart_blockers`] finds nothing a restart would cut off. An
//! explicit `update.apply {"restart": true}` requests an immediate restart
//! after a successful swap or when that version is already staged.
//!
//! Release layout (produced by the release workflow): raw binaries named
//! `mistl-v{version}-{target-triple}` (`.exe` on Windows) plus a
//! `SHA256SUMS.txt` with `sha256sum`-style `<hex>  <filename>` lines.
//! Releases without a raw binary for [`TARGET`] (e.g. older archive-only
//! releases) are reported as `asset_available: false` and are never
//! staged; users are pointed at the release page instead. A binary whose
//! checksum can't be verified is never written over the exe.

mod archive;
mod state;
pub(crate) mod state_format;
mod swap;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tracing::{debug, info, warn};

use crate::config::UpdateConfig;
use crate::daemon::AppState;

pub(crate) use state::{relative_name, saved_identity_dirs};
pub use swap::watch;

/// GitHub repo used when `[update] repo` is empty.
pub const REPO_DEFAULT: &str = "tik-choco/mistl";
/// Rust target triple this binary was built for (emitted by build.rs).
pub const TARGET: &str = env!("MISTL_TARGET");
/// Version baked into this binary. CI stamps it to the release tag, so it
/// equals the tag minus the leading `v`.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) fn cmd_restore_state(json: bool) -> Result<()> {
    let wait = Duration::from_secs(1);
    ensure!(
        crate::runtime::daemon_lock_free(wait)?,
        "stop the daemon before restoring instance state"
    );
    let data = crate::config::data_dir()?;
    let _idle = crate::runtime::lock_daemon_idle(&data, Duration::ZERO)?
        .context("stop the daemon before restoring instance state")?;
    let summary = state::restore(&crate::config::config_dir()?, &data, None)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!(
            "Snapshot v{} → v{}. Restored {} files, {} unchanged, {} added since the snapshot.",
            summary.from, summary.to, summary.restored, summary.unchanged, summary.added_by_new
        );
        if let Some(copy) = &summary.newer_board_posts {
            println!(
                "Newer board posts are kept in {0}. To add them after updating again, stop the \
                 daemon and run: mistl board import {0}",
                copy.display()
            );
        }
    }
    summary.log();
    ensure!(
        summary.errors.is_empty(),
        "instance state was only partially restored"
    );
    Ok(())
}

/// Minisign public key (the base64 line of `minisign.pub`, `RW...`) that
/// release checksums must be signed with. Baked in at build time from the
/// `MISTL_RELEASE_PUBKEY` env var (see docs/release-signing.md); `None` in
/// dev builds and until a release key exists, in which case the updater
/// keeps its unsigned behaviour and logs a warning.
pub const RELEASE_PUBKEY: Option<&str> = option_env!("MISTL_RELEASE_PUBKEY");

/// [`RELEASE_PUBKEY`], treating an empty value (CI exports the variable even
/// when the repo variable is unset) as "no key".
fn release_pubkey() -> Option<&'static str> {
    RELEASE_PUBKEY.filter(|key| !key.trim().is_empty())
}

/// Release asset holding the detached minisign signature of `SHA256SUMS.txt`.
const SUMS_SIG_ASSET: &str = "SHA256SUMS.txt.minisig";
/// A minisig file is ~350 bytes; anything bigger is not one.
const MAX_SIG_BYTES: u64 = 4 * 1024;

/// Delay before the background task's first check after daemon startup,
/// so updates never compete with startup work.
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(30);
/// Re-read enabled state and cadence even during a long check interval.
const CONFIG_RECHECK: Duration = Duration::from_secs(1);
/// Allow the daemon and its users time to settle after an automatic stage.
const RESTART_GRACE: Duration = Duration::from_secs(60);
/// How often to re-check idleness and the restart settings.
const IDLE_POLL: Duration = Duration::from_secs(60);

/// Work that ended this recently may be one step of a longer job.
const QUIET: Duration = Duration::from_secs(60);

static RESTART_WAITER_RUNNING: AtomicBool = AtomicBool::new(false);

/// Handle `update.*` IPC commands:
/// - `update.status` `{}` -> version/target/config plus install state and
///   the last background/manual check result. `restart_blocked_by` lists
///   `{kind, detail}` for whatever an automatic restart would wait for now;
///   `rejected` is the release that failed here and is skipped, or `null`.
///   `rollback_ready`: a working copy of this version was kept when staging.
/// - `update.check` `{}` -> `{current, latest, update_available,
///   asset_available, notes_url}`.
/// - `update.releases` `{limit?: number}` -> `{current, target, auto_apply,
///   releases: [{version, prerelease, published_at, asset_available, current,
///   downgrade, notes_url}]}`, including prereleases but excluding drafts
///   (default 20, maximum 50).
/// - `update.apply` `{restart?: bool, version?: string}` -> `{updated: false, current,
///   latest}` when already up to date, else download + verify + stage and
///   `{updated: true, from, to, restart: "none"|"scheduled"}`. Explicit
///   versions allow downgrades and add `downgrade` and `auto_apply` fields.
pub async fn handle(cmd: &str, args: Value, state: &Arc<AppState>) -> Result<Value> {
    if cmd != "update.status" {
        state.network.require_online()?;
        if crate::runtime::CHANNEL != "stable" {
            bail!("self-update is disabled for development/preview builds");
        }
    }
    match cmd {
        "update.status" => cmd_status(state).await,
        "update.check" => cmd_check(state).await,
        "update.releases" => cmd_releases(args, state).await,
        "update.apply" => cmd_apply(args, state).await,
        _ => bail!("unknown update command: {cmd}"),
    }
}

async fn cmd_status(state: &Arc<AppState>) -> Result<Value> {
    let update = state.config().update;
    // The exe updates replace is the one this process runs from.
    let exe_path = crate::runtime::current_exe()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let (last_check, last_result) = last_check();
    Ok(json!({
        "current": CURRENT_VERSION,
        "target": TARGET,
        "repo": effective_repo(&update.repo),
        "auto_check": update.auto_check,
        "auto_apply": update.auto_apply,
        "auto_restart": update.auto_restart,
        "staged": staged_version(),
        "rollback_ready": backup_cell().lock().expect("update: backup lock").is_some(),
        "restart_blocked_by": restart_blockers().await,
        "rejected": crate::config::data_dir().ok().and_then(|dir| swap::rejected(&dir)),
        "check_interval_hours": update.check_interval_hours,
        "installed": crate::install::is_installed(),
        "exe_path": exe_path,
        "autostart_enabled": crate::install::autostart_enabled(),
        "cli_path_enabled": crate::install::cli_path_enabled(),
        "last_check": last_check,
        "last_result": last_result,
    }))
}

async fn cmd_check(state: &Arc<AppState>) -> Result<Value> {
    let update = state.config().update;
    let repo = effective_repo(&update.repo);
    let client = build_client()?;
    let release =
        fetch_latest_release_recorded(&client, &repo, include_prereleases(&update)).await?;

    let update_available = is_update_available(CURRENT_VERSION, &release.version);
    let asset_available = release
        .asset(&asset_name(&release.version, TARGET))
        .is_some();
    record_check(if update_available {
        format!("v{} available", release.version)
    } else {
        "up to date".to_string()
    });
    debug!(
        current = CURRENT_VERSION,
        latest = %release.version,
        update_available,
        asset_available,
        "update: checked"
    );

    Ok(json!({
        "current": CURRENT_VERSION,
        "latest": release.version,
        "update_available": update_available,
        "asset_available": asset_available,
        "notes_url": release.notes_url,
    }))
}

async fn cmd_releases(args: Value, state: &Arc<AppState>) -> Result<Value> {
    let update = state.config().update;
    let repo = effective_repo(&update.repo);
    let client = build_client()?;
    let limit = release_limit(&args);
    let url = format!("https://api.github.com/repos/{repo}/releases?per_page={limit}");
    let releases = parse_releases(&fetch_github_json(&client, &url, None).await?)?;
    let releases: Vec<Value> = releases
        .into_iter()
        .map(|release| {
            json!({
                "version": release.version,
                "prerelease": release.prerelease,
                "published_at": release.published_at,
                "asset_available": release.asset(&asset_name(&release.version, TARGET)).is_some(),
                "current": release.version == CURRENT_VERSION,
                "downgrade": is_downgrade(CURRENT_VERSION, &release.version),
                "notes_url": release.notes_url,
            })
        })
        .collect();
    Ok(json!({
        "current": CURRENT_VERSION,
        "target": TARGET,
        "auto_apply": update.auto_apply,
        "releases": releases,
    }))
}

fn release_limit(args: &Value) -> usize {
    args.get("limit")
        .and_then(Value::as_f64)
        .unwrap_or(20.0)
        .clamp(1.0, 50.0) as usize
}

fn normalize_version(version: &str) -> Result<Option<&str>> {
    if version.is_empty() {
        return Ok(None);
    }
    let normalized = version.strip_prefix('v').unwrap_or(version);
    semver::Version::parse(normalized)
        .map_err(|_| anyhow::anyhow!("invalid version {version:?}"))?;
    Ok(Some(normalized))
}

fn should_stage(current: &str, target: &str, explicit: bool) -> bool {
    if explicit {
        target != current
    } else {
        is_update_available(current, target)
    }
}

fn is_downgrade(current: &str, target: &str) -> bool {
    is_update_available(target, current)
}

async fn cmd_apply(args: Value, state: &Arc<AppState>) -> Result<Value> {
    let version = match args.get("version") {
        None | Some(Value::Null) => None,
        Some(Value::String(version)) => normalize_version(version)?,
        Some(value) => bail!("invalid version {value}"),
    };
    let restart = args
        .get("restart")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let update = state.config().update;
    let repo = effective_repo(&update.repo);
    let client = build_client()?;
    let release = match version {
        Some(version) => fetch_version_release_recorded(&client, &repo, version).await?,
        None => fetch_latest_release_recorded(&client, &repo, include_prereleases(&update)).await?,
    };
    let explicit = version.is_some();
    let downgrade = is_downgrade(CURRENT_VERSION, &release.version);

    // Serialize both the staged-version check and the replace with auto-apply.
    let _guard = apply_lock().lock().await;
    if !should_stage(CURRENT_VERSION, &release.version, explicit) {
        record_check("up to date".to_string());
        let mut response = json!({
            "updated": false,
            "current": CURRENT_VERSION,
            "latest": release.version,
        });
        if explicit {
            response["downgrade"] = json!(downgrade);
            response["auto_apply"] = json!(update.auto_apply);
        }
        return Ok(response);
    }

    if !is_staged_version(&release.version, staged_version().as_deref()) {
        let name = asset_name(&release.version, TARGET);
        let Some(asset) = release.asset(&name) else {
            record_check(format!(
                "v{} available, but no {TARGET} binary on the release",
                release.version
            ));
            bail!(
                "release v{} has no prebuilt binary for {TARGET} (expected asset {name}); \
                 download it manually from {}",
                release.version,
                release.notes_url
            );
        };

        if let Err(error) = stage(&client, &release, asset, false).await {
            record_check(format!("apply failed: {error:#}"));
            return Err(error);
        }
        record_check(if explicit {
            format!("installed v{}", release.version)
        } else {
            format!("updated to v{}", release.version)
        });
        info!(
            from = CURRENT_VERSION,
            to = %release.version,
            "update: staged; takes effect on next daemon start"
        );
    } else {
        record_check(format!("v{} staged; restart pending", release.version));
    }

    // Only a verified staged version may trigger an explicitly requested restart.
    let restart_mode = if restart {
        state.request_restart();
        "scheduled"
    } else {
        "none"
    };
    let mut response = json!({
        "updated": true,
        "from": CURRENT_VERSION,
        "to": release.version,
        "restart": restart_mode,
        "rollback_ready": backup_cell().lock().expect("update: backup lock").is_some(),
    });
    if explicit {
        response["downgrade"] = json!(downgrade);
        response["auto_apply"] = json!(update.auto_apply);
    }
    Ok(response)
}

/// Spawn the periodic background auto-check (and, with `[update]
/// auto_apply`, auto-stage) task. Called once from the daemon after
/// startup. Errors are logged and the loop continues. With auto_restart,
/// an automatically staged update restarts the daemon once it is idle;
/// otherwise it takes effect at the next daemon start.
pub fn spawn_auto_update(state: Arc<AppState>) {
    if crate::runtime::CHANNEL != "stable" || !state.network.permitted() {
        return;
    }
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_CHECK_DELAY).await;
        let mut last_check = None;
        loop {
            // Re-read config each round so `config.set` hot-reloads apply.
            let update = state.config().update;
            if state.network.permitted() && auto_check_due(&update, last_check) {
                if let Err(error) = auto_check_once(&update, &state).await {
                    warn!(%error, "update: background check failed");
                    record_check(format!("auto-check failed: {error:#}"));
                }
                last_check = Some(tokio::time::Instant::now());
            }
            tokio::time::sleep(CONFIG_RECHECK).await;
        }
    });
}

fn auto_check_due(update: &UpdateConfig, last_check: Option<tokio::time::Instant>) -> bool {
    let interval = Duration::from_secs(update.check_interval_hours.max(1).saturating_mul(3600));
    update.auto_check && last_check.is_none_or(|last| last.elapsed() >= interval)
}

/// One background round: check, and stage when allowed. Missing assets and
/// disabled auto-apply are normal outcomes (recorded, not errors).
async fn auto_check_once(update: &UpdateConfig, state: &Arc<AppState>) -> Result<()> {
    let repo = effective_repo(&update.repo);
    let client = build_client()?;
    let release = fetch_latest_release(&client, &repo, include_prereleases(update)).await?;

    // Keep the check and stage atomic with respect to manual apply.
    let _guard = apply_lock().lock().await;
    if !is_update_available(CURRENT_VERSION, &release.version) {
        record_check("up to date".to_string());
        debug!(latest = %release.version, "update: up to date");
        return Ok(());
    }

    if let Some(rejected) =
        swap::rejected(&crate::config::data_dir()?).filter(|r| r.version == release.version)
    {
        record_check(format!(
            "v{} skipped: it failed on this machine ({}); `mistl update apply` tries it again",
            rejected.version, rejected.reason
        ));
        return Ok(());
    }

    if is_staged_version(&release.version, staged_version().as_deref()) {
        record_check(format!("v{} staged; restart pending", release.version));
        if state.config().update.auto_restart {
            spawn_restart_waiter(Arc::clone(state));
        }
        return Ok(());
    }

    let name = asset_name(&release.version, TARGET);
    let Some(asset) = release.asset(&name) else {
        record_check(format!(
            "v{} available, but no {TARGET} binary on the release",
            release.version
        ));
        warn!(
            latest = %release.version,
            target = TARGET,
            notes = %release.notes_url,
            "update: new release has no prebuilt binary for this target; update manually"
        );
        return Ok(());
    };

    if update.auto_apply && !is_default_repo(&repo) {
        record_check(format!(
            "v{} available (auto_apply skipped: custom repo {repo})",
            release.version
        ));
        warn!(
            %repo,
            latest = %release.version,
            "update: refusing to auto-apply from a non-default [update] repo; run `mistl update apply` to install manually"
        );
        return Ok(());
    }

    if !update.auto_apply {
        record_check(format!("v{} available", release.version));
        info!(
            latest = %release.version,
            "update: new version available (auto_apply is off; run `mistl update apply`)"
        );
        return Ok(());
    }

    stage(&client, &release, asset, true).await?;
    record_check(format!("v{} staged; restart pending", release.version));
    info!(
        from = CURRENT_VERSION,
        to = %release.version,
        "update: auto-staged; restart pending"
    );
    if state.config().update.auto_restart {
        spawn_restart_waiter(Arc::clone(state));
    }
    Ok(())
}

/// Something an automatic restart would cut off.
#[derive(Debug, PartialEq, serde::Serialize)]
struct Blocker {
    kind: &'static str,
    detail: String,
}

impl std::fmt::Display for Blocker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.detail)
    }
}

/// What an automatic restart has to wait for; empty means it may go ahead.
/// Not seen here: a `mistl agent` session between its calls to the daemon,
/// peers fetching blocks or sites from this node, and relayed Nostr, DM and
/// escrow traffic, which reconnects or retries by itself.
async fn restart_blockers() -> Vec<Blocker> {
    let mut blockers = Vec::new();
    if crate::stream::is_running().await {
        blockers.push(Blocker {
            kind: "stream",
            detail: "a stream is running".into(),
        });
    }
    let connections = crate::tunnel::active_conns().await;
    if connections > 0 {
        blockers.push(Blocker {
            kind: "tunnel",
            detail: format!("{connections} open connections"),
        });
    }
    blockers.extend(
        crate::daemon::activity::busy(QUIET)
            .into_iter()
            .map(work_blocker),
    );
    blockers.extend(vm_blocker(crate::vm::restart_blocker().await));
    blockers
}

fn work_blocker((kind, running): (&'static str, usize)) -> Blocker {
    Blocker {
        kind,
        detail: match running {
            0 => format!("finished less than {} s ago", QUIET.as_secs()),
            n => format!("{n} running"),
        },
    }
}

/// Restarting powers guests down, so an unknown VM state blocks too.
fn vm_blocker(state: Result<Option<String>>) -> Option<Blocker> {
    let detail = match state {
        Ok(None) => return None,
        Ok(Some(detail)) => detail,
        Err(error) => format!("state unknown: {error:#}"),
    };
    Some(Blocker { kind: "vm", detail })
}

#[derive(Debug, PartialEq)]
enum RestartDecision {
    Disabled,
    Wait(Vec<Blocker>),
    Ready,
}

/// Reconfirm the inputs after securing rollback. Preparing the copy can
/// await file I/O and execute a version check while users start new work.
async fn restart_after_backup(
    backup: impl std::future::Future<Output = Result<()>>,
    blockers: impl std::future::Future<Output = Vec<Blocker>>,
    enabled: impl FnOnce() -> bool,
) -> Result<RestartDecision> {
    backup.await?;
    let blockers = blockers.await;
    Ok(if !enabled() {
        RestartDecision::Disabled
    } else if !blockers.is_empty() {
        RestartDecision::Wait(blockers)
    } else {
        RestartDecision::Ready
    })
}

/// Wait for an idle daemon before restarting into an automatically staged release.
fn spawn_restart_waiter(state: Arc<AppState>) {
    if RESTART_WAITER_RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    tokio::spawn(async move {
        struct WaiterGuard;
        impl Drop for WaiterGuard {
            fn drop(&mut self) {
                RESTART_WAITER_RUNNING.store(false, Ordering::Release);
            }
        }
        let _waiter_guard = WaiterGuard;
        tokio::time::sleep(RESTART_GRACE).await;
        loop {
            // Avoid restarting during another in-progress replacement.
            let guard = apply_lock().lock().await;
            let update = state.config().update;
            if !update.auto_restart || !update.auto_apply {
                break;
            }
            let Some(version) = staged_version() else {
                break;
            };
            let mut blockers = restart_blockers().await;
            if blockers.is_empty() {
                let decision = restart_after_backup(secure_rollback(), restart_blockers(), || {
                    let update = state.config().update;
                    update.auto_restart && update.auto_apply
                })
                .await;
                match decision {
                    Ok(RestartDecision::Disabled) => break,
                    Ok(RestartDecision::Wait(new_blockers)) => blockers = new_blockers,
                    Ok(RestartDecision::Ready) => {
                        info!(from = CURRENT_VERSION, to = %version, "update: restarting into staged version");
                        record_check(format!("restarting into v{version}"));
                        state.request_restart();
                        break;
                    }
                    Err(error) => {
                        // The update was staged by hand without a working copy,
                        // or the copy was damaged. The next check tries again.
                        warn!("update: not restarting into v{version}: {error:#}");
                        record_check(format!(
                            "v{version} staged; not restarted automatically, the running \
                             version could not be secured: {error:#}"
                        ));
                        break;
                    }
                }
            }
            let reasons: Vec<_> = blockers.iter().map(Blocker::to_string).collect();
            let waiting = format!(
                "v{version} staged; restart waits for {}",
                reasons.join("; ")
            );
            if last_check().1.as_ref() != Some(&waiting) {
                info!("update: {waiting}");
            }
            record_check(waiting);
            drop(guard);
            tokio::time::sleep(IDLE_POLL).await;
        }
    });
}

/// One release as returned by the GitHub API (only what we consume).
struct ReleaseInfo {
    /// Version from `tag_name`, leading `v` stripped.
    version: String,
    /// `html_url`: the human release page (notes, manual downloads).
    notes_url: String,
    prerelease: bool,
    published_at: Option<String>,
    assets: Vec<ReleaseAsset>,
}

struct ReleaseAsset {
    name: String,
    download_url: String,
}

impl ReleaseInfo {
    fn asset(&self, name: &str) -> Option<&ReleaseAsset> {
        self.assets.iter().find(|asset| asset.name == name)
    }
}

/// Hosts a release download (including every redirect hop) may touch.
fn is_allowed_download_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "github.com"
        || host == "api.github.com"
        || host == "githubusercontent.com"
        || host.ends_with(".githubusercontent.com")
}

/// Only `https://` URLs on GitHub-owned hosts are ever fetched by the
/// updater, so a tampered release API response cannot point it elsewhere.
fn is_allowed_download_url(url: &str) -> bool {
    match reqwest::Url::parse(url) {
        Ok(url) => {
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.host_str().is_some_and(is_allowed_download_host)
        }
        Err(_) => false,
    }
}

/// Whether `repo` is the built-in default (only that repo may auto-apply).
fn is_default_repo(repo: &str) -> bool {
    repo.trim().eq_ignore_ascii_case(REPO_DEFAULT)
}

/// Upper bound on any single downloaded release asset.
const MAX_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;

/// GitHub requires a `User-Agent' (403s without one); `.no_proxy()`
/// matches the rest of this repo (local proxy env vars must not intercept
/// daemon traffic).
fn build_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!("mistl/{CURRENT_VERSION}"))
        // A stalled transfer would otherwise block every later update.
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                attempt.error("too many redirects")
            } else if is_allowed_download_url(attempt.url().as_str()) {
                attempt.follow()
            } else {
                attempt.error("redirect to a non-GitHub or non-https URL is not allowed")
            }
        }))
        .build()
        .context("update: building HTTP client")
}

async fn fetch_latest_release(
    client: &reqwest::Client,
    repo: &str,
    prerelease: bool,
) -> Result<ReleaseInfo> {
    // `releases/latest` never returns prereleases or drafts; opting into
    // prereleases means "newest release of any kind" via the list endpoint.
    let url = if prerelease {
        format!("https://api.github.com/repos/{repo}/releases?per_page=10")
    } else {
        format!("https://api.github.com/repos/{repo}/releases/latest")
    };
    let value = fetch_github_json(client, &url, None).await?;
    if prerelease {
        parse_releases(&value)?
            .into_iter()
            .next()
            .with_context(|| format!("update: {repo} has no releases"))
    } else {
        parse_release(&value)
    }
}

async fn fetch_github_json(
    client: &reqwest::Client,
    url: &str,
    not_found: Option<&str>,
) -> Result<Value> {
    let response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .with_context(|| format!("update: GET {url}"))?;
    if !response.status().is_success() {
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            if let Some(message) = not_found {
                bail!("{message}");
            }
        }
        let body: String = response
            .text()
            .await
            .unwrap_or_default()
            .chars()
            .take(300)
            .collect();
        bail!("update: GitHub API returned {status} for {url}: {body}");
    }
    response
        .json()
        .await
        .with_context(|| format!("update: parsing GitHub API response from {url}"))
}

async fn fetch_version_release_recorded(
    client: &reqwest::Client,
    repo: &str,
    version: &str,
) -> Result<ReleaseInfo> {
    let url = format!("https://api.github.com/repos/{repo}/releases/tags/v{version}");
    let not_found = format!("release v{version} not found in {repo}");
    let result = fetch_github_json(client, &url, Some(&not_found))
        .await
        .and_then(|value| parse_release(&value));
    if let Err(error) = &result {
        record_check(format!("check failed: {error:#}"));
    }
    result
}

fn parse_releases(value: &Value) -> Result<Vec<ReleaseInfo>> {
    value
        .as_array()
        .context("update: releases JSON is not a list")?
        .iter()
        .filter(|release| release.get("draft").and_then(Value::as_bool) != Some(true))
        .map(parse_release)
        .collect()
}

fn parse_release(release: &Value) -> Result<ReleaseInfo> {
    let tag = release
        .get("tag_name")
        .and_then(Value::as_str)
        .context("update: release JSON has no tag_name")?;
    let assets = release
        .get("assets")
        .and_then(Value::as_array)
        .map(|assets| {
            assets
                .iter()
                .filter_map(|asset| {
                    Some(ReleaseAsset {
                        name: asset.get("name")?.as_str()?.to_string(),
                        download_url: asset.get("browser_download_url")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(ReleaseInfo {
        version: tag.strip_prefix('v').unwrap_or(tag).to_string(),
        prerelease: release
            .get("prerelease")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        published_at: release
            .get("published_at")
            .and_then(Value::as_str)
            .map(str::to_string),
        notes_url: release
            .get("html_url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        assets,
    })
}

/// [`fetch_latest_release`], recording a failure into the last-check slot
/// so `update.status` can show why the last check errored.
async fn fetch_latest_release_recorded(
    client: &reqwest::Client,
    repo: &str,
    prerelease: bool,
) -> Result<ReleaseInfo> {
    match fetch_latest_release(client, repo, prerelease).await {
        Ok(release) => Ok(release),
        Err(error) => {
            record_check(format!("check failed: {error:#}"));
            Err(error)
        }
    }
}

/// Download a release asset. GitHub redirects `browser_download_url` to a
/// signed URL; reqwest follows redirects by default.
async fn download(client: &reqwest::Client, url: &str, max_bytes: u64) -> Result<Vec<u8>> {
    if !is_allowed_download_url(url) {
        bail!("update: refusing to download from {url} (only https on GitHub hosts is allowed)");
    }
    let mut response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("update: GET {url}"))?;
    if !response.status().is_success() {
        bail!("update: download returned {} for {url}", response.status());
    }
    if response.content_length().is_some_and(|len| len > max_bytes) {
        bail!("update: {url} is larger than {max_bytes} bytes; refusing");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("update: reading {url}"))?
    {
        if body.len() as u64 + chunk.len() as u64 > max_bytes {
            bail!("update: {url} exceeded {max_bytes} bytes; refusing");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Check the detached minisign signature over `SHA256SUMS.txt`.
///
/// With a pinned key a missing or invalid signature is a hard error (no
/// fallback). Without one (dev builds) only the checksums are checked, as
/// before, with a warning. Only prehashed ("ED", the minisign default)
/// signatures are accepted; the trusted comment signature is verified too.
fn verify_sums_signature(pubkey: Option<&str>, sums: &[u8], sig: Option<&[u8]>) -> Result<()> {
    let Some(pubkey) = pubkey else {
        warn!(
            "update: this build has no release public key (MISTL_RELEASE_PUBKEY); \
             SHA256SUMS.txt is NOT authenticated"
        );
        return Ok(());
    };
    // Accept either the bare base64 line or a whole `minisign.pub` file.
    let key_line = pubkey
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty() && !line.starts_with("untrusted comment:"))
        .context("update: embedded release public key is empty")?;
    let key = minisign_verify::PublicKey::from_base64(key_line).map_err(|error| {
        anyhow::anyhow!("update: embedded release public key is invalid: {error}")
    })?;
    let sig = sig.with_context(|| {
        format!("update: release has no {SUMS_SIG_ASSET}; refusing an unsigned release")
    })?;
    let sig = std::str::from_utf8(sig).context("update: signature is not UTF-8")?;
    let sig = minisign_verify::Signature::decode(sig)
        .map_err(|error| anyhow::anyhow!("update: malformed {SUMS_SIG_ASSET}: {error}"))?;
    key.verify(sums, &sig, false).map_err(|error| {
        anyhow::anyhow!("update: SHA256SUMS.txt signature check failed: {error}; refusing")
    })?;
    debug!(
        trusted_comment = sig.trusted_comment(),
        "update: checksums signature verified"
    );
    Ok(())
}

/// Download + verify + self-replace. The SHA-256 is checked against the
/// release's `SHA256SUMS.txt` BEFORE anything touches the on-disk exe; an
/// unverifiable binary is never installed. The caller holds `apply_lock`.
/// An `automatic` update also needs a working copy of the running version to
/// return to; a manual one may go ahead without, and then says so.
async fn stage(
    client: &reqwest::Client,
    release: &ReleaseInfo,
    asset: &ReleaseAsset,
    automatic: bool,
) -> Result<()> {
    let sums_asset = release
        .assets
        .iter()
        .find(|asset| asset.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
        .with_context(|| {
            format!(
                "release v{} has no SHA256SUMS.txt; refusing to install an unverifiable binary \
                 (see {})",
                release.version, release.notes_url
            )
        })?;
    let sums = download(client, &sums_asset.download_url, MAX_DOWNLOAD_BYTES).await?;
    // Authenticate SHA256SUMS.txt BEFORE trusting any checksum in it.
    let sig = match release.asset(SUMS_SIG_ASSET) {
        Some(sig_asset) => {
            match download(client, &sig_asset.download_url, MAX_SIG_BYTES).await {
                Ok(bytes) => Some(bytes),
                // A failed signature download is fatal only when a key is pinned.
                Err(error) if release_pubkey().is_some() => return Err(error),
                Err(error) => {
                    warn!("update: could not download {SUMS_SIG_ASSET}: {error:#}");
                    None
                }
            }
        }
        None => None,
    };
    verify_sums_signature(release_pubkey(), &sums, sig.as_deref())?;
    let expected = parse_sha256sums(&String::from_utf8_lossy(&sums), &asset.name)
        .with_context(|| format!("update: SHA256SUMS.txt has no entry for {}", asset.name))?;

    // Before the large download, which would be wasted without it.
    let ready = secure_rollback().await;
    let unprotected = ready.is_err();
    rollback_or(automatic, ready)?;

    let binary = fetch_binary(release, asset, &sums, &expected, |asset| {
        info!(asset = %asset.name, url = %asset.download_url, "update: downloading");
        download(client, &asset.download_url, MAX_DOWNLOAD_BYTES)
    })
    .await?;

    let version = release.version.clone();
    let exe = tokio::task::spawn_blocking(move || {
        let data_dir = crate::config::data_dir()?;
        let exe = crate::runtime::current_exe().context("update: resolving current executable")?;
        // Replace a symlink's target, not the link (matches `self_replace`).
        #[cfg(unix)]
        let exe = exe.canonicalize().unwrap_or(exe);
        let result = state_format::settle(&data_dir)
            .context("update: recording the state format")
            .and_then(|format| swap::install(&binary, &version, format, &exe));
        match &result {
            Ok(_) => swap::clear_rejected(&data_dir),
            Err(error) if error.is::<swap::BadCandidate>() => {
                swap::set_rejected(&data_dir, &version, &format!("{error:#}"));
            }
            Err(_) => {}
        }
        result.map(|()| exe)
    })
    .await
    .context("update: replace task panicked")??;
    if unprotected {
        *backup_cell().lock().expect("update: backup lock") = None;
    }
    *exe_cell().lock().expect("update: exe lock") = Some(exe);
    *staged_version_cell()
        .lock()
        .expect("update: staged-version lock poisoned") = Some(release.version.clone());
    Ok(())
}

/// The release binary, checked against `expected` (its entry in the already
/// authenticated `sums`). Tries the smaller archive first; whatever is wrong
/// with that, the raw binary is still checked on its own.
async fn fetch_binary<'a, F>(
    release: &'a ReleaseInfo,
    asset: &'a ReleaseAsset,
    sums: &[u8],
    expected: &str,
    get: impl Fn(&'a ReleaseAsset) -> F,
) -> Result<Vec<u8>>
where
    F: Future<Output = Result<Vec<u8>>>,
{
    let name = archive::name(&release.version, TARGET);
    let packed_sum = parse_sha256sums(&String::from_utf8_lossy(sums), &name);
    if let (Some(packed), Some(packed_sum)) = (release.asset(&name), packed_sum) {
        let unpacked = async {
            let bytes = get(packed).await?;
            check_sha256(&name, &bytes, &packed_sum)?;
            let binary = tokio::task::spawn_blocking(move || {
                archive::extract(&bytes, TARGET, MAX_DOWNLOAD_BYTES)
            })
            .await??;
            check_sha256(&asset.name, &binary, expected)?;
            Ok::<_, anyhow::Error>(binary)
        };
        match unpacked.await {
            Ok(binary) => return Ok(binary),
            Err(error) => warn!("update: {name} unusable, using the raw binary: {error:#}"),
        }
    }
    let binary = get(asset).await?;
    check_sha256(&asset.name, &binary, expected)?;
    Ok(binary)
}

fn check_sha256(name: &str, bytes: &[u8], expected: &str) -> Result<()> {
    let actual = sha256_hex(bytes);
    if actual != expected {
        bail!(
            "update: sha256 mismatch for {name} (expected {expected}, got {actual}); refusing to \
             install"
        );
    }
    info!(sha256 = %actual, bytes = bytes.len(), "update: verified {name}");
    Ok(())
}

/// Make sure, by running it, that a copy of this version can supervise a
/// restart and be restored. Remembers it for [`relaunch`].
async fn secure_rollback() -> Result<()> {
    let existing = backup_cell().lock().expect("update: backup lock").clone();
    let backup = tokio::task::spawn_blocking(move || {
        swap::ensure_backup(
            existing.as_deref(),
            &crate::runtime::running_image()?,
            CURRENT_VERSION,
            &crate::config::data_dir()?,
        )
    })
    .await
    .context("update: backup task panicked")?;
    // On failure the earlier path stays known: `relaunch` checks it again and
    // then keeps this version instead of starting the staged one unwatched.
    *backup_cell().lock().expect("update: backup lock") = Some(backup?);
    Ok(())
}

/// Whether to go on given the result of [`secure_rollback`]. Only a manual
/// update may, and only past a copy that does not run: one that cannot even be
/// written (no space) stops both.
fn rollback_or(automatic: bool, ready: Result<()>) -> Result<()> {
    match ready {
        Err(error) if !automatic && error.is::<swap::NoRollback>() => {
            warn!("update: no automatic rollback for this update: {error:#}");
            Ok(())
        }
        ready => ready.context("update postponed: the running version could not be secured"),
    }
}

/// Copy of this process's version that was seen to run, see
/// [`secure_rollback`].
fn backup_cell() -> &'static Mutex<Option<PathBuf>> {
    static CELL: Mutex<Option<PathBuf>> = Mutex::new(None);
    &CELL
}

/// The executable the staged update replaced.
fn exe_cell() -> &'static Mutex<Option<PathBuf>> {
    static CELL: Mutex<Option<PathBuf>> = Mutex::new(None);
    &CELL
}

/// At the end of a daemon that was asked to restart: hand over to the update
/// supervisor when an update is staged. False means "relaunch normally", with
/// this version put back first if its copy turns out not to work any more.
pub(crate) fn relaunch(host: Option<&str>, log: impl FnOnce() -> Result<std::fs::File>) -> bool {
    let backup = backup_cell().lock().expect("update: backup lock").clone();
    let exe = exe_cell().lock().expect("update: exe lock").clone();
    let (Some(version), Some(backup), Some(exe)) = (staged_version(), backup, exe) else {
        return false;
    };
    let watching = swap::verify_backup(&backup, CURRENT_VERSION)
        .and_then(|()| log())
        .and_then(|log| swap::spawn_watch(&backup, &exe, &version, host, log));
    let Err(error) = watching else {
        info!(%version, "update: starting the new version under supervision");
        return true;
    };
    // Nothing would bring this version back, so stay on it.
    warn!("update: v{version} not started, it cannot be supervised: {error:#}");
    let image = if cfg!(target_os = "linux") {
        crate::runtime::running_image().unwrap_or(backup)
    } else {
        backup
    };
    match swap::restore(&image, &exe, CURRENT_VERSION) {
        Ok(()) => info!("update: v{CURRENT_VERSION} is back in place"),
        Err(error) => warn!("update: starting v{version} without rollback: {error:#}"),
    }
    false
}

/// `[update] repo`, falling back to [`REPO_DEFAULT`] when empty.
fn effective_repo(configured: &str) -> String {
    let repo = configured.trim();
    if repo.is_empty() {
        REPO_DEFAULT.to_string()
    } else {
        repo.to_string()
    }
}

/// Release asset filename for `version` on `target`:
/// `mistl-v{version}-{target}`, plus `.exe` for Windows targets.
fn asset_name(version: &str, target: &str) -> String {
    let ext = if target.contains("windows") {
        ".exe"
    } else {
        ""
    };
    format!("mistl-v{version}-{target}{ext}")
}

/// Whether "latest" may be a prerelease: opted in via `[update] prerelease`,
/// or this build is itself a prerelease (e.g. `0.3.0-beta.13`). Without the
/// second rule a beta install compares against `releases/latest`, which is
/// the last full release and therefore always older, so it never updates.
fn include_prereleases(update: &UpdateConfig) -> bool {
    update.prerelease || is_prerelease_version(CURRENT_VERSION)
}

fn is_prerelease_version(version: &str) -> bool {
    semver::Version::parse(version).is_ok_and(|version| !version.pre.is_empty())
}

/// `latest > current` by semver. Unparseable versions (odd tags, dev
/// builds) are logged and treated as "no update" rather than failing.
fn is_update_available(current: &str, latest: &str) -> bool {
    let parsed_current = match semver::Version::parse(current) {
        Ok(version) => version,
        Err(error) => {
            warn!(%error, current, "update: current version is not semver; skipping compare");
            return false;
        }
    };
    let parsed_latest = match semver::Version::parse(latest) {
        Ok(version) => version,
        Err(error) => {
            warn!(%error, latest, "update: latest release tag is not semver; skipping compare");
            return false;
        }
    };
    parsed_latest > parsed_current
}

/// Find the SHA-256 for `filename` in `sha256sum`-format text: one
/// `<hex><whitespace><filename>` per line (coreutils writes two spaces, or
/// ` *` in binary mode). Returns the lowercased hex.
fn parse_sha256sums(sums: &str, filename: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, name) = line.trim().split_once(char::is_whitespace)?;
        let name = name.trim().trim_start_matches('*');
        (name == filename && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn apply_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Held while the root key is being protected. Earlier releases cannot read a
/// protected key, so none may be about to start: no update in progress or
/// waiting for a restart, and none that may still be undone.
pub(crate) fn hold_for_key_protection(
    uptime: Duration,
) -> Result<tokio::sync::MutexGuard<'static, ()>> {
    let guard = apply_lock()
        .try_lock()
        .map_err(|_| anyhow::anyhow!("an update is in progress; protect the key after it"))?;
    refuse_during_update(
        staged_version().as_deref(),
        swap::watch_left(&crate::config::data_dir()?, uptime),
    )?;
    Ok(guard)
}

fn refuse_during_update(staged: Option<&str>, watch_left: Option<Duration>) -> Result<()> {
    if let Some(version) = staged {
        bail!(
            "v{version} is installed and waits for a restart; run `mistl daemon restart` before \
             protecting the key"
        );
    }
    if let Some(left) = watch_left {
        bail!(
            "mistl started a moment ago and may still go back to the version before the last \
             update, which might not read a protected key; try again in {} s",
            left.as_secs() + 1
        );
    }
    Ok(())
}

/// The last successfully staged version, reset when the daemon restarts.
fn staged_version_cell() -> &'static Mutex<Option<String>> {
    static CELL: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(None))
}

fn staged_version() -> Option<String> {
    staged_version_cell()
        .lock()
        .expect("update: staged-version lock poisoned")
        .clone()
}

fn is_staged_version(latest: &str, staged: Option<&str>) -> bool {
    staged == Some(latest)
}

/// `(when_rfc3339, short_result)` of the most recent check or apply
/// attempt, reported by `update.status`. In-memory only; resets on daemon
/// restart.
fn last_check_cell() -> &'static Mutex<Option<(String, String)>> {
    static CELL: OnceLock<Mutex<Option<(String, String)>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(None))
}

fn record_check(result: impl Into<String>) {
    *last_check_cell()
        .lock()
        .expect("update: last-check lock poisoned") =
        Some((chrono::Utc::now().to_rfc3339(), result.into()));
}

fn last_check() -> (Option<String>, Option<String>) {
    match last_check_cell()
        .lock()
        .expect("update: last-check lock poisoned")
        .clone()
    {
        Some((at, result)) => (Some(at), Some(result)),
        None => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_version_is_normalized_and_validated() {
        assert_eq!(normalize_version("").unwrap(), None);
        for version in ["1.2.3", "1.2.3-beta.1", "1.2.3+build.7"] {
            assert_eq!(normalize_version(version).unwrap(), Some(version));
            let prefixed = format!("v{version}");
            assert_eq!(normalize_version(&prefixed).unwrap(), Some(version));
        }
        for version in [
            "v",
            "vv1.2.3",
            "1.2",
            "nightly",
            " 1.2.3",
            "1.2.3/asset",
            "1.2.3?x",
            "1.2.3#x",
        ] {
            assert_eq!(
                normalize_version(version).unwrap_err().to_string(),
                format!("invalid version {version:?}")
            );
        }
    }

    #[test]
    fn explicit_install_allows_downgrades_and_prereleases_but_skips_current() {
        for target in ["1.9.0", "2.0.0-beta.1", "2.1.0-beta.1", "2.1.0"] {
            assert!(should_stage("2.0.0", target, true));
        }
        assert!(!should_stage("2.0.0", "2.0.0", true));
        assert!(!should_stage("2.0.0", "1.9.0", false));
        assert!(!should_stage("2.0.0", "2.0.0-beta.1", false));
        assert!(should_stage("2.0.0", "2.1.0", false));
        // Explicit installs use exact strings, including build metadata.
        assert!(should_stage("2.0.0+local", "2.0.0", true));
        assert!(is_downgrade("2.0.0", "1.9.0"));
        assert!(is_downgrade("2.0.0", "2.0.0-beta.1"));
        assert!(!is_downgrade("2.0.0", "2.0.0"));
        assert!(!is_downgrade("2.0.0", "2.1.0-beta.1"));
        assert!(!is_downgrade("unknown", "1.0.0"));
    }

    #[test]
    fn release_list_skips_drafts_and_preserves_metadata_and_order() {
        let releases = parse_releases(&json!([
            {"draft": true},
            {"tag_name": "v2.0.0-beta.1", "prerelease": true,
             "published_at": "2026-11-01T00:00:00Z",
             "assets": [{"name": asset_name("2.0.0-beta.1", TARGET),
                         "browser_download_url": "https://github.com/example/binary"}]},
            {"tag_name": "v1.9.0", "prerelease": false, "published_at": null},
            {"tag_name": "v1.8.0"}
        ]))
        .unwrap();
        assert_eq!(releases.len(), 3);
        assert_eq!(releases[0].version, "2.0.0-beta.1");
        assert!(releases[0].prerelease);
        assert_eq!(
            releases[0].published_at.as_deref(),
            Some("2026-11-01T00:00:00Z")
        );
        assert!(
            releases[0]
                .asset(&asset_name("2.0.0-beta.1", TARGET))
                .is_some()
        );
        assert_eq!(releases[1].version, "1.9.0");
        assert!(!releases[1].prerelease);
        assert!(releases[1].published_at.is_none());
        assert!(releases[1].assets.is_empty());
        assert_eq!(releases[2].version, "1.8.0");
        assert!(!releases[2].prerelease);
        assert!(releases[2].published_at.is_none());
        assert!(parse_releases(&json!([])).unwrap().is_empty());
        assert!(parse_releases(&json!({})).is_err());
        assert!(parse_releases(&json!([{}])).is_err());
    }

    #[test]
    fn release_list_limit_defaults_and_clamps() {
        assert_eq!(release_limit(&json!({})), 20);
        assert_eq!(release_limit(&json!({"limit": null})), 20);
        for (input, expected) in [(-10, 1), (0, 1), (1, 1), (20, 20), (50, 50), (100, 50)] {
            assert_eq!(release_limit(&json!({"limit": input})), expected);
        }
        assert_eq!(release_limit(&json!({"limit": u64::MAX})), 50);
    }

    #[tokio::test(start_paused = true)]
    async fn auto_check_observes_live_switch_and_shorter_interval() {
        let mut update = UpdateConfig::default();
        update.auto_check = false;
        assert!(!auto_check_due(&update, None));
        update.auto_check = true;
        assert!(auto_check_due(&update, None));
        let last = Some(tokio::time::Instant::now());
        update.check_interval_hours = 24;
        tokio::time::advance(Duration::from_secs(3600)).await;
        assert!(!auto_check_due(&update, last));
        update.check_interval_hours = 1;
        assert!(auto_check_due(&update, last));
        update.auto_check = false;
        assert!(!auto_check_due(&update, last));
        update.auto_check = true;
        assert!(auto_check_due(&update, last));
    }

    #[test]
    fn prerelease_builds_follow_the_prerelease_track() {
        assert!(is_prerelease_version("0.3.0-beta.13"));
        assert!(is_prerelease_version("0.3.0-beta.13+local"));
        assert!(!is_prerelease_version("0.2.0"));
        assert!(!is_prerelease_version("0.2.0+local"));
        assert!(!is_prerelease_version("not-a-version"));
    }

    #[test]
    fn the_key_is_not_protected_while_an_update_is_pending_or_watched() {
        let refused = |staged, left| refuse_during_update(staged, left).unwrap_err().to_string();
        assert!(refused(Some("1.2.3"), None).contains("v1.2.3 is installed"));
        assert!(refused(None, Some(Duration::from_secs(9))).contains("try again in 10 s"));
        refuse_during_update(None, None).unwrap();
        // While one is being installed, however long the daemon has been up.
        let _update = apply_lock().blocking_lock();
        let error = hold_for_key_protection(Duration::from_secs(3600)).unwrap_err();
        assert!(error.to_string().contains("an update is in progress"));
    }

    #[test]
    fn staged_version_matches_only_the_same_release() {
        assert!(!is_staged_version("1.2.3", None));
        assert!(!is_staged_version("1.2.3", Some("1.2.2")));
        assert!(!is_staged_version("1.2.3", Some("1.2.3-rc.1")));
        assert!(is_staged_version("1.2.3", Some("1.2.3")));
    }

    // Vector from minisign-verify's own tests: prehashed ("ED") signature over
    // the bytes `test`.
    const TEST_KEY: &str = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
    const TEST_SIG: &str = "untrusted comment: signature from minisign secret key
RUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=
trusted comment: timestamp:1556193335\tfile:test
y/rUw2y8/hOUYjZU71eHp/Wo1KZ40fGy2VJEDl34XMJM+TX48Ss/17u3IvIfbVR1FkZZSNCisQbuQY+bHwhEBg==";

    #[test]
    fn valid_signature_is_accepted() {
        verify_sums_signature(Some(TEST_KEY), b"test", Some(TEST_SIG.as_bytes())).unwrap();
        // A whole minisign.pub file is accepted as the pinned key too.
        let pub_file =
            format!("untrusted comment: minisign public key E7620F1842B4E81F\n{TEST_KEY}\n");
        verify_sums_signature(Some(&pub_file), b"test", Some(TEST_SIG.as_bytes())).unwrap();
    }

    #[test]
    fn tampered_sums_are_rejected() {
        let err =
            verify_sums_signature(Some(TEST_KEY), b"tesT", Some(TEST_SIG.as_bytes())).unwrap_err();
        assert!(
            format!("{err:#}").contains("signature check failed"),
            "{err:#}"
        );
    }

    #[test]
    fn tampered_trusted_comment_is_rejected() {
        let sig = TEST_SIG.replace("file:test", "file:evil");
        assert!(verify_sums_signature(Some(TEST_KEY), b"test", Some(sig.as_bytes())).is_err());
    }

    #[test]
    fn wrong_key_is_rejected() {
        // Same layout as a minisign key ("Ed" + key id + pubkey) but a
        // different key, so the key id no longer matches.
        use base64::Engine;
        use ed25519_dalek::SigningKey;
        let other = SigningKey::from_bytes(&[7u8; 32]).verifying_key();
        let mut raw = b"Ed".to_vec();
        raw.extend_from_slice(&[1u8; 8]);
        raw.extend_from_slice(other.as_bytes());
        let other_key = base64::engine::general_purpose::STANDARD.encode(raw);
        assert!(
            verify_sums_signature(Some(&other_key), b"test", Some(TEST_SIG.as_bytes())).is_err()
        );
    }

    /// Dummy release signer: every byte of the seed and key id is `fill`, so
    /// nothing here is a real key. Returns the public key line and the minisig
    /// text (prehashed "ED" layout) for `sums`.
    fn dummy_sign(fill: u8, sums: &str) -> (String, String) {
        use base64::Engine;
        use blake2::Blake2b512;
        use ed25519_dalek::{Signer, SigningKey};
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let signer = SigningKey::from_bytes(&[fill; 32]);
        let key_id = [fill; 8];
        let comment = "dummy";

        let public = [&b"Ed"[..], &key_id, signer.verifying_key().as_bytes()].concat();
        let signature = signer.sign(&Blake2b512::digest(sums)).to_bytes();
        let global = signer.sign(&[&signature[..], comment.as_bytes()].concat());
        let minisig = format!(
            "untrusted comment: dummy\n{}\ntrusted comment: {comment}\n{}\n",
            encode(&[&b"ED"[..], &key_id, &signature].concat()),
            encode(&global.to_bytes()),
        );
        (encode(&public), minisig)
    }

    /// See "Rotation" in docs/release-signing.md.
    #[test]
    fn key_rotation_needs_the_transitional_release() {
        let transitional = format!("{}  mistl-transitional\n", sha256_hex(b"transitional"));
        let later = format!("{}  mistl-later\n", sha256_hex(b"later"));
        // Signed with the old key, then with the new one.
        let (old_public, transitional_sig) = dummy_sign(1, &transitional);
        let (new_public, later_sig) = dummy_sign(2, &later);
        let verify = |public: &str, sums: &str, sig: &str| {
            verify_sums_signature(Some(public), sums.as_bytes(), Some(sig.as_bytes()))
        };
        // Old install -> transitional release -> later release.
        verify(&old_public, &transitional, &transitional_sig).unwrap();
        verify(&new_public, &later, &later_sig).unwrap();
        // Old install -> later release directly: refused.
        let err = verify(&old_public, &later, &later_sig).unwrap_err();
        assert!(
            format!("{err:#}").contains("signature check failed"),
            "{err:#}"
        );
    }

    #[test]
    fn missing_signature_with_pinned_key_is_an_error() {
        let err = verify_sums_signature(Some(TEST_KEY), b"test", None).unwrap_err();
        assert!(format!("{err:#}").contains("unsigned"), "{err:#}");
    }

    #[test]
    fn malformed_signature_or_key_is_an_error() {
        assert!(verify_sums_signature(Some(TEST_KEY), b"test", Some(b"garbage")).is_err());
        assert!(
            verify_sums_signature(Some("not-a-key"), b"test", Some(TEST_SIG.as_bytes())).is_err()
        );
        assert!(verify_sums_signature(Some("  "), b"test", Some(TEST_SIG.as_bytes())).is_err());
    }

    #[test]
    fn no_pinned_key_keeps_unsigned_behaviour() {
        verify_sums_signature(None, b"anything", None).unwrap();
        verify_sums_signature(None, b"anything", Some(b"junk")).unwrap();
    }

    #[test]
    fn asset_names_add_exe_only_for_windows_targets() {
        assert_eq!(
            asset_name("0.2.0", "x86_64-pc-windows-msvc"),
            "mistl-v0.2.0-x86_64-pc-windows-msvc.exe"
        );
        assert_eq!(
            asset_name("0.2.0", "x86_64-unknown-linux-gnu"),
            "mistl-v0.2.0-x86_64-unknown-linux-gnu"
        );
        assert_eq!(
            asset_name("1.0.0-rc.1", "aarch64-apple-darwin"),
            "mistl-v1.0.0-rc.1-aarch64-apple-darwin"
        );
    }

    #[test]
    fn sha256sums_parsing_handles_coreutils_variants() {
        let sums = format!(
            "{}  mistl-v0.2.0-x86_64-pc-windows-msvc.exe\n{}  other-file\n",
            "a".repeat(64),
            "b".repeat(64)
        );
        assert_eq!(
            parse_sha256sums(&sums, "mistl-v0.2.0-x86_64-pc-windows-msvc.exe"),
            Some("a".repeat(64))
        );
        assert_eq!(parse_sha256sums(&sums, "other-file"), Some("b".repeat(64)));
        assert_eq!(parse_sha256sums(&sums, "missing"), None);

        // Binary-mode `*` marker, CRLF line endings, uppercase hex.
        let sums = format!("{} *mistl.exe\r\n", "A".repeat(64));
        assert_eq!(parse_sha256sums(&sums, "mistl.exe"), Some("a".repeat(64)));

        // Tab separator.
        let sums = format!("{}\tmistl\n", "c".repeat(64));
        assert_eq!(parse_sha256sums(&sums, "mistl"), Some("c".repeat(64)));
    }

    #[test]
    fn sha256sums_rejects_malformed_lines() {
        assert_eq!(parse_sha256sums("not-a-sums-file", "x"), None);
        assert_eq!(parse_sha256sums("", "x"), None);
        // Short hash.
        assert_eq!(parse_sha256sums("deadbeef  x", "x"), None);
        // Non-hex hash of the right length.
        let sums = format!("{}  x", "z".repeat(64));
        assert_eq!(parse_sha256sums(&sums, "x"), None);
    }

    #[test]
    fn semver_compare_drives_update_available() {
        assert!(is_update_available("0.1.0", "0.2.0"));
        assert!(is_update_available("0.1.0", "0.1.1"));
        assert!(!is_update_available("0.2.0", "0.2.0"));
        assert!(!is_update_available("0.3.0", "0.2.9"));
        // Prereleases order below their release per semver.
        assert!(is_update_available("0.1.0", "0.2.0-rc.1"));
        assert!(!is_update_available("0.2.0", "0.2.0-rc.1"));
        // `just install` stamps `<tag>+local`: kept over that same release,
        // replaced by the next one.
        assert!(!is_update_available("0.2.0+local", "0.2.0"));
        assert!(is_update_available("0.2.0+local", "0.2.1"));
        // Unparseable on either side = no update, not an error.
        assert!(!is_update_available("not-a-version", "0.2.0"));
        assert!(!is_update_available("0.1.0", "nightly"));
    }

    #[test]
    fn release_json_parses_tag_notes_and_assets() {
        let value = serde_json::json!({
            "tag_name": "v0.2.0",
            "html_url": "https://github.com/tik-choco/mistl/releases/tag/v0.2.0",
            "assets": [
                { "name": "mistl-v0.2.0-x86_64-pc-windows-msvc.exe",
                  "browser_download_url": "https://example.com/mistl.exe" },
                { "name": "SHA256SUMS.txt",
                  "browser_download_url": "https://example.com/sums" },
                { "name": 42 }
            ]
        });
        let release = parse_release(&value).unwrap();
        assert_eq!(release.version, "0.2.0");
        assert_eq!(
            release.notes_url,
            "https://github.com/tik-choco/mistl/releases/tag/v0.2.0"
        );
        // The malformed third asset is skipped, not fatal.
        assert_eq!(release.assets.len(), 2);
        assert!(release.asset("SHA256SUMS.txt").is_some());
        assert!(release.asset("missing").is_none());

        // No tag_name is an error; a tag without the leading `v` is fine.
        assert!(parse_release(&serde_json::json!({ "html_url": "x" })).is_err());
        let release = parse_release(&serde_json::json!({ "tag_name": "0.3.0" })).unwrap();
        assert_eq!(release.version, "0.3.0");
        assert!(release.assets.is_empty());
        assert_eq!(release.notes_url, "");
    }

    #[test]
    fn download_urls_are_limited_to_https_github_hosts() {
        for ok in [
            "https://github.com/tik-choco/mistl/releases/download/v1/x.exe",
            "https://objects.githubusercontent.com/a/b?sig=1",
            "https://release-assets.githubusercontent.com/x",
            "https://api.github.com/repos/a/b",
        ] {
            assert!(is_allowed_download_url(ok), "{ok}");
        }
        for bad in [
            "http://github.com/x",
            "https://evil.example/x",
            "https://github.com.evil.example/x",
            "https://evilgithubusercontent.com/x",
            "https://user@github.com/x",
            "file:///etc/passwd",
            "not a url",
        ] {
            assert!(!is_allowed_download_url(bad), "{bad}");
        }
    }

    #[test]
    fn only_the_default_repo_counts_as_default() {
        assert!(is_default_repo(REPO_DEFAULT));
        assert!(!is_default_repo("me/fork"));
    }

    /// Serves `assets` and records what was requested.
    async fn fetch(
        assets: &[(String, Vec<u8>)],
        sums: &str,
        expected: &str,
    ) -> (Result<Vec<u8>>, Vec<String>) {
        let release = ReleaseInfo {
            version: "2.0.0".into(),
            notes_url: String::new(),
            prerelease: false,
            published_at: None,
            assets: assets
                .iter()
                .map(|(name, _)| ReleaseAsset {
                    name: name.clone(),
                    download_url: String::new(),
                })
                .collect(),
        };
        let asked = Mutex::new(Vec::new());
        let raw = release.asset(&asset_name("2.0.0", TARGET)).unwrap();
        let result = fetch_binary(&release, raw, sums.as_bytes(), expected, |asset| {
            asked.lock().unwrap().push(asset.name.clone());
            let found = assets.iter().find(|(name, _)| *name == asset.name);
            let body = found.map(|(_, body)| body.clone()).unwrap();
            // An empty body stands for a transfer that broke off.
            async move {
                anyhow::ensure!(!body.is_empty(), "connection closed");
                Ok(body)
            }
        })
        .await;
        (result, asked.into_inner().unwrap())
    }

    #[tokio::test]
    async fn the_archive_is_used_only_when_its_content_matches_the_raw_checksum() {
        let raw = asset_name("2.0.0", TARGET);
        let packed = archive::name("2.0.0", TARGET);
        let inner = if cfg!(windows) { "mistl.exe" } else { "mistl" };
        let good = b"dummy release binary".to_vec();
        let pack = |data: &[u8]| archive::tests::pack(TARGET, inner, data);
        let expected = sha256_hex(&good);
        let line = |name: &str, data: &[u8]| format!("{}  {name}\n", sha256_hex(data));

        let archive = pack(&good);
        let sums = line(&raw, &good) + &line(&packed, &archive);
        let assets = [
            (raw.clone(), good.clone()),
            (packed.clone(), archive.clone()),
        ];
        let (result, asked) = fetch(&assets, &sums, &expected).await;
        assert_eq!(result.unwrap(), good);
        assert_eq!(asked, [packed.clone()]);

        // A signed archive holding something else, an altered archive, a
        // broken-off transfer, or no checksum for it: the raw binary decides.
        let evil = pack(b"something else");
        let evil_sums = line(&raw, &good) + &line(&packed, &evil);
        for (body, sums) in [
            (evil.clone(), &evil_sums),
            (evil, &sums),
            (Vec::new(), &sums),
        ] {
            let assets = [(raw.clone(), good.clone()), (packed.clone(), body)];
            let (result, asked) = fetch(&assets, sums, &expected).await;
            assert_eq!(result.unwrap(), good);
            assert_eq!(asked, [packed.clone(), raw.clone()]);
        }
        let (result, asked) = fetch(&assets, &line(&raw, &good), &expected).await;
        assert_eq!(result.unwrap(), good);
        assert_eq!(asked, [raw.clone()]);

        // Both unusable: nothing is returned.
        let assets = [(raw.clone(), b"altered".to_vec()), (packed, Vec::new())];
        assert!(fetch(&assets, &sums, &expected).await.0.is_err());
    }

    #[test]
    fn only_a_manual_update_goes_on_without_a_rollback() {
        let unusable = || Err(anyhow::Error::new(swap::NoRollback).context("dummy"));
        let unwritable = || Err(anyhow::anyhow!("no space"));
        assert!(rollback_or(true, unusable()).is_err());
        assert!(rollback_or(true, unwritable()).is_err());
        assert!(rollback_or(false, unusable()).is_ok());
        assert!(rollback_or(false, unwritable()).is_err());
        assert!(rollback_or(true, Ok(())).is_ok());
    }

    #[tokio::test]
    async fn automatic_restart_rechecks_work_and_policy_after_backup() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::oneshot;

        let new_work = AtomicBool::new(false);
        let enabled = AtomicBool::new(true);
        let (entered_tx, entered_rx) = oneshot::channel();
        let (continue_tx, continue_rx) = oneshot::channel();
        let read_blockers = || async {
            if new_work.load(Ordering::Relaxed) {
                vec![work_blocker(("transfer", 1))]
            } else {
                vec![]
            }
        };
        assert!(read_blockers().await.is_empty());
        let (decision, ()) = tokio::join!(
            restart_after_backup(
                async {
                    entered_tx.send(()).unwrap();
                    continue_rx.await.unwrap();
                    Ok(())
                },
                read_blockers(),
                || enabled.load(Ordering::Relaxed)
            ),
            async {
                entered_rx.await.unwrap();
                new_work.store(true, Ordering::Relaxed);
                continue_tx.send(()).unwrap();
            }
        );
        assert_eq!(
            decision.unwrap(),
            RestartDecision::Wait(vec![work_blocker(("transfer", 1))])
        );

        assert_eq!(
            restart_after_backup(
                async {
                    enabled.store(false, Ordering::Relaxed);
                    Ok(())
                },
                read_blockers(),
                || enabled.load(Ordering::Relaxed)
            )
            .await
            .unwrap(),
            RestartDecision::Disabled
        );
        assert_eq!(
            restart_after_backup(async { Ok(()) }, async { vec![] }, || true)
                .await
                .unwrap(),
            RestartDecision::Ready
        );
        assert!(
            restart_after_backup(
                async { Err(anyhow::anyhow!("rollback copy failed")) },
                async { panic!("must not recheck if rollback failed") },
                || true
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn a_running_or_unknown_vm_blocks_the_restart() {
        assert_eq!(vm_blocker(Ok(None)), None);
        let running = vm_blocker(Ok(Some("00 is running".into()))).unwrap();
        assert_eq!(running.to_string(), "vm: 00 is running");
        let unknown = vm_blocker(Err(anyhow::anyhow!("dummy"))).unwrap();
        assert_eq!(unknown.to_string(), "vm: state unknown: dummy");
        assert_eq!(work_blocker(("ai", 2)).to_string(), "ai: 2 running");
        assert!(work_blocker(("ai", 0)).to_string().contains("finished"));
    }

    #[test]
    fn empty_repo_falls_back_to_default() {
        assert_eq!(effective_repo(""), REPO_DEFAULT);
        assert_eq!(effective_repo("   "), REPO_DEFAULT);
        assert_eq!(effective_repo("me/fork"), "me/fork");
        assert_eq!(effective_repo(" me/fork "), "me/fork");
    }

    #[test]
    fn sha256_hex_matches_known_vector() {
        // sha256("") -- the canonical empty-input vector.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
