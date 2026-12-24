use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::Principal;

pub const MAX_ENTRIES: usize = 1024;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Service {
    #[default]
    Ai,
    Escrow,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    #[default]
    Infer,
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    #[default]
    Open,
    Allowlist,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Period {
    #[default]
    Day,
    Month,
    Total,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Rule {
    pub subject: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub note: Option<String>,
}

impl Rule {
    pub fn active(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_none_or(|expiry| expiry > now)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Limits {
    pub period: Period,
    pub max_requests: Option<u64>,
    pub max_output_chars: Option<u64>,
    pub max_stored_bytes: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct LimitOverride {
    pub subject: String,
    pub limits: Limits,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ServicePolicy {
    pub mode: AccessMode,
    pub allow: Vec<Rule>,
    pub deny: Vec<Rule>,
    pub limits: Limits,
    pub overrides: Vec<LimitOverride>,
    pub issuers: Vec<String>,
}

impl ServicePolicy {
    pub fn denied(&self, principal: &Principal, now: DateTime<Utc>) -> bool {
        self.deny.iter().any(|r| {
            r.active(now)
                && (subject_matches(&r.subject, principal)
                    || principal
                        .chain_dids
                        .iter()
                        .any(|did| did_matches(&r.subject, did)))
        })
    }

    pub fn explicitly_allowed(&self, principal: &Principal, now: DateTime<Utc>) -> bool {
        principal.did.is_some()
            && self
                .allow
                .iter()
                .any(|r| r.active(now) && self.subject_allows(&r.subject, principal))
    }

    pub fn access_allowed(&self, principal: &Principal, now: DateTime<Utc>) -> bool {
        // Capability grants can be considered after explicit allows, before open mode.
        !self.denied(principal, now)
            && (self.explicitly_allowed(principal, now) || self.mode == AccessMode::Open)
    }

    pub fn limits_for(&self, principal: &Principal) -> &Limits {
        self.person_override(principal)
            .or_else(|| self.leaf_override(principal))
            .map_or(&self.limits, |r| &r.limits)
    }

    pub(super) fn person_override(&self, principal: &Principal) -> Option<&LimitOverride> {
        self.overrides
            .iter()
            .find(|r| principal.person.as_ref() == Some(&r.subject))
    }

    fn leaf_override(&self, principal: &Principal) -> Option<&LimitOverride> {
        self.overrides
            .iter()
            .find(|r| subject_matches(&r.subject, principal))
    }

    pub(super) fn account_for(&self, principal: &Principal) -> String {
        if let Some(person) = &principal.person
            && (self.person_override(principal).is_some()
                || self.leaf_override(principal).is_none())
        {
            return format!("node:{}", crate::identity::node_id_for_did(person));
        }
        principal.account()
    }

    fn subject_allows(&self, subject: &str, principal: &Principal) -> bool {
        subject_matches(subject, principal)
            || principal
                .person
                .as_deref()
                .is_some_and(|did| did_matches(subject, did))
    }

    fn validate(&self) -> Result<()> {
        for rules in [&self.allow, &self.deny] {
            ensure!(
                rules.len() <= MAX_ENTRIES,
                "too many policy rules (maximum {MAX_ENTRIES})"
            );
            for rule in rules {
                validate_subject(&rule.subject)?;
                ensure!(
                    rule.note.as_ref().is_none_or(|n| n.chars().count() <= 200),
                    "note exceeds 200 characters"
                );
            }
        }
        ensure!(
            self.overrides.len() <= MAX_ENTRIES,
            "too many limit overrides"
        );
        ensure!(
            self.issuers.len() <= MAX_ENTRIES,
            "too many capability issuers"
        );
        for entry in &self.overrides {
            validate_subject(&entry.subject)?;
        }
        for issuer in &self.issuers {
            crate::identity::pubkey_from_did(issuer)?;
        }
        Ok(())
    }

    fn prune(&mut self, now: DateTime<Utc>) {
        self.allow.retain(|r| r.active(now));
        self.deny.retain(|r| r.active(now));
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ApiPolicy {
    pub require_token: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Policy {
    pub ai: ServicePolicy,
    pub escrow: ServicePolicy,
    pub api: ApiPolicy,
}

impl Policy {
    /// Stands in for a policy that exists but cannot be used: nobody is
    /// allowed and the API needs a token.
    pub fn locked() -> Self {
        let closed = ServicePolicy {
            mode: AccessMode::Allowlist,
            ..ServicePolicy::default()
        };
        Self {
            ai: closed.clone(),
            escrow: closed,
            api: ApiPolicy {
                require_token: true,
            },
        }
    }

    pub fn service(&self, service: Service) -> &ServicePolicy {
        match service {
            Service::Ai => &self.ai,
            Service::Escrow => &self.escrow,
        }
    }

    pub fn service_mut(&mut self, service: Service) -> &mut ServicePolicy {
        match service {
            Service::Ai => &mut self.ai,
            Service::Escrow => &mut self.escrow,
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.ai.validate()?;
        self.escrow.validate()
    }

    pub fn prune(&mut self, now: DateTime<Utc>) {
        self.ai.prune(now);
        self.escrow.prune(now);
    }
}

fn subject_matches(subject: &str, principal: &Principal) -> bool {
    // A rule with either node id of an authenticated peer holds for it, so a
    // deny survives the peer switching to its other id.
    subject == principal.node
        || principal
            .did
            .as_deref()
            .is_some_and(|did| did_matches(subject, did))
}

fn did_matches(subject: &str, did: &str) -> bool {
    did == subject || crate::identity::did_has_node_id(did, subject)
}

pub fn validate_subject(subject: &str) -> Result<()> {
    if crate::identity::is_node_id(subject) {
        return Ok(());
    }
    crate::identity::pubkey_from_did(subject)
        .map(|_| ())
        .map_err(|_| {
            anyhow::anyhow!(
                "subject must be a node id (16 lowercase hex, or k1 and 32 lowercase hex) or an Ed25519 did:key"
            )
        })
}
