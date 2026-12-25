//! Persistent user intent. Applying a change restarts only this daemon, so
//! native P2P threads and established sockets cannot survive an OFF transition.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

const BLOCKED_MESSAGE: &str = "external connections are OFF or switching; use mistl network on";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    schema: u32,
    enabled: bool,
}
struct State {
    enabled: bool,
    active: bool,
    transitioning: bool,
    error: Option<String>,
}

impl State {
    fn permitted(&self) -> bool {
        self.active && !self.transitioning
    }

    fn label(&self) -> &'static str {
        if self.transitioning {
            "restarting"
        } else if self.active {
            "on"
        } else {
            "off"
        }
    }
}

pub struct NetworkControl {
    path: PathBuf,
    state: Mutex<State>,
}

impl NetworkControl {
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("network-state.json");
        let (enabled, error) = match read_saved(&path) {
            Ok(v) => (v, None),
            Err(e) => (false, Some(format!("{e:#}"))),
        };
        Self {
            path,
            state: Mutex::new(State {
                enabled,
                active: enabled,
                transitioning: false,
                error,
            }),
        }
    }
    #[cfg(test)]
    pub fn for_test() -> Self {
        Self {
            path: PathBuf::new(),
            state: Mutex::new(State {
                enabled: true,
                active: true,
                transitioning: false,
                error: None,
            }),
        }
    }
    pub fn permitted(&self) -> bool {
        self.state
            .lock()
            .expect("network lock poisoned")
            .permitted()
    }
    /// True while an ON/OFF change waits for the daemon restart.
    pub fn switching(&self) -> bool {
        self.state
            .lock()
            .expect("network lock poisoned")
            .transitioning
    }
    pub fn require_online(&self) -> Result<()> {
        if !self.permitted() {
            bail!("{BLOCKED_MESSAGE}");
        }
        Ok(())
    }
    /// Compact external-connection state for status output built from the
    /// same decision as [`Self::require_online`].
    pub fn external_summary(&self) -> Value {
        let state = self.state.lock().expect("network lock poisoned");
        let enabled = state.permitted();
        let reason = (!enabled).then_some(BLOCKED_MESSAGE);
        json!({"enabled":enabled, "state":state.label(), "reason":reason, "error":state.error})
    }
    /// [`Self::require_online`] with a command-specific reason where the
    /// generic one would leave the user guessing.
    pub fn require_online_for(&self, cmd: &str) -> Result<()> {
        if cmd != "sched.run" {
            return self.require_online();
        }
        if !self.permitted() {
            bail!("{SCHED_RUN_OFFLINE}");
        }
        Ok(())
    }
    pub fn status(&self) -> Value {
        let s = self.state.lock().expect("network lock poisoned");
        json!({"enabled":s.enabled, "state":s.label(),
            "saved":s.error.is_none(), "error":s.error, "scope":"external", "restart_required":s.transitioning})
    }
    /// Returns true when a restart is needed. No network is enabled before durable save.
    pub fn set(&self, enabled: bool) -> Result<bool> {
        let mut s = self.state.lock().expect("network lock poisoned");
        if s.transitioning {
            bail!("connection mode is switching; wait for daemon restart");
        }
        let was_active = s.active;
        if !enabled {
            s.active = false;
        }
        let bytes = serde_json::to_vec(&Saved { schema: 1, enabled })?;
        if let Err(err) = crate::statefile::write_bytes(&self.path, &bytes) {
            s.error = Some(format!("connection setting was not saved: {err:#}"));
            // OFF must stop current traffic even when persistence fails.
            s.transitioning = !enabled && was_active;
            return Err(err).context("connection setting was not saved");
        }
        s.error = None;
        let changed = s.enabled != enabled || was_active != enabled;
        s.enabled = enabled;
        s.transitioning = changed;
        Ok(changed)
    }
}

