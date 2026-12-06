//! Owner-rooted membership and signed revocation snapshots.

use std::collections::BTreeSet;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::identity::{Identity, pubkey_from_did};
use crate::wiresign::{sign_wire_from, verify_wire_from};

use super::private::Network;
use super::wire::{MAX_SKEW_MS, did_shape, fresh_id, valid_id};

const CREDENTIAL_TAG: &str = "mistl-agentnet-credential-v1";
const REVOCATION_TAG: &str = "mistl-agentnet-revocation-v1";
const MAX_REVOKED: usize = 512;

pub(super) const DEFAULT_TTL: u64 = 30 * 24 * 60 * 60;
pub(super) const MAX_TTL: u64 = 365 * 24 * 60 * 60;
pub(super) const OWNER_EXPIRY: u64 = 253_402_300_799_999;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Role {
    #[default]
    Member,
    Admin,
}

#[derive(Clone, Deserialize)]
struct Claim {
    issuer: String,
    member_did: String,
    role: Role,
    exp: u64,
    iat: u64,
    id: String,
}

pub(super) struct Member {
    claim: Claim,
    delegation: Option<Claim>,
    pub wire: Value,
}

impl Member {
    pub fn issue(
        network: &Network,
        signer: &Identity,
        member_did: &str,
        role: Role,
        iat: u64,
        exp: u64,
        delegation: Option<&Value>,
    ) -> Result<Value> {
        pubkey_from_did(member_did).context("invalid invitee DID")?;
        let mut wire = json!({
            "t": CREDENTIAL_TAG, "net": network.network_id, "name": network.name,
            "room": network.room(), "issuer": signer.did(), "member_did": member_did,
            "role": role, "exp": exp, "iat": iat, "id": fresh_id(),
        });
        if let Some(delegation) = delegation {
            wire["delegation"] = delegation.clone();
        }
        sign_wire_from(&mut wire, signer, "issuer")?;
        Ok(wire)
    }

    pub fn verify(network: &Network, wire: Value, expected: &str, now: u64) -> Result<Self> {
        fn verify_claim(network: &Network, wire: &Value, now: u64) -> Result<Claim> {
            let claim = Claim::deserialize(wire).context("invalid membership credential")?;
            ensure!(
                wire["t"] == CREDENTIAL_TAG
                    && wire["net"] == network.network_id
                    && wire["name"] == network.name
                    && wire["room"] == network.room()
                    && did_shape(&claim.member_did)
                    && valid_id(&claim.id)
                    && now < claim.exp
                    && claim.iat < claim.exp
                    && claim.iat <= now.saturating_add(MAX_SKEW_MS),
                "invalid or expired membership credential"
            );
            ensure!(
                verify_wire_from(wire, "issuer")?,
                "invalid membership signature"
            );
            Ok(claim)
        }

        let claim = verify_claim(network, &wire, now)?;
        ensure!(
            claim.member_did == expected,
            "credential is for another DID"
        );
        let delegation = if claim.issuer == network.owner {
            ensure!(wire.get("delegation").is_none(), "unexpected delegation");
            None
        } else {
            let parent = wire.get("delegation").context("missing admin delegation")?;
            ensure!(
                parent["issuer"] == network.owner
                    && parent.get("delegation").is_none()
                    && claim.role == Role::Member
                    && expected != network.owner,
                "invalid admin delegation"
            );
            let admin = verify_claim(network, parent, now)?;
            ensure!(
                admin.role == Role::Admin
                    && admin.member_did == claim.issuer
                    && claim.iat >= admin.iat
                    && claim.exp <= admin.exp,
                "invalid delegated membership credential"
            );
            Some(admin)
        };
        Ok(Self {
            claim,
            delegation,
            wire,
        })
    }

    pub fn role(&self) -> Role {
        self.claim.role
    }

    pub fn expiry(&self) -> u64 {
        self.claim.exp
    }

    pub fn issued(&self) -> (u64, &str) {
        (self.claim.iat, &self.claim.id)
    }

    pub fn active(&self, owner: &str, revocation: Option<&Revocation>, now: u64) -> bool {
        self.expiry() > now
            && revocation.is_none_or(|list| {
                [&self.claim]
                    .into_iter()
                    .chain(self.delegation.iter())
                    .all(|claim| {
                        claim.member_did == owner
                            || (!list.contains(&claim.id) && !list.contains(&claim.member_did))
                    })
            })
    }

