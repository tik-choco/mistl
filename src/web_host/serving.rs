//! Which blocks this node hands out in the web room.
//!
//! The block store is shared by every feature, so being asked in
//! `mistl-web-v1` is not a reason to serve a block. Only blocks of site
//! versions this node published or installed are: the site manifest, its
//! files, and their chunks. Everything else is answered as "not held".
//!
//! This covers mistl's own store in this one room. Other rooms, and blocks in
//! mistlib's separate process-wide cache, are not decided here.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use tokio::sync::OnceCell;

use super::host::load_local_manifest;
use super::site;
use super::state::version_cids;
use crate::storage::Store;

/// One site version. Its CIDs are read from local blocks once, on first use.
struct Version {
    manifest: String,
    cids: OnceCell<HashSet<String>>,
}

impl Version {
    async fn cids(&self, store: &Store) -> &HashSet<String> {
        self.cids
            .get_or_init(|| async {
                // Superseded versions are unpinned, so parts may be gone:
                // whatever cannot be read is simply not listed.
                let manifest = load_local_manifest(store, &self.manifest, site::MAX_SITE_BYTES)
                    .await
                    .ok();
                let mut cids = version_cids(&self.manifest, manifest.as_ref());
                for root in cids.clone() {
                    if let Ok(Some(file)) = store.local_file(&root).await {
                        cids.extend(file.chunks);
                    }
                }
                cids
            })
            .await
    }
}

/// Servable versions by site id.
#[derive(Default)]
pub(super) struct Serving {
    sites: RwLock<HashMap<String, Vec<Arc<Version>>>>,
}

impl Serving {
    /// Replace the versions served for `site` (manifest CIDs, the installed
    /// one first). CIDs already read are kept for the others only: a version
    /// installed again may have been read while its blocks were gone.
    pub fn set(&self, site: &str, manifests: impl IntoIterator<Item = String>) {
        let mut sites = self.sites.write().expect("web serving lock poisoned");
        let old = sites.remove(site).unwrap_or_default();
        let versions = manifests
            .into_iter()
            .enumerate()
            .map(|(i, manifest)| {
                let known = old.iter().find(|v| i > 0 && v.manifest == manifest);
                known.cloned().unwrap_or_else(|| {
                    Arc::new(Version {
                        manifest,
                        cids: OnceCell::new(),
                    })
                })
            })
            .collect();
        sites.insert(site.to_string(), versions);
    }

    pub fn remove(&self, site: &str) {
        self.sites
            .write()
            .expect("web serving lock poisoned")
            .remove(site);
    }

    fn versions(&self) -> Vec<Arc<Version>> {
        let sites = self.sites.read().expect("web serving lock poisoned");
        sites.values().flatten().cloned().collect()
    }

    /// Whether `cid` belongs to a servable version.
    pub async fn allows(&self, store: &Store, cid: &str) -> bool {
        let versions = self.versions();
        // Versions already read first, so one still loading delays nothing.
        if versions
            .iter()
            .any(|v| v.cids.get().is_some_and(|cids| cids.contains(cid)))
        {
            return true;
        }
        for version in versions.iter().filter(|v| v.cids.get().is_none()) {
            if version.cids(store).await.contains(cid) {
                return true;
            }
        }
        false
    }

    /// Read every version's CIDs now rather than on the first request.
    pub async fn warm(&self, store: &Store) {
        for version in self.versions() {
            version.cids(store).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_host::publish::MANIFEST_NAME;
    use crate::web_host::site::{FileEntry, Manifest};

    async fn add_site(store: &Store, html: Vec<u8>) -> (String, Vec<String>) {
        let size = html.len() as u64;
        let cid = store.put("index.html", html).await.unwrap();
        let files = vec![FileEntry {
            p: "index.html".into(),
            cid: cid.clone(),
            size,
        }];
        let manifest = Manifest::new("g", "index.html", false, false, true, files);
        let root = store.put(MANIFEST_NAME, manifest.to_bytes()).await.unwrap();
        let mut all = vec![root.clone(), cid];
        for c in all.clone() {
            all.extend(store.local_file(&c).await.unwrap().unwrap().chunks);
        }
        (root, all)
    }

    async fn allowed(serving: &Serving, store: &Store, cids: &[String]) -> Vec<bool> {
        let mut out = Vec::new();
        for cid in cids {
            out.push(serving.allows(store, cid).await);
        }
        out
    }

    #[tokio::test]
    async fn only_blocks_of_served_versions_are_allowed() {
        let dir = std::env::temp_dir().join(format!("mistl-web-{:016x}", rand::random::<u64>()));
        let store = Store::open_for_test(dir.clone()).await.unwrap();

        // Two chunks in the file, so chunks beyond the first are covered too.
        let mut big = vec![b'a'; 1024 * 1024];
        big.extend([b'b'; 10]);
        let (v1, v1_cids) = add_site(&store, big).await;
        let (v2, v2_cids) = add_site(&store, b"<p>v2</p>".to_vec()).await;
        assert_eq!(v1_cids.len(), 5);
        let private = store.put("diary.txt", b"private".to_vec()).await.unwrap();
        let mut private_cids = vec![private.clone()];
        private_cids.extend(store.local_file(&private).await.unwrap().unwrap().chunks);

        let serving = Serving::default();
        assert!(!serving.allows(&store, &v1).await);

        serving.set("site", [v1.clone()]);
        assert_eq!(allowed(&serving, &store, &v1_cids).await, [true; 5]);
        assert_eq!(allowed(&serving, &store, &private_cids).await, [false; 2]);
        assert!(!serving.allows(&store, &v2).await);

        // An update keeps serving the version peers may still be fetching.
        serving.set("site", [v2, v1]);
        serving.warm(&store).await;
        assert_eq!(allowed(&serving, &store, &v1_cids).await, [true; 5]);
        assert_eq!(allowed(&serving, &store, &v2_cids).await, [true; 4]);
        assert_eq!(allowed(&serving, &store, &private_cids).await, [false; 2]);

        serving.remove("site");
        assert_eq!(allowed(&serving, &store, &v1_cids).await, [false; 5]);

        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }
}