/// Jobs are arbitrary shell commands, so mistl cannot tell whether one reaches
/// the network; running them waits for ON. Managing them stays local.
pub const SCHED_RUN_OFFLINE: &str = concat!(
    "external connections are OFF or switching, so jobs do not run: ",
    "a job runs an arbitrary command and mistl cannot tell whether it connects externally; ",
    "managing jobs still works offline; use mistl network on to run them",
);

fn read_saved(path: &Path) -> Result<bool> {
    if !path.exists() {
        // First use and legacy upgrade both start offline until explicitly enabled.
        crate::statefile::write_bytes(
            path,
            &serde_json::to_vec(&Saved {
                schema: 1,
                enabled: false,
            })?,
        )?;
        return Ok(false);
    }
    let saved: Saved = serde_json::from_slice(&std::fs::read(path)?)
        .context("invalid connection state; staying offline")?;
    if saved.schema != 1 {
        bail!("unsupported connection state schema; staying offline");
    }
    Ok(saved.enabled)
}

/// AI commands that work while OFF, limited to the model on this machine by
/// `AppState::routable_config`.
pub fn offline_ai_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "ai.chat" | "ai.models" | "ai.upstream_models" | "ai.serve.start" | "ai.serve.stop"
    )
}

pub fn offline_command_allowed(cmd: &str) -> bool {
    offline_ai_command(cmd)
        || matches!(
            cmd,
            "daemon.status"
            | "daemon.stop"
            | "daemon.restart"
            | "network.status"
            | "network.set"
            | "config.show"
            | "config.set"
            | "logs.tail"
            | "logs.clear"
            | "install.status"
            | "install.install"
            | "install.uninstall"
            | "autostart.status"
            | "autostart.enable"
            | "autostart.disable"
            | "cli_path.status"
            | "cli_path.enable"
            | "cli_path.disable"
            | "profile.show"
            | "profile.set"
            | "key.did"
            | "key.list"
            | "key.generate"
            | "key.delegations"
            | "key.delegate"
            | "key.join.status"
            | "key.join.cancel"
            | "key.leave"
            | "key.revoke"
            | "key.export"
            | "key.protection"
            | "key.protect"
            | "key.unprotect"
            | "key.import"
            | "ai.status"
            | "ai.external.apply"
            | "ai.external.remove"
            | "ai.external.get"
            // Storage is local; the AI check itself reports when it needs ON.
            | "diag.storage"
            | "diag.ai"
            | "stream.status"
            // The self-test feed joins no room. `stream::handle` still refuses it
            // while switching or when stream.rtsp_url would listen beyond loopback.
            | "stream.selftest.start"
            | "stream.stop"
            | "tunnel.status"
            | "nostr.status"
            | "update.status"
            | "topology.status"
            | "consensus.status"
            | "chat.rooms"
            | "chat.log"
            | "bot.list"
            | "bot.status"
            | "bot.logs"
            | "bot.items"
            | "bot.options"
            // Job management only edits the local jobs table; running a job
            // (`sched.run`, automatic runs) still needs external connections.
            | "sched.ls"
            | "sched.logs"
            | "sched.next"
            | "sched.add"
            | "sched.set"
            | "sched.rm"
            | "sched.enable"
            | "tunnel.room.list"
            | "tunnel.invite.parse"
            | "store.put"
            | "store.get"
            | "store.ls"
            | "store.put-file"
            | "store.get-file"
            | "store.parse-link"
            | "store.sandbox.import"
            | "store.sandbox.export"
            | "store.sandbox.ls"
            | "store.sandbox.rm"
            | "web.ls"
            | "web.status"
            | "web.url"
            | "web.rm"
            | "web.trust"
            | "web.untrust"
            | "web.publish"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn dir() -> PathBuf {
        let p = std::env::temp_dir().join(format!("mistl-network-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }
    #[test]
    fn survives_restarts_and_keeps_intent_separate() {
        let dir = dir();
        let n = NetworkControl::load(&dir);
        assert!(!n.permitted());
        assert!(!n.switching());
        assert!(n.set(true).unwrap());
        assert!(!n.permitted());
        assert!(n.switching());
        let n = NetworkControl::load(&dir);
        assert!(n.permitted());
        assert!(!n.switching());
        assert!(n.set(false).unwrap());
        assert!(!n.permitted());
        assert!(n.set(true).is_err());
        assert!(!NetworkControl::load(&dir).permitted());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn external_summary_matches_require_online() {
        let on = NetworkControl::for_test();
        assert!(on.require_online().is_ok());
        assert_eq!(
            on.external_summary(),
            json!({"enabled":true, "state":"on", "reason":null, "error":null})
        );

        let dir = dir();
        let off = NetworkControl::load(&dir);
        let err = off.require_online().unwrap_err().to_string();
        let summary = off.external_summary();
        assert_eq!(summary["enabled"], false);
        assert_eq!(summary["state"], "off");
        assert_eq!(summary["reason"], err.as_str());

        // Switching on needs a restart: still blocked, reported as restarting.
        assert!(off.set(true).unwrap());
        let summary = off.external_summary();
        assert_eq!(summary["enabled"], false);
        assert_eq!(summary["state"], "restarting");
        let err = off.require_online().unwrap_err().to_string();
        assert_eq!(summary["reason"], err.as_str());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn corrupt_state_stays_off() {
        let dir = dir();
        std::fs::write(dir.join("network-state.json"), b"garbage").unwrap();
        let n = NetworkControl::load(&dir);
        assert!(!n.permitted());
        assert!(!n.status()["saved"].as_bool().unwrap());
        assert!(n.set(true).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn save_failure_never_enables_network() {
        let dir = dir();
        let n = NetworkControl::load(&dir);
        std::fs::remove_file(dir.join("network-state.json")).unwrap();
        std::fs::create_dir(dir.join("network-state.json")).unwrap();
        assert!(n.set(true).is_err());
        assert!(!n.permitted());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn offline_blocks_side_effects() {
        for cmd in [
            "key.pair.start",
            "key.join.start",
            "ai.provide.start",
            "ai.media.generate",
            "ai.tts",
            "ai.stt",
            "sched.run",
            "update.check",
            "update.apply",
            "store.connect",
            "store.fetch-share",
            "store.folder-get",
            "store.folder-sync",
            "store.folder-sync.ls",
            "store.folder-sync.stop",
            "stream.start",
            "stream.relay.start",
            "stream.share.start",
            "bot.run",
            "tunnel.invite.join",
        ] {
            assert!(!offline_command_allowed(cmd));
        }
        for cmd in [
            "ai.chat",
            "ai.serve.start",
            "stream.selftest.start",
            "stream.stop",
            "diag.storage",
            "diag.ai",
            "store.ls",
            "store.put-file",
            "store.get-file",
            "store.parse-link",
            "store.sandbox.rm",
            "tunnel.invite.parse",
        ] {
            assert!(offline_command_allowed(cmd), "{cmd}");
        }
    }
    #[test]
    fn offline_allows_job_management_but_not_running() {
        for cmd in [
            "sched.ls",
            "sched.logs",
            "sched.next",
            "sched.add",
            "sched.set",
            "sched.rm",
            "sched.enable",
        ] {
            assert!(offline_command_allowed(cmd), "{cmd}");
        }
        assert!(!offline_command_allowed("sched.run"));
        let dir = dir();
        let n = NetworkControl::load(&dir);
        let err = n.require_online_for("sched.run").unwrap_err().to_string();
        assert!(err.contains("OFF"), "{err}");
        assert!(err.contains("mistl network on"), "{err}");
        assert!(err.contains("arbitrary command"), "{err}");
        // Other commands keep the shared message.
        let err = n
            .require_online_for("update.check")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "external connections are OFF or switching; use mistl network on"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