    pub fn issue_for(
        &self,
        network: &Network,
        signer: &Identity,
        did: &str,
        role: Role,
        ttl: u64,
        now: u64,
    ) -> Result<Value> {
        let owner = signer.did() == network.owner;
        ensure!(
            self.role() == Role::Admin,
            "only the owner or an admin can invite"
        );
        ensure!(
            owner || role == Role::Member,
            "only the owner can invite an admin"
        );
        ensure!(
            (1..=MAX_TTL).contains(&ttl),
            "invite TTL must be 1–{MAX_TTL} seconds"
        );
        let iat = now.max(self.claim.iat);
        let exp = now + ttl * 1000;
        ensure!(
            exp <= self.expiry() && exp > iat,
            "invite outlives the issuer credential"
        );
        Self::issue(
            network,
            signer,
            did,
            role,
            iat,
            exp,
            (!owner).then_some(&self.wire),
        )
    }
}

#[derive(Deserialize)]
struct Revision {
    net: String,
    issuer: String,
    version: u64,
    revoked: BTreeSet<String>,
    ts: u64,
}

pub(super) struct Revocation {
    revision: Revision,
    pub wire: Value,
}

impl Revocation {
    pub fn issue(
        network: &Network,
        signer: &Identity,
        member: &Member,
        previous: Option<&Self>,
        target: &str,
        now: u64,
    ) -> Result<Value> {
        ensure!(
            member.role() == Role::Admin,
            "only the owner or an admin can revoke"
        );
        let mut revoked = previous.map_or_else(BTreeSet::new, |list| list.revision.revoked.clone());
        ensure!(
            revoked.insert(target.into()),
            "membership is already revoked"
        );
        let version = previous
            .map_or(0, |list| list.revision.version)
            .checked_add(1)
            .context("revocation version exhausted")?;
        let mut wire = json!({
            "t": REVOCATION_TAG, "net": network.network_id, "issuer": signer.did(),
            "version": version, "revoked": revoked, "ts": now,
        });
        if signer.did() != network.owner {
            wire["delegation"] = member.wire.clone();
        }
        sign_wire_from(&mut wire, signer, "issuer")?;
        Ok(wire)
    }

    pub fn verify(
        network: &Network,
        wire: Value,
        now: u64,
        current: Option<&Self>,
    ) -> Result<Self> {
        let revision = Revision::deserialize(&wire).context("invalid revocation list")?;
        ensure!(
            wire["t"] == REVOCATION_TAG
                && revision.net == network.network_id
                && revision.version > 0
                && revision.ts <= now.saturating_add(MAX_SKEW_MS)
                && revision.revoked.len() <= MAX_REVOKED
                && !revision.revoked.contains(&network.owner)
                && revision
                    .revoked
                    .iter()
                    .all(|entry| valid_id(entry) || pubkey_from_did(entry).is_ok()),
            "invalid revocation list"
        );
        ensure!(
            verify_wire_from(&wire, "issuer")?,
            "invalid revocation signature"
        );
        let list = Self { revision, wire };
        if list.revision.issuer == network.owner {
            ensure!(
                list.wire.get("delegation").is_none(),
                "unexpected revocation delegation"
            );
        } else {
            let admin = Member::verify(
                network,
                list.wire["delegation"].clone(),
                &list.revision.issuer,
                list.revision.ts,
            )?;
            ensure!(
                admin.role() == Role::Admin
                    && admin.claim.iat <= list.revision.ts
                    && admin.active(&network.owner, current, list.revision.ts)
                    && admin.active(&network.owner, Some(&list), list.revision.ts),
                "invalid or revoked revocation authority"
            );
        }
        Ok(list)
    }

    pub fn contains(&self, target: &str) -> bool {
        self.revision.revoked.contains(target)
    }

    pub fn superseded_by(&self, candidate: &Value, owner: &str) -> bool {
        let rank = |wire: &Value| {
            (
                wire["version"].as_u64().unwrap_or(0),
                wire["issuer"] == owner,
            )
        };
        rank(candidate)
            .cmp(&rank(&self.wire))
            .then_with(|| {
                candidate["signature"]
                    .as_str()
                    .cmp(&self.wire["signature"].as_str())
            })
            .is_gt()
    }
}
