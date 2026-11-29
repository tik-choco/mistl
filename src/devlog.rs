//! In-memory ring buffer of recent log lines, for the dashboard's developer
//! console (`logs.tail`/`logs.clear`). A dedicated `tracing` layer captures
//! info and above, enabling debug while the dashboard is polling for logs,
//! independent of the stderr/file log's own verbosity.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use serde::Serialize;
use tracing::field::{Field, Visit};
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::{Context, Filter};
use tracing_subscriber::registry::LookupSpan;

const CAPACITY: usize = 1000;
const DEBUG_WINDOW_MS: u64 = 60_000;

#[derive(Default)]
struct DebugActivity {
    deadline_ms: AtomicU64,
}

impl DebugActivity {
    fn refresh(&self, now_ms: u64) {
        self.deadline_ms
            .fetch_max(now_ms + DEBUG_WINDOW_MS, Ordering::Relaxed);
    }

    fn is_active(&self, now_ms: impl FnOnce() -> u64) -> bool {
        let mut deadline = self.deadline_ms.load(Ordering::Relaxed);
        if deadline == 0 {
            return false;
        }
        let now_ms = now_ms();
        while deadline != 0 {
            if now_ms < deadline {
                return true;
            }
            // Forget an expired deadline so idle debug events need only an
            // atomic load. Do not erase a concurrent tail's newer deadline.
            match self.deadline_ms.compare_exchange(
                deadline,
                0,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return false,
                Err(current) => deadline = current,
            }
        }
        false
    }
}

static DEBUG_ACTIVITY: DebugActivity = DebugActivity {
    deadline_ms: AtomicU64::new(0),
};

fn monotonic_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Keep debug callsites dynamic so a tail can enable them without a restart.
pub struct DevLogFilter;

impl<S: Subscriber> Filter<S> for DevLogFilter {
    fn enabled(&self, metadata: &Metadata<'_>, _ctx: &Context<'_, S>) -> bool {
        if *metadata.level() == Level::DEBUG && !DEBUG_ACTIVITY.is_active(monotonic_ms) {
            return false;
        }
        *metadata.level() <= Level::DEBUG && metadata.target().starts_with("mistl")
    }

    fn callsite_enabled(&self, metadata: &'static Metadata<'static>) -> Interest {
        // Preserve the previous EnvFilter's target-prefix matching, which
        // includes mistl and the mistlib crates.
        if !metadata.target().starts_with("mistl") || *metadata.level() == Level::TRACE {
            Interest::never()
        } else if *metadata.level() == Level::DEBUG {
            Interest::sometimes()
        } else {
            Interest::always()
        }
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::DEBUG)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    pub id: u64,
    pub ts_ms: i64,
    pub level: &'static str,
    pub target: &'static str,
    pub message: String,
}

struct RingBuffer {
    entries: Mutex<VecDeque<LogEntry>>,
    next_id: AtomicU64,
}

impl RingBuffer {
    fn push(&self, level: &'static str, target: &'static str, message: String) {
        let entry = LogEntry {
            id: self.next_id.fetch_add(1, Ordering::SeqCst),
            ts_ms: chrono::Utc::now().timestamp_millis(),
            level,
            target,
            message,
        };
        let mut entries = self.entries.lock().expect("devlog buffer lock poisoned");
        entries.push_back(entry);
        if entries.len() > CAPACITY {
            entries.pop_front();
        }
    }

    fn tail(&self, since: u64) -> Vec<LogEntry> {
        let entries = self.entries.lock().expect("devlog buffer lock poisoned");
        entries.iter().filter(|e| e.id >= since).cloned().collect()
    }

    fn clear(&self) {
        self.entries
            .lock()
            .expect("devlog buffer lock poisoned")
            .clear();
    }
}

static BUFFER: OnceLock<RingBuffer> = OnceLock::new();

fn buffer() -> &'static RingBuffer {
    BUFFER.get_or_init(|| RingBuffer {
        entries: Mutex::new(VecDeque::with_capacity(CAPACITY)),
        next_id: AtomicU64::new(1),
    })
}

/// Entries with `id >= since` (pass 0 for the full buffer), oldest first.
pub fn tail(since: u64) -> Vec<LogEntry> {
    DEBUG_ACTIVITY.refresh(monotonic_ms());
    buffer().tail(since)
}

pub fn clear() {
    buffer().clear();
}

/// Extracts just the formatted `message` field text (mirrors what the default
/// `fmt` layer shows as the event's message), ignoring other structured
/// fields -- enough detail for a human skimming the dashboard, without
/// reimplementing a full formatter.
#[derive(Default)]
struct MessageVisitor(String);

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

/// `tracing_subscriber::Layer` that mirrors filtered events into the ring buffer.
/// Composed with its own `DevLogFilter` so it can capture more
/// detail than the stderr/file log without touching that log's verbosity.
pub struct DevLogLayer;

impl<S> Layer<S> for DevLogLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        buffer().push(
            event.metadata().level().as_str(),
            event.metadata().target(),
            visitor.0,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn debug_activity_window() {
        let activity = DebugActivity::default();
        assert!(!activity.is_active(|| panic!("idle must not read the clock")));
        activity.refresh(0);
        assert!(activity.is_active(|| 0));
        assert!(activity.is_active(|| DEBUG_WINDOW_MS - 1));
        assert!(!activity.is_active(|| DEBUG_WINDOW_MS));
        assert!(!activity.is_active(|| panic!("expired window must not read the clock")));
        activity.refresh(DEBUG_WINDOW_MS + 1);
        assert!(activity.is_active(|| DEBUG_WINDOW_MS + 1));
    }

    #[test]
    fn debug_activity_refresh_extends_window() {
        let activity = DebugActivity::default();
        activity.refresh(0);
        activity.refresh(10_000);
        activity.refresh(5_000); // An older concurrent poll must not shorten it.
        assert!(activity.is_active(|| DEBUG_WINDOW_MS));
        assert!(activity.is_active(|| DEBUG_WINDOW_MS + 9_999));
        assert!(!activity.is_active(|| DEBUG_WINDOW_MS + 10_000));
    }

    #[test]
    fn debug_callsite_activates_on_tail() {
        fn emit_debug() {
            tracing::debug!(target: "mistl::devlog::test", "debug");
        }

        DEBUG_ACTIVITY.deadline_ms.store(0, Ordering::Relaxed);
        clear();
        let stderr = tracing_subscriber::fmt::layer()
            .with_writer(std::io::sink)
            .with_filter(tracing_subscriber::EnvFilter::new("mistl=info"));
        let subscriber = tracing_subscriber::registry()
            .with(stderr)
            .with(DevLogLayer.with_filter(DevLogFilter));
        tracing::subscriber::with_default(subscriber, || {
            emit_debug();
            tracing::info!(target: "mistl::devlog::test", "info");
            tracing::warn!(target: "mistlib_core::test", "warn");
            tracing::info!(target: "mistlib_native::test", "native info");
            tracing::error!(target: "other::test", "unrelated error");
            assert_eq!(
                tail(0)
                    .iter()
                    .map(|entry| entry.message.as_str())
                    .collect::<Vec<_>>(),
                ["info", "warn", "native info"]
            );
            emit_debug();
            tracing::trace!(target: "mistl::devlog::test", "trace");
            assert_eq!(buffer().tail(0).last().unwrap().message, "debug");
            assert_eq!(buffer().tail(0).len(), 4);
            DEBUG_ACTIVITY.deadline_ms.store(0, Ordering::Relaxed);
            emit_debug();
            assert_eq!(buffer().tail(0).len(), 4);
        });
        clear();
    }
}
