//! Private network invitations, local policy and bounded peer admission.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::AgentNetAccept;
use crate::identity::{Identity, node_id_for_did, pubkey_from_did};

use super::card::CACHE_CAPACITY;
use super::membership::{Member, OWNER_EXPIRY, Revocation, Role};
use super::store::{SavedNetwork, Store};
use super::wire::{BodyCipher, valid_id};

const INVITE_PREFIX: &str = "agentnet1.";
const MAX_INVITE_BYTES: usize = 48 * 1024;

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Network {
    pub network_id: String,
    pub name: String,
    pub owner: String,
    secret: String,
}

impl Network {
    pub fn room(&self) -> String {
        // The secret's encoding is validated before entering an engine.
        let secret = self.secret_bytes().expect("validated agentnet secret");
        let mut digest = Sha256::new();
        digest.update(b"agentnet-room");
        digest.update(secret);
        hex::encode(digest.finalize())
    }

    fn secret_bytes(&self) -> Result<[u8; 32]> {
        B64.decode(&self.secret)?
            .try_into()
            .ok()
            .context("invalid agentnet secret length")
    }

    /// Every holder of the secret can derive it, like a vault's code.
    pub fn vault_code(&self) -> Result<String> {
        let mut code = [0; 32];
        hkdf::Hkdf::<Sha256>::new(None, &self.secret_bytes()?)
            .expand(b"agentnet/1 vault", &mut code)
            .expect("short HKDF output");
        Ok(hex::encode(code))
    }

    pub fn body_cipher(&self) -> Result<BodyCipher> {
        Ok(BodyCipher::new(&self.secret_bytes()?))
    }

