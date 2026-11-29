//! Minimal MCP 2025-11-25 JSON-RPC helpers (no batches).

use serde_json::{Value, json};

pub(super) const VERSION: &str = "2025-11-25";
pub(crate) const MAX_MESSAGE: usize = 512 * 1024;
pub(super) const UNKNOWN: i64 = -32005;
/// `tools/call` params `_meta` key carrying the approved definition digest.
pub(super) const DEFINITION_DIGEST: &str = "mistl/definitionDigest";
/// The agent's view of a tool no longer matches its live owner/definition.
pub(super) const STALE: Error = Error(
    -32602,
    "Tool catalog changed since tools/list; list tools again",
);
/// A completed request ID was sent again on the same agent connection.
pub(super) const REUSED_ID: Error = Error(-32600, "Request ID already used on this connection");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Error(pub i64, pub &'static str);

impl Error {
    pub fn unknown() -> Self {
        Self(
            UNKNOWN,
            "Execution result unknown; do not automatically retry",
        )
    }
    pub fn invalid() -> Self {
        Self(-32602, "Invalid parameters, schema, cursor or unknown tool")
    }
    pub fn busy() -> Self {
        Self(-32002, "Gateway busy")
    }
    pub fn internal() -> Self {
        Self(-32603, "Invalid provider response")
    }
    pub fn response(self, id: Value) -> Value {
        json!({"jsonrpc":"2.0","id":id,"error":{"code":self.0,"message":self.1}})
    }
}

pub(super) fn ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

pub(super) fn request(id: &str, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

pub(super) fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","method":method,"params":params})
}

pub(super) fn valid_id(id: &Value) -> bool {
    id.as_str().is_some_and(|s| s.len() <= 1024)
        || id
            .as_i64()
            .is_some_and(|n| n.unsigned_abs() <= 9_007_199_254_740_991)
}

pub(super) fn valid_message(v: &Value) -> bool {
    fn depth(v: &Value, n: usize) -> bool {
        if n > 32 {
            return false;
        }
        match v {
            Value::Array(a) => a.iter().all(|v| depth(v, n + 1)),
            Value::Object(o) => o.values().all(|v| depth(v, n + 1)),
            _ => true,
        }
    }
    v.is_object()
        && v["jsonrpc"] == "2.0"
        && depth(v, 0)
        && serde_json::to_vec(v).is_ok_and(|b| b.len() <= MAX_MESSAGE)
}
