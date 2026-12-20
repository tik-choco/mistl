//! Preserve the original primary-room fields for older clients. Only lists
//! of room-local records are flattened. Trust and proposal rules are global.
use anyhow::Result;
use serde_json::{Value, json};
use std::sync::Arc;

use super::{proposal_rules, rooms::SESSIONS};
use crate::daemon::AppState;

pub(super) async fn status(state: &Arc<AppState>) -> Result<Value> {
    let sessions = SESSIONS.read().await;
    let cfg = state.config().tunnel;
    let mut snapshots = Vec::new();
    for room in sessions.names(&cfg) {
        let mut snapshot =
            json!({"room": room, "running": false, "peers": [], "graph": null, "self_id": null});
        if let Some(slot) = sessions.0.iter().find(|s| s.room == room) {
            match &slot.session {
                Ok(session) => {
                    let ctx = &session.ctx;
                    snapshot = ctx.snapshot().await.to_json();
                    snapshot["running"] = json!(true);
                    snapshot["graph"] = ctx.graph_snapshot().await;
                    let targets = ctx.graph_managed_targets().await;
                    for forward in snapshot["forwards"].as_array_mut().unwrap() {
                        forward["graph_managed"] =
                            json!(targets.iter().any(|key| forward["target"] == *key));
                    }
                }
                Err(error) => snapshot["error"] = json!(error),
            }
        }
        crate::net::add_join_state(&mut snapshot, &room);
        snapshots.push(snapshot);
    }
    drop(sessions);
    let mut value = aggregate(snapshots);
    value["enabled"] = json!(cfg.enabled);
    value["proposal_rules"] = match proposal_rules::store().await {
        Ok(store) => json!(store.list().await),
        Err(error) => {
            tracing::warn!(%error, "tunnel: could not load proposal rules");
            json!([])
        }
    };
    Ok(value)
}

fn aggregate(mut rooms: Vec<Value>) -> Value {
    let mut status = json!({"running":false, "room":"", "self_id":null, "graph":null, "trust":[]});
    if let Some(primary) = rooms.first() {
        for key in ["room", "self_id", "graph", "join_state", "join_error"] {
            status[key] = primary[key].clone();
        }
    } else {
        crate::net::add_join_state(&mut status, "");
    }
    let mut peers = Vec::new();
    for (i, room) in rooms.iter_mut().enumerate() {
        room["primary"] = json!(i == 0);
        if room["running"] == true {
            status["running"] = json!(true);
            status["trust"] = room
                .as_object_mut()
                .unwrap()
                .remove("trust")
                .unwrap_or(json!([]));
        }
        for peer in room["peers"].as_array().into_iter().flatten() {
            if !peers.contains(peer) {
                peers.push(peer.clone());
            }
        }
    }
    status["peers"] = Value::Array(peers);
    for key in [
        "forwards",
        "pending_auth",
        "pending_forwards",
        "pending_outgoing",
        "events",
        "notices",
    ] {
        let mut rows = Vec::new();
        for room in &mut rooms {
            if let Some(Value::Array(items)) = room.as_object_mut().unwrap().remove(key) {
                for mut item in items {
                    item["room"] = room["room"].clone();
                    rows.push(item);
                }
            }
        }
        if matches!(key, "events" | "notices") {
            rows.sort_by_key(|v| v["timestamp_ms"].as_u64());
        }
        status[key] = Value::Array(rows);
    }
    status["rooms"] = Value::Array(rooms);
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_primary_stays_primary_when_another_room_runs() {
        let failed =
            json!({"room":"a","running":false,"error":"bad graph","peers":[],"graph":null});
        let value = aggregate(vec![
            failed.clone(),
            json!({"room":"b","running":true,"self_id":"me","join_state":"joined","peers":["peer"],"graph":{},"trust":[{"key":"shared"}]}),
        ]);
        assert_eq!(value["running"], true);
        assert_eq!(value["room"], "a");
        assert_eq!(value["rooms"][0]["error"], "bad graph");
        assert!(value["self_id"].is_null() && value["graph"].is_null());
        assert_eq!(value["peers"], json!(["peer"]));
        assert_eq!(value["trust"], json!([{"key":"shared"}]));
        let stopped = aggregate(vec![failed]);
        assert_eq!(stopped["running"], false);
        assert_eq!(stopped["rooms"][0]["room"], "a");
    }

    #[test]
    fn aggregates_lists_preserving_primary_and_failed_rooms() {
        let value = aggregate(vec![
            json!({"room":"a","running":true,"join_state":"joined","self_id":"me","graph":{"nodes":[]},"peers":["x","y"],"trust":[{}],"forwards":[{"target":"tcp:1"}],"events":[{"timestamp_ms":2}],"pending_auth":[{"id":5}]}),
            json!({"room":"b","running":true,"peers":["y","z"],"trust":[{}],"forwards":[{"target":"tcp:1"}],"events":[{"timestamp_ms":1}],"notices":[{}],"pending_outgoing":[{}],"pending_forwards":[{}]}),
            json!({"room":"c","running":false,"error":"bad","peers":[],"graph":null}),
        ]);
        assert_eq!(value["room"], "a");
        assert_eq!(value["self_id"], "me");
        assert_eq!(value["join_state"], "joined");
        assert_eq!(value["graph"], value["rooms"][0]["graph"]);
        assert_eq!(value["rooms"][0]["primary"], true);
        assert_eq!(value["rooms"][1]["primary"], false);
        assert_eq!(value["rooms"][2]["error"], "bad");
        assert_eq!(value["peers"], json!(["x", "y", "z"]));
        assert_eq!(value["trust"], json!([{}]));
        assert_eq!(value["forwards"][1]["room"], "b");
        assert_eq!(value["pending_auth"][0]["room"], "a");
        for key in ["events", "notices", "pending_forwards", "pending_outgoing"] {
            assert_eq!(value[key][0]["room"], "b");
            assert!(value["rooms"][1].get(key).is_none());
        }
        assert_eq!(aggregate(vec![])["running"], false);
    }
}