    fn validate(&self) -> Result<[u8; 32]> {
        ensure!(valid_id(&self.network_id), "invalid private network ID");
        ensure!(
            !self.name.trim().is_empty() && self.name.len() <= 128,
            "private network name must contain 1–128 bytes"
        );
        pubkey_from_did(&self.owner).context("invalid network owner DID")?;
        self.secret_bytes()
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Invite {
    #[serde(flatten)]
    pub network: Network,
    pub credential: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revocation: Option<Value>,
}

impl Invite {
    pub fn same_membership(&self, other: &Self) -> bool {
        self.credential == other.credential && self.revocation == other.revocation
    }

    pub fn merge_revocation(&mut self, current: &Self, now: u64) -> Result<()> {
        let Some(previous) = &current.revocation else {
            return Ok(());
        };
        let previous = Revocation::verify(&self.network, previous.clone(), now, None)?;
        match &self.revocation {
            Some(candidate) if previous.superseded_by(candidate, &self.network.owner) => {
                Revocation::verify(&self.network, candidate.clone(), now, Some(&previous))?;
            }
            _ => self.revocation = Some(previous.wire),
        }
        Ok(())
    }

    pub fn create(signer: &Identity, name: String, now: u64) -> Result<Self> {
        let mut nonce = [0; 16];
        let mut secret = [0; 32];
        OsRng.fill_bytes(&mut nonce);
        OsRng.fill_bytes(&mut secret);
        let mut digest = Sha256::new();
        digest.update(b"agentnet/1");
        digest.update(signer.did().as_bytes());
        digest.update(name.as_bytes());
        digest.update(nonce);
        let network = Network {
            network_id: hex::encode(&digest.finalize()[..16]),
            name,
            owner: signer.did().into(),
            secret: B64.encode(secret),
        };
        network.validate()?;
        let credential = Member::issue(
            &network,
            signer,
            signer.did(),
            Role::Admin,
            now,
            OWNER_EXPIRY,
            None,
        )?;
        Ok(Self {
            network,
            credential,
            revocation: None,
        })
    }

    pub fn encode(&self) -> Result<String> {
        let encoded = B64.encode(serde_json::to_vec(self)?);
        ensure!(
            encoded.len() <= MAX_INVITE_BYTES,
            "agentnet invite exceeds size limit"
        );
        Ok(format!("{INVITE_PREFIX}{encoded}"))
    }

    pub fn decode(encoded: &str) -> Result<Self> {
        let encoded = encoded
            .strip_prefix(INVITE_PREFIX)
            .context("invalid agentnet invite prefix")?;
        ensure!(
            encoded.len() <= MAX_INVITE_BYTES,
            "agentnet invite exceeds size limit"
        );
        serde_json::from_slice(
            &B64.decode(encoded)
                .context("invalid agentnet invite encoding")?,
        )
        .map_err(|_| anyhow::anyhow!("invalid agentnet invite JSON"))
    }

    fn verify(&self, did: &str, now: u64) -> Result<(BodyCipher, Member, Option<Revocation>)> {
        let secret = self.network.validate()?;
        let member = Member::verify(&self.network, self.credential.clone(), did, now)?;
        let revocation = self
            .revocation
            .clone()
            .map(|wire| Revocation::verify(&self.network, wire, now, None))
            .transpose()?;
        Ok((BodyCipher::new(&secret), member, revocation))
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct PrivatePolicy {
    pub accept: AgentNetAccept,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
}

impl Default for PrivatePolicy {
    fn default() -> Self {
        Self {
            accept: AgentNetAccept::Members,
            allow: Vec::new(),
            deny: Vec::new(),
        }
    }
}

impl PrivatePolicy {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.allow.len() + self.deny.len() <= CACHE_CAPACITY,
            "too many private-network rules"
        );
        for did in self.allow.iter().chain(&self.deny) {
            ensure!(
                did == "*" || pubkey_from_did(did).is_ok(),
                "agentnet rules must be did:key values or *"
            );
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Hello {
    pub credential: Value,
    pub revocation: Option<Value>,
    pub request: bool,
}

pub(super) struct PrivateNetwork {
    pub network: Network,
    pub cipher: BodyCipher,
    pub local: Member,
    pub store: Arc<Store>,
    state: Mutex<PrivateState>,
}

pub(super) struct PrivateState {
    pub policy: PrivatePolicy,
    pub revocation: Option<Revocation>,
    peers: HashMap<String, Member>,
}

impl PrivateNetwork {
    pub fn new(saved: SavedNetwork, store: Arc<Store>, did: &str, now: u64) -> Result<Self> {
        let (cipher, local, revocation) = saved.invite.verify(did, now)?;
        saved.policy.validate()?;
        Ok(Self {
            network: saved.invite.network,
            cipher,
            local,
            store,
            state: Mutex::new(PrivateState {
                policy: saved.policy,
                revocation,
                peers: HashMap::new(),
            }),
        })
    }

    pub fn state(&self) -> MutexGuard<'_, PrivateState> {
        self.state.lock().expect("agentnet private membership")
    }

    pub fn local_active(&self, now: u64) -> bool {
        self.local
            .active(&self.network.owner, self.state().revocation.as_ref(), now)
    }

    pub fn hello(&self, request: bool) -> Value {
        json!({
            "credential": self.local.wire,
            "revocation": self.state().revocation.as_ref().map(|list| &list.wire),
            "request": request,
        })
    }

    pub fn invite(
        &self,
        signer: &Identity,
        did: &str,
        role: Role,
        ttl: u64,
        now: u64,
    ) -> Result<String> {
        let state = self.state();
        ensure!(
            self.local
                .active(&self.network.owner, state.revocation.as_ref(), now),
            "local membership is inactive"
        );
        ensure!(!state.did_revoked(did), "invitee DID is revoked");
        let credential = self
            .local
            .issue_for(&self.network, signer, did, role, ttl, now)?;
        Invite {
            network: self.network.clone(),
            credential,
            revocation: state.revocation.as_ref().map(|list| list.wire.clone()),
        }
        .encode()
    }

    pub fn policy(&self, policy: PrivatePolicy) -> Result<()> {
        policy.validate()?;
        self.store.edit(&self.network.network_id, |saved| {
            saved.policy = policy.clone()
        })?;
        self.state().policy = policy;
        Ok(())
    }

    pub fn revocation_for(&self, signer: &Identity, target: &str, now: u64) -> Result<Value> {
        let state = self.state();
        ensure!(
            self.local
                .active(&self.network.owner, state.revocation.as_ref(), now),
            "local membership is inactive"
        );
        Revocation::issue(
            &self.network,
            signer,
            &self.local,
            state.revocation.as_ref(),
            target,
            now,
        )
    }

    pub fn update_revocation(&self, wire: &Value, now: u64) -> Result<bool> {
        let mut state = self.state();
        if state
            .revocation
            .as_ref()
            .is_some_and(|list| !list.superseded_by(wire, &self.network.owner))
        {
            return Ok(false);
        }
        let list = Revocation::verify(&self.network, wire.clone(), now, state.revocation.as_ref())?;
        self.store.edit(&self.network.network_id, |saved| {
            saved.invite.revocation = Some(wire.clone())
        })?;
        state.revocation = Some(list);
        Ok(true)
    }
}

impl PrivateState {
    pub fn did_revoked(&self, did: &str) -> bool {
        self.revocation
            .as_ref()
            .is_some_and(|list| list.contains(did))
    }

    pub fn admits(&self, network: &Network, did: &str, now: u64) -> bool {
        self.peers
            .get(did)
            .is_some_and(|peer| peer.active(&network.owner, self.revocation.as_ref(), now))
    }

    pub fn admits_node(&self, network: &Network, node: &str, now: u64) -> bool {
        self.peers.iter().any(|(did, peer)| {
            node_id_for_did(did) == node
                && peer.active(&network.owner, self.revocation.as_ref(), now)
        })
    }

    pub fn permits_reply(&self, network: &Network, did: &str, now: u64) -> bool {
        !self.did_revoked(did)
            && self
                .peers
                .get(did)
                .is_none_or(|peer| peer.active(&network.owner, self.revocation.as_ref(), now))
    }

    pub fn verify_hello(
        &self,
        network: &Network,
        did: &str,
        wire: Value,
        now: u64,
    ) -> Result<Option<Member>> {
        if self.peers.get(did).is_some_and(|peer| peer.wire == wire) {
            ensure!(
                self.admits(network, did, now),
                "peer membership is inactive"
            );
            return Ok(None);
        }
        let member = Member::verify(network, wire, did, now)?;
        ensure!(
            member.active(&network.owner, self.revocation.as_ref(), now),
            "peer membership is inactive"
        );
        Ok(Some(member))
    }

    pub fn remember(
        &mut self,
        network: &Network,
        did: &str,
        member: Member,
        now: u64,
    ) -> Option<String> {
        let mut evicted = None;
        if let Some(cached) = self.peers.get(did) {
            if cached.issued() >= member.issued()
                && cached.active(&network.owner, self.revocation.as_ref(), now)
            {
                return None;
            }
        } else if self.peers.len() >= CACHE_CAPACITY
            && let Some(oldest) = self
                .peers
                .iter()
                .min_by_key(|(_, peer)| peer.issued())
                .map(|(did, _)| did.clone())
        {
            self.peers.remove(&oldest);
            evicted = Some(oldest);
        }
        self.peers.insert(did.into(), member);
        evicted
    }
}
