//! Private room credentials, policy and revocation snapshots at rest.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::private::{Invite, PrivatePolicy};
use super::wire::BodyCipher;

const FILE: &str = "agentnet-networks.json";

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct SavedNetwork {
    pub invite: Invite,
    #[serde(default)]
    pub policy: PrivatePolicy,
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct Saved {
    networks: BTreeMap<String, SavedNetwork>,
}

pub(super) struct Store {
    path: PathBuf,
    saved: Mutex<Saved>,
}

impl Store {
    pub fn saved_cipher(dir: &Path, net: &str) -> Result<Option<BodyCipher>> {
        let saved: Saved = crate::statefile::read(dir, FILE)?;
        saved
            .networks
            .get(net)
            .map(|saved| saved.invite.network.body_cipher())
            .transpose()
    }

    pub fn load(dir: PathBuf) -> Result<Self> {
        let path = dir.join(FILE);
        crate::statefile::restrict_existing(&path);
        let saved = crate::statefile::read(&dir, FILE)?;
        Ok(Self {
            path,
            saved: Mutex::new(saved),
        })
    }

    pub fn get(&self, net: &str) -> Option<SavedNetwork> {
        self.saved
            .lock()
            .expect("agentnet state")
            .networks
            .get(net)
            .cloned()
    }

    pub fn list(&self) -> Vec<SavedNetwork> {
        self.saved
            .lock()
            .expect("agentnet state")
            .networks
            .values()
            .cloned()
            .collect()
    }

    fn update(&self, change: impl FnOnce(&mut Saved) -> Result<()>) -> Result<()> {
        let mut saved = self.saved.lock().expect("agentnet state");
        let mut next = saved.clone();
        change(&mut next)?;
        crate::statefile::write_private(&self.path, &serde_json::to_vec_pretty(&next)?)?;
        *saved = next;
        Ok(())
    }

    pub fn insert(&self, network: SavedNetwork) -> Result<()> {
        self.update(|state| {
            let net = network.invite.network.network_id.clone();
            ensure!(
                !state.networks.contains_key(&net),
                "agentnet network already saved"
            );
            state.networks.insert(net, network);
            Ok(())
        })
    }

    pub fn edit(&self, net: &str, change: impl FnOnce(&mut SavedNetwork)) -> Result<()> {
        self.update(|state| {
            change(
                state
                    .networks
                    .get_mut(net)
                    .context("unknown private agentnet network")?,
            );
            Ok(())
        })
    }

    pub fn remove(&self, net: &str) -> Result<()> {
        self.update(|state| {
            state
                .networks
                .remove(net)
                .context("unknown private agentnet network")?;
            Ok(())
        })
    }
}
