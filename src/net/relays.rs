//! What became of each signaling relay, for `mistl network status`.
//!
//! mistlib reports a failed join as "failed to connect to any relay" and has no
//! API for the reason per relay: it only logs them. [`RelayLogLayer`] reads those
//! log lines. A line it does not know is ignored, so a mistlib that words them
//! differently costs the detail and nothing else; `tests/relay_status.rs` runs
//! against the real mistlib to notice that.
//!
//! mistlib opens the relays separately for every room and does not log which room
//! an attempt was for, so an entry is the latest outcome over all rooms.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde_json::{Value, json};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{Filtered, Targets};
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

/// Relays come from the config and the relay list; more than this is not useful.
const MAX_RELAYS: usize = 64;
const MAX_ERROR_CHARS: usize = 300;
/// Relays named in one `join_error`.
const MAX_SUMMARY: usize = 5;
/// mistlib's `join_error` when every relay failed.
const NO_RELAY: &str = "failed to connect to any relay";

#[derive(Clone, Debug, PartialEq)]
struct Failure {
    kind: &'static str,
    error: String,
    at: String,
}

#[derive(Clone, Debug, PartialEq)]
enum Relay {
    /// No outcome yet.
    Connecting,
    Connected,
    /// The last outcome, kept while another attempt is under way.
    Failed(Failure),
}

#[derive(Default)]
struct Table {
    /// By full URL. Only [`redact`]ed ones are shown.
    relays: BTreeMap<String, Relay>,
    list: Option<Failure>,
}

static TABLE: Mutex<Table> = Mutex::new(Table {
    relays: BTreeMap::new(),
    list: None,
});

impl Table {
    /// Takes note of one mistlib log line.
    fn record(&mut self, line: &str) {
        if let Some(line) = line.strip_prefix("NostrSignaler: ") {
            if let Some(relay) = line.strip_prefix("connecting to ") {
                // Also logged when another room opens a relay that works.
                if !self.relays.contains_key(relay) {
                    self.set(relay, Relay::Connecting);
                }
            } else if let Some(relay) = line.strip_prefix("reconnecting to ") {
                if self.relays.get(relay) == Some(&Relay::Connected) {
                    self.set(relay, Relay::Connecting);
                }
            } else if let Some(relay) = line.strip_prefix("reconnected to ") {
                self.set(relay, Relay::Connected);
            } else if let Some(error) = ["relay list fetch failed: ", "relay list parse failed: "]
                .iter()
                .find_map(|prefix| line.strip_prefix(prefix))
            {
                self.list = Some(failure(error, ""));
            } else if let Some((relay, error)) = line
                .strip_prefix("connect to ")
                .or_else(|| line.strip_prefix("reconnect to "))
                .and_then(|rest| rest.split_once(" failed: "))
            {
                let error = undebug(error);
                // Ours: the room was left.
                if !error.ends_with("connection cancelled") {
                    self.set(relay, Relay::Failed(failure(&error, relay)));
                }
            }
        } else if line.starts_with("[NostrSend] ")
            && let Some((_, relay)) = line.rsplit_once(" relay=")
        {
            // Something was written to it. A first connection logs nothing else.
            self.set(relay, Relay::Connected);
        }
    }

    fn set(&mut self, relay: &str, state: Relay) {
        if let Some(entry) = self.relays.get_mut(relay) {
            *entry = state;
        } else if self.relays.len() < MAX_RELAYS {
            self.relays.insert(relay.to_string(), state);
        }
    }

    fn status(&self) -> (Value, Value) {
        let relays = self.relays.iter().map(|(relay, state)| {
            let (state, failure) = match state {
                Relay::Connecting => ("connecting", None),
                Relay::Connected => ("connected", None),
                Relay::Failed(failure) => ("failed", Some(failure)),
            };
            json!({
                "relay": redact(relay),
                "state": state,
                "reason": failure.map(|f| f.kind),
                "error": failure.map(|f| &f.error),
                "failed_at": failure.map(|f| &f.at),
            })
        });
        let list = self
            .list
            .as_ref()
            .map(|f| json!({ "reason": f.kind, "error": f.error, "failed_at": f.at }));
        (relays.collect(), json!(list))
    }

    /// `error` with the reason of each relay added where mistlib leaves it out.
    fn explain(&self, error: &str) -> String {
        let mut failed: Vec<_> = self
            .relays
            .iter()
            .filter_map(|(relay, state)| match state {
                Relay::Failed(f) => Some(format!("{}: {}", redact(relay), f.error)),
                _ => None,
            })
            .collect();
        if !error.contains(NO_RELAY) || failed.is_empty() {
            return error.to_string();
        }
        let more = failed.len().saturating_sub(MAX_SUMMARY);
        failed.truncate(MAX_SUMMARY);
        if more > 0 {
            failed.push(format!("{more} more in `mistl network status`"));
        }
        format!("{error} ({})", failed.join("; "))
    }
}

/// `scheme://host:port`: the rest of a relay URL may carry credentials.
fn redact(relay: &str) -> String {
    let (scheme, rest) = relay.split_once("://").unwrap_or(("", relay));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    format!("{scheme}://{host}")
}

/// The message in `Network("message")`, as mistlib logs its errors with `{:?}`.
fn undebug(error: &str) -> String {
    error
        .split_once('(')
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .and_then(|quoted| serde_json::from_str(quoted).ok())
        .unwrap_or_else(|| error.to_string())
}

fn failure(error: &str, relay: &str) -> Failure {
    let mut error = error.trim_start_matches("NostrSignaler: ").to_string();
    if !relay.is_empty() {
        error = error.replace(relay, &redact(relay));
    }
    let error: String = error
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_ERROR_CHARS)
        .collect();
    Failure {
        kind: kind(&error),
        error,
        at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    }
}

