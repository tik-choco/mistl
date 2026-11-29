//! Gateway-issued tickets. They authorize registration review, not RPC.

use anyhow::{Context as _, Result, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

use super::wire;
use crate::mcp::transport::Grant;

const MAX_SAFE: u64 = 9_007_199_254_740_991;

pub fn origin_valid(origin: &str) -> bool {
    origin.len() <= 2048
        && url::Url::parse(origin).is_ok_and(|u| {
            matches!(u.scheme(), "http" | "https") && u.origin().ascii_serialization() == origin
        })
}

fn token_valid(s: &str) -> bool {
    !s.is_empty()
        && s.encode_utf16().count() <= 512
        && !s.chars().any(|c| c.is_whitespace() || c.is_ascii_control())
}

pub fn now() -> u64 {
    chrono::Utc::now().timestamp().max(0) as u64
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ticket {
    pub id: String,
    pub iss: String,
    pub aud: String,
    pub origin: String,
    /// Provider Noise static public key (base64), pinned at pairing.
    pub nk: String,
    pub actions: Vec<String>,
    pub instance: String,
    pub epoch: u64,
    pub nbf: u64,
    pub exp: u64,
    pub sig: String,
}

pub struct Context<'a> {
    pub issuer: &'a str,
    pub audience: &'a str,
    pub origin: &'a str,
    pub instance: &'a str,
    pub epoch: u64,
    pub now: u64,
    pub revoked: &'a HashSet<String>,
    /// When set, the ticket's `nk` must equal this handshake static key.
    pub noise_key: Option<&'a [u8; 32]>,
}

fn signing_bytes(label: &str, mut v: Value) -> Result<Vec<u8>> {
    v.as_object_mut()
        .context("invalid credential")?
        .remove("sig");
    wire::canonical(&json!([label, v]))
}

impl Ticket {
    fn bytes(&self) -> Result<Vec<u8>> {
        signing_bytes("mist-mcp/provider/v1", serde_json::to_value(self)?)
    }

    pub fn issue(
        ctx: &Context<'_>,
        expiry: u64,
        noise_key: &[u8; 32],
        sign: impl FnOnce(&[u8]) -> Vec<u8>,
    ) -> Result<Self> {
        let mut ticket = Self {
            id: wire::id(),
            iss: ctx.issuer.into(),
            aud: ctx.audience.into(),
            origin: ctx.origin.into(),
            nk: B64.encode(noise_key),
            actions: vec!["register".into()],
            instance: ctx.instance.into(),
            epoch: ctx.epoch,
            nbf: ctx.now,
            exp: expiry,
            sig: String::new(),
        };
        ticket.sig = B64.encode(sign(&ticket.bytes()?));
        ticket.verify(ctx)?;
        Ok(ticket)
    }

    pub fn verify(&self, ctx: &Context<'_>) -> Result<()> {
        ensure!(
            wire::is_id(&self.id)
                && token_valid(&self.iss)
                && token_valid(&self.aud)
                && token_valid(&self.instance)
                && origin_valid(&self.origin)
                && self.actions == ["register"]
                && self.epoch <= MAX_SAFE
                && self.nbf < self.exp
                && self.exp <= MAX_SAFE,
            "invalid ticket"
        );
        ensure!(
            self.iss == ctx.issuer
                && self.aud == ctx.audience
                && self.origin == ctx.origin
                && self.instance == ctx.instance
                && self.epoch == ctx.epoch
                && self.nbf <= ctx.now
                && ctx.now < self.exp
                && !ctx.revoked.contains(&self.id),
            "ticket rejected"
        );
        let nk = wire::decode_base64(&self.nk)?;
        ensure!(nk.len() == 32, "invalid ticket");
        if let Some(key) = ctx.noise_key {
            ensure!(nk.as_slice() == key.as_slice(), "ticket rejected");
        }
        let sig = wire::decode_base64(&self.sig)?;
        ensure!(
            sig.len() == 64 && crate::identity::verify(&self.iss, &self.bytes()?, &sig)?,
            "ticket rejected"
        );
        Ok(())
    }
}

pub fn catalog_digest(tools: &[Value]) -> Result<String> {
    let mut entries = tools.to_vec();
    ensure!(
        entries.iter().all(|v| v["name"].is_string()),
        "invalid catalog"
    );
    entries.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap()
            .encode_utf16()
            .cmp(b["name"].as_str().unwrap().encode_utf16())
    });
    Ok(hex::encode(Sha256::digest(wire::canonical(
        &Value::Array(entries),
    )?)))
}

