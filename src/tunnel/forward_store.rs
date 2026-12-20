//! Approved forwards are stored in one JSON array, keyed by room and target.
//! Graph grants and graph-managed forwards have their own per-room file.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::tunnel::controller::{Direction, ForwardSpec, Proto};

/// A persisted forward definition. Stored with primitive fields so the
/// controller enums don't need serde derives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedForward {
    /// Missing on pre-multi-room entries and in room-specific graph files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    /// "serve" or "connect".
    pub direction: String,
    /// "tcp" or "udp".
    pub proto: String,
    pub addr: String,
    pub listen_port: i32,
    pub target: String,
    /// Who created the forward. Absent in files written before this field
    /// existed, which then load as [`ForwardOrigin::Remote`] (see there).
    #[serde(default)]
    pub origin: ForwardOrigin,
}

/// Provenance of a persisted forward, consulted by the config-driven
/// auto-approve layer (`session::ConfiguredAuthorizer`) so that a serve
/// forward a *remote* peer created through a graph grant is never
/// auto-approved by `auto_accept`/`allow_peers`.
///
/// The `Default` is deliberately `Remote` (fail closed): an old file has no
/// marker and we cannot tell who created the entry, and the only cost of
/// guessing wrong in this direction is that the owner's own pre-existing
/// graph forward goes through the human approval queue once (and can then
/// be remembered in the trust store, which still takes precedence). Guessing
/// `Local` would silently keep auto-approving anything a remote grant holder
/// had already planted. Code that creates forwards on behalf of the local
/// user sets `Local` explicitly (see [`PersistedForward::from_spec`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForwardOrigin {
    Local,
    #[default]
    Remote,
}

impl PersistedForward {
    pub fn from_spec(spec: &ForwardSpec) -> Self {
        let direction = match spec.direction {
            Direction::Serve => "serve",
            Direction::Connect => "connect",
        };
        Self {
            room: None,
            direction: direction.to_string(),
            proto: spec.proto.as_str().to_string(),
            addr: spec.addr.clone(),
            listen_port: spec.listen_port,
            target: spec.target.clone(),
            origin: ForwardOrigin::Local,
        }
    }

    pub fn with_origin(mut self, origin: ForwardOrigin) -> Self {
        self.origin = origin;
        self
    }

    pub fn to_spec(&self) -> Result<ForwardSpec> {
        let direction = match self.direction.as_str() {
            "serve" => Direction::Serve,
            "connect" => Direction::Connect,
            other => anyhow::bail!("unknown direction: {}", other),
        };
        Ok(ForwardSpec {
            direction,
            proto: Proto::from_name(&self.proto)?,
            addr: self.addr.clone(),
            listen_port: self.listen_port,
            target: self.target.clone(),
        })
    }
}

/// Persists approved forward definitions so they are re-established on the next
/// launch. Clones share the same lock, including during disk writes.
#[derive(Debug, Clone)]
pub struct ForwardStore {
    path: PathBuf,
    entries: Arc<RwLock<Vec<PersistedForward>>>,
}