/// A stable word for scripts. OS messages are translated on Windows, so its
/// error numbers are looked at as well.
fn kind(error: &str) -> &'static str {
    let error = error.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| error.contains(word));
    if has(&["proxy "]) {
        "proxy"
    } else if has(&[
        "failed to lookup address",
        "no such host",
        "(os error 11001)",
        "(os error 11002)",
        "(os error 11004)",
    ]) {
        "dns"
    } else if has(&["tls ", "ssl", "certificate"]) {
        "tls"
    } else if has(&["timed out", "(os error 10060)"]) {
        "timeout"
    } else if has(&["connection refused", "(os error 10061)"]) {
        "refused"
    } else if has(&["http error"]) {
        "http"
    } else {
        "other"
    }
}

fn table() -> std::sync::MutexGuard<'static, Table> {
    TABLE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `(relays, relay_list_error)` for [`super::add_connection_status`].
pub(super) fn status() -> (Value, Value) {
    table().status()
}

/// See [`Table::explain`].
pub(super) fn explain(error: &str) -> String {
    table().explain(error)
}

/// A room was joined, so an earlier failure to get the list no longer matters.
pub(super) fn joined() {
    table().list = None;
}

/// Reads mistlib's relay log lines, whatever the level of the other logs.
pub struct RelayLogLayer;

impl RelayLogLayer {
    pub fn filtered<S>() -> Filtered<Self, Targets, S>
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        Self.with_filter(
            Targets::new()
                .with_target("mistlib::signaling::nostr::connection", Level::INFO)
                .with_target("mistlib::signaling::nostr::relay_source", Level::WARN)
                .with_target("mistlib_core::signaling::nostr::measurement", Level::DEBUG),
        )
    }
}

impl<S: Subscriber> Layer<S> for RelayLogLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        #[derive(Default)]
        struct Message(String);
        impl Visit for Message {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut message = Message::default();
        event.record(&mut message);
        table().record(&message.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RELAY: &str = "wss://relay.example/path?token=dummy";

    fn shown(table: &Table) -> Value {
        table.status().0[0].clone()
    }

    #[test]
    fn a_failure_stays_until_the_relay_works_again() {
        let mut table = Table::default();
        table.record(&format!("NostrSignaler: connecting to {RELAY}"));
        assert_eq!(shown(&table)["state"], "connecting");

        table.record(&format!(
            "NostrSignaler: connect to {RELAY} failed: Network(\"NostrSignaler: connect to {RELAY} timed out\")"
        ));
        table.record(&format!("NostrSignaler: connecting to {RELAY}"));
        let failed = shown(&table);
        assert_eq!(failed["relay"], "wss://relay.example");
        assert_eq!(failed["state"], "failed");
        assert_eq!(failed["reason"], "timeout");
        assert_eq!(failed["error"], "connect to wss://relay.example timed out");
        assert!(failed["failed_at"].is_string());

        table.record(&format!(
            "[NostrSend] type=req subscription=s relay={RELAY}"
        ));
        let connected = shown(&table);
        assert_eq!(connected["state"], "connected");
        assert_eq!(connected["error"], Value::Null);

        table.record(&format!("NostrSignaler: reconnecting to {RELAY}"));
        assert_eq!(shown(&table)["state"], "connecting");
        table.record(&format!("NostrSignaler: reconnected to {RELAY}"));
        assert_eq!(shown(&table)["state"], "connected");
    }

    #[test]
    fn leaving_a_room_is_not_a_relay_failure() {
        let mut table = Table::default();
        table.record(&format!(
            "NostrSignaler: connect to {RELAY} failed: Network(\"NostrSignaler: connection cancelled\")"
        ));
        table.record("something else");
        assert!(table.relays.is_empty());
    }

    #[test]
    fn join_errors_name_the_relays_without_their_paths() {
        let mut table = Table::default();
        let general = "Network error: NostrSignaler: failed to connect to any relay";
        assert_eq!(table.explain(general), general);
        for n in 0..7 {
            table.record(&format!(
                "NostrSignaler: connect to wss://r{n}.example/dummy failed: Network(\"HTTP error: 403 Forbidden\")"
            ));
        }
        let explained = table.explain(general);
        assert!(explained.starts_with(general), "{explained}");
        assert!(explained.contains("wss://r0.example: HTTP error: 403 Forbidden"));
        assert!(explained.contains("2 more"), "{explained}");
        assert!(!explained.contains("dummy"), "{explained}");
        assert_eq!(table.explain("other"), "other");
    }

    #[test]
    fn reasons() {
        for (error, expected) in [
            (
                "IO error: failed to lookup address information: Name or service not known",
                "dns",
            ),
            ("IO error: translated (os error 11001)", "dns"),
            (
                "TLS error: native-tls error: error:0A00010B:SSL routines::wrong version number",
                "tls",
            ),
            ("IO error: Connection timed out (os error 110)", "timeout"),
            ("IO error: Connection refused (os error 111)", "refused"),
            ("HTTP error: 403 Forbidden", "http"),
            (
                "IO error: proxy http://proxy.example:1: Connection refused",
                "proxy",
            ),
            ("IO error: Network is unreachable (os error 101)", "other"),
        ] {
            assert_eq!(kind(error), expected, "{error}");
        }
    }

    #[test]
    fn a_failed_relay_list_is_reported() {
        let mut table = Table::default();
        table
            .record("NostrSignaler: relay list fetch failed: Network error: TLS connect failed: x");
        assert_eq!(table.status().1["reason"], "tls");
    }
}