/// Signed namespace approval. The gateway sends it to the provider after
/// approval; the provider presents it again when it reconnects.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NamespaceGrant {
    id: String,
    iss: String,
    aud: String,
    origin: String,
    namespace: String,
    ticket_id: String,
    actions: Vec<String>,
    catalog_digest: String,
    local_agent_allowed: bool,
    instance: String,
    epoch: u64,
    nbf: u64,
    exp: u64,
    sig: String,
}

impl NamespaceGrant {
    fn bytes(&self) -> Result<Vec<u8>> {
        signing_bytes("mist-mcp/namespace-grant/v1", serde_json::to_value(self)?)
    }
    pub fn issue(
        ticket: &Ticket,
        namespace: &str,
        digest: &str,
        grant: Grant,
        ctx: &Context<'_>,
        sign: impl FnOnce(&[u8]) -> Vec<u8>,
    ) -> Result<Self> {
        let actions = [
            (grant.read, "read"),
            (grant.write, "write"),
            (grant.destructive, "destructive"),
        ]
        .into_iter()
        .filter(|(allowed, _)| *allowed)
        .map(|(_, action)| action.into())
        .collect();
        let mut result = Self {
            id: wire::id(),
            iss: ticket.iss.clone(),
            aud: ticket.aud.clone(),
            origin: ticket.origin.clone(),
            namespace: namespace.into(),
            ticket_id: ticket.id.clone(),
            actions,
            catalog_digest: digest.into(),
            local_agent_allowed: true,
            instance: ticket.instance.clone(),
            epoch: ticket.epoch,
            nbf: ctx.now,
            exp: ticket.exp,
            sig: String::new(),
        };
        result.sig = B64.encode(sign(&result.bytes()?));
        result.verify(ticket, namespace, digest, ctx)?;
        Ok(result)
    }
    pub fn verify(
        &self,
        ticket: &Ticket,
        namespace: &str,
        digest: &str,
        ctx: &Context<'_>,
    ) -> Result<Grant> {
        ticket.verify(ctx)?;
        ensure!(
            wire::is_id(&self.id)
                && self.iss == ticket.iss
                && self.aud == ticket.aud
                && self.origin == ticket.origin
                && self.instance == ticket.instance
                && self.epoch == ticket.epoch
                && self.ticket_id == ticket.id
                && self.namespace == namespace
                && crate::mcp::registry::namespace_valid(namespace)
                && self.catalog_digest == digest
                && digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                && self.local_agent_allowed
                && self.nbf <= ctx.now
                && ctx.now < self.exp
                && self.exp <= ticket.exp
                && !ctx.revoked.contains(&self.id),
            "invalid namespace grant"
        );
        let actions: HashSet<_> = self.actions.iter().map(String::as_str).collect();
        ensure!(
            !actions.is_empty()
                && actions.len() == self.actions.len()
                && actions
                    .iter()
                    .all(|a| matches!(*a, "read" | "write" | "destructive")),
            "invalid grant actions"
        );
        let sig = wire::decode_base64(&self.sig)?;
        ensure!(
            sig.len() == 64 && crate::identity::verify(&self.iss, &self.bytes()?, &sig)?,
            "invalid namespace grant signature"
        );
        Ok(Grant {
            read: actions.contains("read"),
            write: actions.contains("write"),
            destructive: actions.contains("destructive"),
        })
    }
}
