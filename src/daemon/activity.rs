//! Work in flight, so an automatic update does not restart the daemon under it.
//!
//! Services hold a [`Work`] guard while they do something a restart would cut
//! off. Streams, tunnel connections and VMs are not tracked here; they have
//! their own state, which [`crate::update`] asks directly.

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use tokio::time::Instant;

pub(crate) const AI: &str = "ai";
pub(crate) const AGENT: &str = "agent";
pub(crate) const TRANSFER: &str = "transfer";
pub(crate) const WEB: &str = "web";
pub(crate) const VM: &str = "vm";
pub(crate) const MCP: &str = "mcp";
pub(crate) const SCHEDULER: &str = "scheduler";
pub(crate) const BOT: &str = "bot";

#[derive(Default)]
struct Entry {
    running: usize,
    ended: Option<Instant>,
}

#[derive(Default)]
struct Tracker(Mutex<BTreeMap<&'static str, Entry>>);

static TRACKER: LazyLock<Tracker> = LazyLock::new(Tracker::default);

/// One piece of running work; finished when dropped (also on panic).
pub(crate) struct Work {
    tracker: &'static Tracker,
    kind: &'static str,
}

impl Drop for Work {
    fn drop(&mut self) {
        let mut entries = self.tracker.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(self.kind) {
            entry.running = entry.running.saturating_sub(1);
            entry.ended = Some(Instant::now());
        }
    }
}

impl Tracker {
    fn begin(&'static self, kind: &'static str) -> Work {
        let mut entries = self.0.lock().unwrap_or_else(|e| e.into_inner());
        entries.entry(kind).or_default().running += 1;
        Work {
            tracker: self,
            kind,
        }
    }

    fn busy(&self, quiet: Duration) -> Vec<(&'static str, usize)> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, entry)| {
                entry.running > 0 || entry.ended.is_some_and(|at| at.elapsed() < quiet)
            })
            .map(|(kind, entry)| (*kind, entry.running))
            .collect()
    }
}

pub(crate) fn begin(kind: &'static str) -> Work {
    TRACKER.begin(kind)
}

/// Kinds of work running now (count) or finished less than `quiet` ago (0).
/// The quiet period bridges the gaps inside multi-step work, such as an agent
/// running a tool between two model calls.
pub(crate) fn busy(quiet: Duration) -> Vec<(&'static str, usize)> {
    TRACKER.busy(quiet)
}

/// Guard for daemon commands that are themselves long work. Status reads and
/// the dashboard's polling must stay out, or the daemon would never be quiet.
pub(super) fn for_command(cmd: &str) -> Option<Work> {
    command_kind(cmd).map(begin)
}

fn command_kind(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "ai.chat" => AI,
        "agentnet.call" => AGENT,
        "store.put"
        | "store.get"
        | "store.folder-get"
        | "store.sandbox.import"
        | "store.sandbox.export"
        | "escrow.export"
        | "escrow.import" => TRANSFER,
        "web.publish" | "web.install" => WEB,
        "vm.create" | "vm.start" | "vm.stop" | "vm.rm" | "vm.restore" | "vm.checkpoint"
        | "vm.protect" | "vm.move" | "vm.ha.enable" | "vm.ha.join" | "vm.ha.disable" => VM,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn work_counts_until_dropped_and_then_for_the_quiet_period() {
        let tracker: &'static Tracker = Box::leak(Box::default());
        let quiet = Duration::from_secs(60);
        assert!(tracker.busy(quiet).is_empty());
        let first = tracker.begin(AI);
        let second = tracker.begin(AI);
        let _bot = tracker.begin(BOT);
        assert_eq!(tracker.busy(quiet), [(AI, 2), (BOT, 1)]);
        drop(first);
        tokio::time::advance(quiet * 10).await;
        assert_eq!(tracker.busy(quiet), [(AI, 1), (BOT, 1)]);
        drop(second);
        assert_eq!(tracker.busy(quiet), [(AI, 0), (BOT, 1)]);
        tokio::time::advance(quiet).await;
        assert_eq!(tracker.busy(quiet), [(BOT, 1)]);
    }

    #[test]
    fn a_panicking_job_does_not_stay_busy() {
        let tracker: &'static Tracker = Box::leak(Box::default());
        let result = std::thread::spawn(|| {
            let _work = tracker.begin(SCHEDULER);
            panic!("dummy job failure");
        })
        .join();
        assert!(result.is_err());
        assert!(tracker.busy(Duration::ZERO).is_empty());
    }

    #[test]
    fn receiving_a_folder_is_transfer_work_but_listing_syncs_is_not() {
        assert_eq!(command_kind("store.folder-get"), Some(TRANSFER));
        assert_eq!(command_kind("store.folder-sync.ls"), None);
    }

    #[test]
    fn polling_commands_are_not_work() {
        for cmd in [
            "ai.status",
            "vm.list",
            "daemon.status",
            "update.status",
            "agentnet.poll",
        ] {
            assert_eq!(command_kind(cmd), None, "{cmd}");
        }
        assert_eq!(command_kind("ai.chat"), Some(AI));
        assert_eq!(command_kind("vm.create"), Some(VM));
    }
}