impl ForwardStore {
    pub async fn shared() -> Result<&'static Self> {
        static STORE: tokio::sync::OnceCell<ForwardStore> = tokio::sync::OnceCell::const_new();
        STORE
            .get_or_try_init(|| Self::load(default_forward_store_path()))
            .await
    }

    pub async fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let entries = match tokio::fs::read_to_string(&path).await {
            Ok(text) => serde_json::from_str::<Vec<PersistedForward>>(&text)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            path,
            entries: Arc::new(RwLock::new(entries)),
        })
    }

    pub async fn list(&self, room: &str) -> Vec<PersistedForward> {
        self.entries
            .read()
            .await
            .iter()
            .filter(|e| e.room.as_deref() == Some(room))
            .cloned()
            .collect()
    }

    /// A tagged entry already in the primary wins over a legacy duplicate.
    pub async fn stamp_legacy(&self, primary: &str) -> Result<()> {
        let mut entries = self.entries.write().await;
        if entries.iter().all(|e| e.room.is_some()) {
            return Ok(());
        }
        let mut next: Vec<_> = entries
            .iter()
            .filter(|e| e.room.is_some())
            .cloned()
            .collect();
        for entry in entries.iter().filter(|e| e.room.is_none()) {
            if !next
                .iter()
                .any(|e| e.room.as_deref() == Some(primary) && e.target == entry.target)
            {
                let mut entry = entry.clone();
                entry.room = Some(primary.into());
                next.push(entry);
            }
        }
        self.persist(&next)?;
        *entries = next;
        Ok(())
    }

    pub async fn add(&self, room: &str, spec: &ForwardSpec) -> Result<()> {
        let mut entries = self.entries.write().await;
        let mut entry = PersistedForward::from_spec(spec);
        entry.room = Some(room.into());
        entries.retain(|e| e.room != entry.room || e.target != entry.target);
        entries.push(entry);
        self.persist(&entries)
    }

    pub async fn remove(&self, room: &str, target: &str) -> Result<bool> {
        let mut entries = self.entries.write().await;
        let before = entries.len();
        entries.retain(|e| e.room.as_deref() != Some(room) || e.target != target);
        if entries.len() == before {
            return Ok(false);
        }
        self.persist(&entries)?;
        Ok(true)
    }

    /// A live controller has the latest specs, even if a recent save
    /// failed. While stopped use the saved primary's definitions instead.
    /// Graph-managed forwards are in a separate file and never move.
    pub async fn move_primary(
        &self,
        old: &str,
        new: &str,
        live: Option<&[ForwardSpec]>,
    ) -> Result<()> {
        let mut entries = self.entries.write().await;
        let moving: Vec<_> = match live {
            Some(specs) => specs.iter().map(PersistedForward::from_spec).collect(),
            None => entries
                .iter()
                .filter(|e| e.room.as_deref() == Some(old))
                .cloned()
                .collect(),
        };
        if moving.is_empty() {
            return Ok(());
        }
        let mut next = entries.clone();
        for mut entry in moving {
            next.retain(|e| {
                e.target != entry.target || ![Some(old), Some(new)].contains(&e.room.as_deref())
            });
            entry.room = Some(new.into());
            next.push(entry);
        }
        self.persist(&next)?;
        *entries = next;
        Ok(())
    }

    fn persist(&self, entries: &[PersistedForward]) -> Result<()> {
        let text = serde_json::to_string_pretty(entries)?;
        crate::statefile::write_private(&self.path, text.as_bytes())
    }
}

