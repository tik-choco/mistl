//! Generic risk classification; annotations never confer a grant.

use super::transport::Grant;
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Risk {
    Read,
    Write,
    Destructive,
}

/// The single classification shared with the provider SDK (wire v1 §7).
/// Absent hints take the MCP defaults (`readOnlyHint:false`,
/// `destructiveHint:true`), so only explicit booleans lower the risk.
pub(super) fn risk(tool: &Value) -> Risk {
    let a = &tool["annotations"];
    if a["readOnlyHint"] == true {
        Risk::Read
    } else if a["destructiveHint"] == false {
        Risk::Write
    } else {
        Risk::Destructive
    }
}

pub(super) fn allowed(grant: Grant, risk: Risk) -> bool {
    match risk {
        Risk::Read => grant.read,
        Risk::Write => grant.write,
        Risk::Destructive => grant.write && grant.destructive,
    }
}