/// Default location for the persisted forward list:
/// `crate::config::data_dir()/tunnel/forwards.json`. Upstream `p2p` resolved
/// `$P2P_CONFIG_DIR` (falling back to `%APPDATA%`/`$HOME/.config`) and joined
/// `p2p/forwards.json`; mistl instead reuses the daemon's own per-user data
/// directory so tunnel state lives alongside the rest of mistl's state
/// (keys, blocks, relay wirelogs) rather than in a separate app folder.
///
/// Kept infallible (`-> PathBuf`, not `-> Result<PathBuf>`) so callers don't
/// change: if `data_dir()` fails (e.g. the platform's home directory can't
/// be resolved), this falls back to a relative `./tunnel/forwards.json` and
/// logs a warning rather than propagating the error, matching upstream's
/// own "always returns something" contract for this helper.
pub fn default_forward_store_path() -> PathBuf {
    match crate::config::data_dir() {
        Ok(dir) => dir.join("tunnel").join("forwards.json"),
        Err(err) => {
            tracing::warn!(
                "could not resolve data dir for forward store ({}); using ./tunnel/forwards.json",
                err
            );
            PathBuf::from("./tunnel").join("forwards.json")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ForwardSpec {
        ForwardSpec {
            direction: Direction::Connect,
            proto: Proto::Tcp,
            addr: String::new(),
            listen_port: 8080,
            target: "tcp:127.0.0.1:80".into(),
        }
    }

    #[tokio::test]
    async fn round_trips_specs_through_disk() {
        let dir = std::env::temp_dir().join(format!("mistl-tunnel-fwd-{}", uuid::Uuid::new_v4()));
        let path = dir.join("forwards.json");

        let store = ForwardStore::load(&path).await.unwrap();
        store.add("a", &spec()).await.unwrap();

        let reloaded = ForwardStore::load(&path).await.unwrap();
        let entries = reloaded.list("a").await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].to_spec().unwrap(), spec());

        assert!(reloaded.remove("a", "tcp:127.0.0.1:80").await.unwrap());
        assert!(
            ForwardStore::load(&path)
                .await
                .unwrap()
                .list("a")
                .await
                .is_empty()
        );

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn add_is_idempotent_per_target() {
        let dir = std::env::temp_dir().join(format!("mistl-tunnel-fwd-{}", uuid::Uuid::new_v4()));
        let path = dir.join("forwards.json");
        let store = ForwardStore::load(&path).await.unwrap();
        store.add("a", &spec()).await.unwrap();
        store.add("a", &spec()).await.unwrap();
        assert_eq!(store.list("a").await.len(), 1);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn legacy_entries_without_origin_load_as_remote() {
        let dir = std::env::temp_dir().join(format!("mistl-tunnel-fwd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("forwards.json");
        std::fs::write(
            &path,
            r#"[{"direction":"connect","proto":"tcp","addr":"","listen_port":8080,"target":"tcp:1"}]"#,
        )
        .unwrap();
        let store = ForwardStore::load(&path).await.unwrap();
        assert!(store.list("a").await.is_empty());
        store.stamp_legacy("a").await.unwrap();
        store.stamp_legacy("b").await.unwrap();
        assert!(store.list("b").await.is_empty());
        assert_eq!(store.list("a").await[0].origin, ForwardOrigin::Remote);
        // Entries created through `from_spec` are local and round-trip.
        store.add("a", &spec()).await.unwrap();
        let reloaded = ForwardStore::load(&path).await.unwrap();
        assert_eq!(reloaded.list("a").await[1].origin, ForwardOrigin::Local);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn same_target_in_several_rooms_moves_and_merges_without_data_loss() {
        let dir = std::env::temp_dir().join(format!("mistl-fwd-{}", uuid::Uuid::new_v4()));
        let path = dir.join("forwards.json");
        let store = ForwardStore::load(&path).await.unwrap();
        let live = spec();
        let stale = ForwardSpec {
            listen_port: 8081,
            ..spec()
        };
        let other = ForwardSpec {
            target: "tcp:90".into(),
            listen_port: 8090,
            ..spec()
        };
        store.add("a", &live).await.unwrap();
        store.add("b", &stale).await.unwrap();
        store.add("b", &other).await.unwrap();
        store.add("c", &live).await.unwrap();
        assert!(store.remove("c", &live.target).await.unwrap());
        assert_eq!(store.list("a").await.len(), 1);
        assert_eq!(store.list("b").await.len(), 2);
        store
            .move_primary("a", "b", Some(std::slice::from_ref(&live)))
            .await
            .unwrap();
        let saved = ForwardStore::load(&path).await.unwrap();
        assert!(saved.list("a").await.is_empty());
        let specs: Vec<_> = saved
            .list("b")
            .await
            .iter()
            .map(|e| e.to_spec().unwrap())
            .collect();
        assert_eq!(specs, [other, live]);
        saved.move_primary("b", "d", None).await.unwrap();
        assert!(saved.list("b").await.is_empty());
        assert_eq!(saved.list("d").await.len(), 2);
        #[derive(Deserialize)]
        struct OldForward {
            direction: String,
            proto: String,
            addr: String,
            listen_port: i32,
            target: String,
            origin: ForwardOrigin,
        }
        let old: Vec<OldForward> = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(old.len(), 2);
        let row = &old[1];
        assert_eq!(
            (
                &*row.direction,
                &*row.proto,
                &*row.addr,
                row.listen_port,
                &*row.target,
                row.origin
            ),
            (
                "connect",
                "tcp",
                "",
                8080,
                &*spec().target,
                ForwardOrigin::Local
            )
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
