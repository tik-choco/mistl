//! Grant storage, presentation, and local commands.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration as StdDuration, Instant};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use mist_auth::grant::{self, Context, Grant, IssueParams, Purpose, Relationship, UsageLimit};
use mist_auth::state::{DeviceKind, StateStore};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::capability::{exact_slot, signed_for, stopped, valid_id};
use super::{Limits, PersonCheck, Principal, STORE, Service, Store, field, optional_field};
use crate::identity::Identity;
use crate::net::session::{self, AuthenticatedPeer};

#[cfg(test)]
#[path = "delegation_tests.rs"]
mod tests;

const MAX_HELD: usize = 256;
const MAX_DELIVERED_PER_ISSUER: usize = 16;
const MAX_ISSUED: usize = 1024;
const MAX_PRESENTED: usize = 1024;
const MAX_PER_NODE: usize = 8;
const MAX_BLOCKS: usize = 4096;
const MAX_THROTTLES: usize = 1024;
pub(super) const ISSUED: &str = "grants-issued.json";
pub(super) const HELD: &str = "grants-held.json";
pub(super) const BLOCKED: &str = "grants-blocked.json";

#[derive(Clone, Debug)]
struct SavedGrant(Grant);

impl Serialize for SavedGrant {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let raw = self.0.to_json().map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(&raw)
    }
}

impl<'de> Deserialize<'de> for SavedGrant {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        let grant = grant::check_shape(raw.as_bytes()).map_err(serde::de::Error::custom)?;
        signed_for(&grant, &grant.links()[0].audience).map_err(serde::de::Error::custom)?;
        Ok(Self(grant))
    }
}

#[derive(Clone, Debug)]
struct Presented {
    node: String,
    grant: Grant,
    tracked: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LocalBlock {
    id: String,
    at: i64,
}

#[derive(Clone, Default)]
pub(super) struct Book {
    issued: Vec<SavedGrant>,
    held: Vec<SavedGrant>,
    blocked: Vec<LocalBlock>,
    presented: Vec<Presented>,
    received: HashMap<String, Instant>,
    dirty: bool,
}

impl Book {
    pub(super) fn load(dir: &Path, now: DateTime<Utc>, faults: &mut Vec<super::Fault>) -> Self {
        Self {
            issued: super::load_or_recover(dir, ISSUED, now, faults, |v: &Vec<SavedGrant>| {
                ensure!(v.len() <= MAX_ISSUED, "too many issued grants");
                Ok(())
            }),
            held: super::load_or_recover(dir, HELD, now, faults, |v: &Vec<SavedGrant>| {
                ensure!(v.len() <= MAX_HELD, "too many held grants");
                Ok(())
            }),
            blocked: super::load_or_recover(dir, BLOCKED, now, faults, |v: &Vec<LocalBlock>| {
                ensure!(
                    v.len() <= MAX_BLOCKS && v.iter().all(|r| valid_id(&r.id) && r.at >= 0),
                    "invalid local grant blocks"
                );
                Ok(())
            }),
            ..Self::default()
        }
    }

    pub(super) fn limits_for(&self, key: &str) -> Option<Limits> {
        let (issuer, id) = key.rsplit_once('/')?;
        self.presented
            .iter()
            .map(|p| &p.grant)
            .chain(self.issued.iter().chain(&self.held).map(|g| &g.0))
            .flat_map(Grant::limits)
            .find(|link| link.issuer == issuer && link.id == id)
            .map(|link| link.limit.into())
    }

    fn locally_blocked(&self, grant: &Grant) -> bool {
        grant.links().iter().any(|link| self.is_blocked(&link.id))
    }

    fn is_blocked(&self, id: &str) -> bool {
        self.blocked.iter().any(|row| row.id == id)
    }

    fn take_receive(&mut self, holder: &str, now: Instant) -> bool {
        self.received
            .retain(|_, t| now.saturating_duration_since(*t) < StdDuration::from_secs(1));
        if self.received.contains_key(holder) || self.received.len() >= MAX_THROTTLES {
            return false;
        }
        self.received.insert(holder.into(), now);
        true
    }

    fn insert_presented(&mut self, node: &str, grant: Grant, tracked: bool) {
        let leaf = &grant.links()[0];
        // Keep recent signed evidence for deny rules, even after time or State
        // stops the grant from authorizing anything.
        let previous = self.presented.iter().position(|p| {
            let old = &p.grant.links()[0];
            old.audience == leaf.audience && old.issuer == leaf.issuer && old.id == leaf.id
        });
        if let Some(index) = previous {
            if self.presented[index].grant.as_json() != grant.as_json() {
                return;
            }
            self.presented.remove(index);
        }
        let from_holder = |p: &Presented| p.grant.links()[0].audience == leaf.audience;
        if self.presented.iter().filter(|p| from_holder(p)).count() >= MAX_PER_NODE
            && let Some(index) = self.presented.iter().position(from_holder)
        {
            self.presented.remove(index);
        }
        if self.presented.len() >= MAX_PRESENTED {
            self.presented.remove(0);
        }
        self.presented.push(Presented {
            node: node.into(),
            grant,
            tracked,
        });
    }

    fn presented_by<'a>(&'a self, holder: &'a str) -> impl Iterator<Item = &'a Presented> {
        self.presented
            .iter()
            .filter(move |p| p.grant.links()[0].audience == holder)
    }

    fn prune(&mut self, now: i64) {
        // Keep issued IDs for revocation until they expire and held grants for renewal.
        self.issued.retain(|g| g.0.links()[0].exp > now);
        // An expired tunnel grant still says whom to ask to reopen it.
        self.held.retain(|g| {
            let leaf = &g.0.links()[0];
            let reopen =
                leaf.relationship == Relationship::Device && leaf.purpose == Purpose::Tunnel;
            leaf.exp > now || (reopen && now <= leaf.exp + REOPEN_MS)
        });
    }

    fn import(&mut self, grant: Grant, holder: &str, at: i64, delivery: bool) -> Result<()> {
        let leaf = &grant.links()[0];
        ensure!(!self.locally_blocked(&grant), "grant is locally blocked");
        // State may arrive after delivery. Check the session audience, every
        // signature and attenuation before saving the grant as held.
        StateStore::default()
            .track_presented_grant(&grant, holder, &[], at)
            .map_err(|reason| anyhow!(reason))?;
        if let Some(old) = self.held.iter().find(|g| {
            let old = &g.0.links()[0];
            old.issuer == leaf.issuer && old.id == leaf.id
        }) {
            ensure!(
                old.0.as_json() == grant.as_json(),
                "held grant id collision"
            );
            return Ok(());
        }
        if delivery {
            let same_scope = |g: &SavedGrant| {
                let old = &g.0.links()[0];
                old.issuer == leaf.issuer
                    && old.relationship == leaf.relationship
                    && old.purpose == leaf.purpose
                    && old.resource == leaf.resource
                    && old.verifiers == leaf.verifiers
            };
            if self
                .held
                .iter()
                .any(|g| same_scope(g) && g.0.links()[0].exp >= leaf.exp)
            {
                return Ok(());
            }
            self.held.retain(|g| !same_scope(g));
            ensure!(
                self.held
                    .iter()
                    .filter(|g| g.0.links()[0].issuer == leaf.issuer)
                    .count()
                    < MAX_DELIVERED_PER_ISSUER,
                "too many delivered grants from this issuer"
            );
        }
        ensure!(self.held.len() < MAX_HELD, "too many held grants");
        self.held.push(SavedGrant(grant));
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct Request<'a> {
    pub(super) purpose: Purpose,
    pub(super) action: &'a str,
    pub(super) resource: &'a str,
    pub(super) owner: Option<&'a str>,
    pub(super) now: DateTime<Utc>,
    pub(super) grants_available: bool,
}

pub(super) struct Candidate<'a> {
    pub(super) grant: &'a Grant,
    pub(super) person: String,
    pub(super) guest: bool,
}

impl Store {
    fn verify_grant(
        &self,
        grant: &Grant,
        holder: &str,
        request: Request<'_>,
        states: &StateStore,
    ) -> mist_auth::Result<grant::Identity> {
        if !request.grants_available || self.caps_blocked() {
            return Err("unavailable");
        }
        if self.caps.locally_blocked(grant) {
            return Err("revoked");
        }
        let verifier = self.local_did.as_deref().ok_or("unavailable")?;
        let mut trusted_roots = vec![verifier];
        match request.purpose {
            Purpose::Ai => trusted_roots.extend(self.policy.ai.issuers.iter().map(String::as_str)),
            Purpose::Escrow => {
                trusted_roots.extend(self.policy.escrow.issuers.iter().map(String::as_str));
                if exact_slot(request.resource) && grant.links()[0].resource == request.resource {
                    trusted_roots.extend(request.owner);
                }
            }
            _ => {}
        }
        let resolved = grant.verify(
            &Context {
                at: request.now.timestamp_millis(),
                time_proven: false,
                holder,
                verifier,
                purpose: request.purpose.as_str(),
                action: request.action,
                resource: request.resource,
                trusted_roots: &trusted_roots,
            },
            states,
        )?;
        if stopped(states, &resolved.holder, request.purpose)
            || stopped(states, &resolved.person, request.purpose)
        {
            return Err("identity-state");
        }
        Ok(resolved)
    }

    pub(super) fn candidates<'a>(
        &'a self,
        holder: &'a str,
        request: Request<'_>,
        states: &StateStore,
    ) -> Vec<Candidate<'a>> {
        self.caps
            .presented_by(holder)
            .filter(|p| p.tracked)
            .filter_map(|p| {
                let identity = self.verify_grant(&p.grant, holder, request, states).ok()?;
                Some(Candidate {
                    grant: &p.grant,
                    person: identity.person,
                    guest: p
                        .grant
                        .links()
                        .iter()
                        .any(|link| link.relationship == Relationship::Guest),
                })
            })
            .collect()
    }

    pub(super) fn chain_dids(&self, holder: &str) -> Vec<String> {
        self.caps
            .presented_by(holder)
            .flat_map(|p| p.grant.links())
            .map(|link| link.issuer.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub(super) fn presented_access_allowed(
        &self,
        service: Service,
        principal: &Principal,
        now: DateTime<Utc>,
    ) -> bool {
        let Some(holder) = principal.did.as_deref() else {
            return false;
        };
        let policy = self.policy.service(service);
        self.caps
            .presented_by(holder)
            .filter(|p| p.tracked)
            .any(|p| {
                let leaf = &p.grant.links()[0];
                if leaf.purpose != service.purpose() {
                    return false;
                }
                let resource = if service == Service::Ai {
                    "*"
                } else {
                    &leaf.resource
                };
                let request = Request {
                    purpose: leaf.purpose,
                    action: &leaf.actions[0],
                    resource,
                    owner: None,
                    now,
                    grants_available: !crate::auth_state::blocked(),
                };
                crate::auth_state::with(|states| {
                    self.verify_grant(&p.grant, holder, request, states)
                        .is_ok_and(|verified| {
                            let mut principal = principal.clone();
                            principal.person = Some(verified.person);
                            p.grant
                                .links()
                                .iter()
                                .any(|link| link.relationship == Relationship::Guest)
                                || policy.explicitly_allowed(&principal, now)
                        })
                })
            })
    }

    fn cap_command(
        &mut self,
        cmd: &str,
        args: &Value,
        identity: &Identity,
        now: DateTime<Utc>,
    ) -> Result<Value> {
        ensure!(args.is_object(), "arguments must be an object");
        self.local_did = Some(identity.did().into());
        let before = (self.caps.issued.len(), self.caps.held.len());
        self.caps.prune(now.timestamp_millis());
        let pruned = before != (self.caps.issued.len(), self.caps.held.len());
        self.caps.dirty |= pruned;
        let result = match cmd {
            "authz.cap.import" => {
                ensure!(
                    !crate::auth_state::blocked() && !self.caps_blocked(),
                    "grant state is unavailable"
                );
                let grant = cap_arg(args).map_err(|reason| anyhow!(reason))?;
                self.import_grant(grant.clone(), identity.did(), now, false)?;
                grant.as_json().clone()
            }
            "authz.cap.remove" => {
                let id: String = field(args, "id")?;
                let mut held = self.caps.held.clone();
                held.retain(|g| g.0.links()[0].id != id);
                let removed = held.len() != self.caps.held.len();
                self.save(HELD, &held)?;
                self.caps.held = held;
                json!({"removed": removed})
            }
            "authz.cap.revoke" => {
                let id: String = field(args, "id")?;
                ensure!(valid_id(&id), "invalid grant id");
                if optional_field(args, "local")?.unwrap_or(false) {
                    if !self.caps.is_blocked(&id) {
                        ensure!(
                            self.caps.blocked.len() < MAX_BLOCKS,
                            "too many local grant blocks"
                        );
                        let mut blocked = self.caps.blocked.clone();
                        blocked.push(LocalBlock {
                            id,
                            at: now.timestamp_millis(),
                        });
                        self.save(BLOCKED, &blocked)?;
                        self.caps.blocked = blocked;
                    }
                } else {
                    ensure!(
                        self.caps.issued.iter().any(|g| {
                            let link = &g.0.links()[0];
                            link.id == id && link.issuer == identity.did()
                        }),
                        "grant was not issued by this node; use local:true for a local block"
                    );
                }
                json!({"revoked": true, "broadcast": false})
            }
            "authz.cap.list" => self.cap_list(),
            "authz.cap.verify" => self.cap_verify(args, now)?,
            _ => bail!("unknown grant command: {cmd}"),
        };
        Ok(result)
    }

    fn save_issued(&mut self, grant: Grant, now: DateTime<Utc>) -> Result<()> {
        ensure!(!self.caps_blocked(), "grant state is unavailable");
        let mut issued = self.caps.issued.clone();
        issued.retain(|g| g.0.links()[0].exp > now.timestamp_millis());
        ensure!(issued.len() < MAX_ISSUED, "too many issued grants");
        issued.push(SavedGrant(grant));
        self.save(ISSUED, &issued)?;
        self.caps.issued = issued;
        Ok(())
    }

    fn issue(&self, args: &Value, identity: &Identity, now: DateTime<Utc>) -> Result<Grant> {
        ensure!(args.is_object(), "arguments must be an object");
        ensure!(
            !crate::auth_state::blocked() && !self.caps_blocked(),
            "grant state is unavailable"
        );
        self.ensure_writable(ISSUED)?;
        let audience: String = field(args, "aud")?;
        let purpose = requested_purpose(args)?.context("missing grant use")?;
        let relationship = match optional_field::<String>(args, "rel")?.as_deref() {
            None | Some("guest") => Relationship::Guest,
            Some("device") => Relationship::Device,
            _ => bail!("unknown grant relationship"),
        };
        let mut actions: Vec<String> = optional_field(args, "actions")?
            .unwrap_or_else(|| vec![purpose.actions()[0].to_owned()]);
        actions.sort();
        actions.dedup();
        let actions = actions.iter().map(String::as_str).collect::<Vec<_>>();
        let resource: Option<String> = optional_field(args, "resource")?;
        ensure!(
            purpose != Purpose::Escrow || resource.is_some(),
            "escrow requires a resource"
        );
        let resource = resource.as_deref().unwrap_or("*");
        let verifiers: Option<Vec<String>> = optional_field(args, "to")?;
        let verifiers = verifiers.map(|mut to| {
            to.sort();
            to.dedup();
            to
        });
        let verifiers = verifiers
            .as_ref()
            .map(|to| to.iter().map(String::as_str).collect::<Vec<_>>());
        let limit = args
            .get("limits")
            .filter(|v| !v.is_null())
            .map(parse_limits)
            .transpose()?;
        let parent_id: Option<String> = optional_field(args, "parent")?;
        let parent = parent_id
            .as_ref()
            .map(|id| {
                let mut matches = self.caps.held.iter().filter(|g| &g.0.links()[0].id == id);
                let parent = &matches.next().context("unknown held parent grant")?.0;
                ensure!(matches.next().is_none(), "ambiguous held parent grant id");
                ensure!(
                    parent.links()[0].audience == identity.did(),
                    "wrong parent audience"
                );
                ensure!(
                    !self.caps.locally_blocked(parent),
                    "parent is locally blocked"
                );
                Ok(parent)
            })
            .transpose()?;
        crate::auth_state::with(|states| {
            ensure!(
                !stopped(states, identity.did(), purpose),
                "issuer state refuses this use"
            );
            if let Some(parent) = parent {
                let leaf = &parent.links()[0];
                let root = &parent.links().last().expect("nonempty Grant").issuer;
                parent
                    .verify(
                        &Context {
                            at: now.timestamp_millis(),
                            time_proven: false,
                            holder: identity.did(),
                            verifier: leaf.verifiers.as_ref().map_or(identity.did(), |to| &to[0]),
                            purpose: leaf.purpose.as_str(),
                            action: &leaf.actions[0],
                            resource: &leaf.resource,
                            trusted_roots: &[root],
                        },
                        states,
                    )
                    .map_err(|reason| anyhow!("held parent: {reason}"))?;
            }
            Ok(())
        })?;
        let expires = super::expiry(args, now)?.map_or_else(
            || {
                let default = now.timestamp_millis() + purpose.default_lifetime_ms();
                parent.map_or(default, |parent| default.min(parent.links()[0].exp))
            },
            |exp| exp.timestamp_millis(),
        );
        let id = crate::net::peer_auth::fresh_nonce();
        grant::issue(
            IssueParams {
                id: &id,
                issuer: identity.did(),
                audience: &audience,
                relationship,
                purpose,
                actions: &actions,
                resource,
                nbf: now.timestamp_millis(),
                exp: expires,
                parent,
                verifiers: verifiers.as_deref(),
                limit,
            },
            |bytes| identity.sign(bytes),
        )
        .map_err(|reason| anyhow!(reason))
    }

    fn cap_list(&self) -> Value {
        let issued = crate::auth_state::with(|states| {
            self.caps
                .issued
                .iter()
                .map(|g| {
                    let leaf = &g.0.links()[0];
                    let revoked = self.caps.is_blocked(&leaf.id)
                        || states
                            .root(&leaf.issuer)
                            .is_some_and(|root| root.revoked_grant_at(&leaf.id).is_some());
                    json!({"cap": g.0.as_json(), "revoked": revoked})
                })
                .collect::<Vec<_>>()
        });
        json!({
            "issued": issued,
            "held": self.caps.held.iter().map(|g| g.0.as_json()).collect::<Vec<_>>(),
            "presented": self.caps.presented.iter().map(|p| json!({
                "node": p.node, "did": p.grant.links()[0].audience, "cap": p.grant.as_json(),
            })).collect::<Vec<_>>(),
            "revoked": self.caps.blocked,
            "notice": "Legacy capabilities need to be reissued as Grants."
        })
    }

    fn cap_verify(&self, args: &Value, now: DateTime<Utc>) -> Result<Value> {
        let grant = match cap_arg(args) {
            Ok(grant) => grant,
            Err(reason) => {
                return Ok(json!({"ok": false, "reason": reason, "root": null, "chain": []}));
            }
        };
        let leaf = &grant.links()[0];
        let action: Option<String> = optional_field(args, "action")?;
        let resource: Option<String> = optional_field(args, "resource")?;
        let request = Request {
            purpose: requested_purpose(args)?.unwrap_or(leaf.purpose),
            action: action.as_deref().unwrap_or(&leaf.actions[0]),
            resource: resource.as_deref().unwrap_or(&leaf.resource),
            owner: None,
            now,
            grants_available: !crate::auth_state::blocked(),
        };
        let verification = crate::auth_state::with(|states| {
            self.verify_grant(&grant, &leaf.audience, request, states)
        });
        let mut result = json!({
            "ok": verification.is_ok(),
            "root": grant.links().last().map(|link| &link.issuer),
            "chain": grant.links().iter().map(|link| &link.id).collect::<Vec<_>>(),
        });
        match verification {
            Ok(identity) => result["person"] = json!(identity.person),
            Err(reason) => result["reason"] = json!(reason),
        }
        Ok(result)
    }

    fn import_grant(
        &mut self,
        grant: Grant,
        holder: &str,
        now: DateTime<Utc>,
        delivery: bool,
    ) -> Result<()> {
        let mut next = self.caps.clone();
        next.prune(now.timestamp_millis());
        next.import(grant, holder, now.timestamp_millis(), delivery)?;
        self.save(HELD, &next.held)?;
        self.caps = next;
        Ok(())
    }

    pub(super) fn flush_grants(&mut self) {
        if self.caps.dirty {
            let saved = self
                .save(ISSUED, &self.caps.issued)
                .and(self.save(HELD, &self.caps.held));
            match saved {
                Ok(()) => self.caps.dirty = false,
                Err(error) => tracing::warn!(%error, "failed to save grants"),
            }
        }
    }
}

fn parse_limits(value: &Value) -> Result<UsageLimit> {
    use mist_auth::grant::Period;
    ensure!(
        value.as_object().is_some_and(|v| v.keys().all(|key| {
            matches!(
                key.as_str(),
                "period" | "max_requests" | "max_output_chars" | "max_stored_bytes"
            )
        })),
        "invalid grant limits"
    );
    let period = match value["period"].as_str() {
        None if value.get("period").is_none() => Period::Day,
        Some("day") => Period::Day,
        Some("month") => Period::Month,
        Some("total") => Period::Total,
        _ => bail!("invalid grant limit period"),
    };
    Ok(UsageLimit {
        period,
        max_requests: optional_field(value, "max_requests")?,
        max_output_chars: optional_field(value, "max_output_chars")?,
        max_stored_bytes: optional_field(value, "max_stored_bytes")?,
    })
}

fn requested_purpose(args: &Value) -> Result<Option<Purpose>> {
    let purpose: Option<String> = optional_field(args, "use")?;
    let service: Option<String> = optional_field(args, "service")?;
    ensure!(
        purpose
            .as_ref()
            .zip(service.as_ref())
            .is_none_or(|(a, b)| a == b),
        "use and service disagree"
    );
    purpose
        .or(service)
        .map(|value| value.parse::<Purpose>().map_err(|reason| anyhow!(reason)))
        .transpose()
}

fn cap_arg(args: &Value) -> mist_auth::Result<Grant> {
    let cap = args.get("cap").ok_or("missing-cap")?;
    if let Some(raw) = cap.as_str() {
        grant::check_shape(raw.as_bytes())
    } else {
        grant::check_shape(&serde_json::to_vec(cap).map_err(|_| "schema")?)
    }
}

pub(super) fn resolve_person(
    store: &Store,
    peer: &AuthenticatedPeer,
    request: Request<'_>,
    states: &StateStore,
) -> PersonCheck {
    let holder = peer.did();
    let denied_dids = store.chain_dids(holder);
    let stopped = stopped(states, holder, request.purpose);
    let mut persons = Vec::new();
    let mut guest = false;
    if !stopped {
        for candidate in store.candidates(holder, request, states) {
            guest |= candidate.guest;
            if !persons.contains(&candidate.person) {
                persons.push(candidate.person);
            }
        }
    }
    PersonCheck {
        person: persons.first().cloned(),
        persons,
        guest,
        denied_dids,
        stopped,
    }
}

const REOPEN_MS: i64 = 30 * 86_400_000;

/// Who issued the expired `tunnel` device grants of `own`, latest first.
pub fn expired_tunnel_issuers(own: &str, now: i64) -> Result<Vec<String>> {
    let store = STORE.lock().expect("authz store lock");
    let mine: Vec<_> = store
        .caps
        .held
        .iter()
        .map(|g| &g.0.links()[0])
        .filter(|leaf| {
            leaf.audience == own
                && leaf.relationship == Relationship::Device
                && leaf.purpose == Purpose::Tunnel
        })
        .collect();
    let mut expired: Vec<_> = mine
        .iter()
        .filter(|leaf| leaf.exp <= now && now <= leaf.exp + REOPEN_MS)
        .filter(|leaf| {
            !mine
                .iter()
                .any(|new| new.issuer == leaf.issuer && new.exp > now)
        })
        .collect();
    ensure!(
        !expired.is_empty(),
        if mine.iter().any(|leaf| leaf.exp > now) {
            "the tunnel grant has not expired yet"
        } else {
            "no tunnel grant that expired within the last 30 days is held; pair again"
        }
    );
    expired.sort_by_key(|leaf| std::cmp::Reverse(leaf.exp));
    Ok(expired.iter().map(|leaf| leaf.issuer.clone()).collect())
}

pub fn receive_grants(peer: &AuthenticatedPeer, grants: &[String]) {
    if grants.is_empty() || grants.len() > MAX_PER_NODE || crate::auth_state::blocked() {
        return;
    }
    let now = Utc::now();
    let local = {
        let mut store = STORE.lock().expect("authz store lock");
        if store.caps_blocked() || !store.caps.take_receive(peer.did(), Instant::now()) {
            return;
        }
        store.local_did.clone()
    };
    let Some(local) = local.filter(|local| local != peer.did()) else {
        return;
    };
    let mut imported = false;
    for raw in grants {
        let Ok(grant) = grant::check_shape(raw.as_bytes()) else {
            continue;
        };
        let leaf = &grant.links()[0];
        if leaf.audience == peer.did() {
            let tracked = match crate::auth_state::track_presented(
                &grant,
                peer.did(),
                peer.room(),
                peer.node(),
            ) {
                Ok(()) if signed_for(&grant, peer.did()).is_ok() => true,
                Err("time") if signed_for(&grant, peer.did()).is_ok() => false,
                _ => continue,
            };
            let mut store = STORE.lock().expect("authz store lock");
            if !store.caps_blocked() {
                store.caps.insert_presented(peer.node(), grant, tracked);
            }
        } else if leaf.audience == local && leaf.issuer == peer.did() {
            // A root that was left may still renew until it revokes.
            if leaf.relationship == Relationship::Device
                && crate::identity::join::has_left(&leaf.issuer)
            {
                continue;
            }
            let mut store = STORE.lock().expect("authz store lock");
            if !store.caps_blocked() && store.import_grant(grant, &local, now, true).is_ok() {
                imported = true;
            }
        }
    }
    if imported && let Some(runtime) = PRESENT_RUNTIME.get() {
        schedule_presentation(runtime);
    }
}

/// Stores the grants a root handed this mistl while joining it, in place of
/// the `device` grants of that root and of `old_root`.
pub(crate) fn adopt_joined(own: &str, grants: &[Grant], old_root: Option<&str>) -> Result<()> {
    {
        let mut store = STORE.lock().expect("authz store lock");
        ensure!(!store.caps_blocked(), "grant state is unavailable");
        store.local_did = Some(own.into());
        let now = Utc::now().timestamp_millis();
        let mut next = store.caps.clone();
        next.prune(now);
        next.held.retain(|g| {
            let leaf = &g.0.links()[0];
            leaf.relationship != Relationship::Device
                || !(grants
                    .iter()
                    .any(|new| new.links()[0].issuer == leaf.issuer)
                    || old_root == Some(leaf.issuer.as_str()))
        });
        for grant in grants {
            next.import(grant.clone(), own, now, true)?;
        }
        store.save(HELD, &next.held)?;
        store.caps = next;
    }
    if let Some(runtime) = PRESENT_RUNTIME.get() {
        schedule_presentation(runtime);
    }
    Ok(())
}

/// Removes held grants issued by `root`; every held `device` grant if the root
/// is unknown.
pub(crate) fn forget_joined(root: Option<&str>) -> Result<usize> {
    let mut store = STORE.lock().expect("authz store lock");
    ensure!(!store.caps_blocked(), "grant state is unavailable");
    let mut held = store.caps.held.clone();
    held.retain(|g| {
        let leaf = &g.0.links()[0];
        root.map_or(leaf.relationship != Relationship::Device, |root| {
            leaf.issuer != root
        })
    });
    let removed = store.caps.held.len() - held.len();
    store.save(HELD, &held)?;
    store.caps.held = held;
    Ok(removed)
}

async fn deliver(cap: &Value) -> bool {
    let Some(audience) = cap["aud"].as_str() else {
        return false;
    };
    let Ok(raw) = mist_auth::canonical::serialize(cap) else {
        return false;
    };
    let mut sent = false;
    for (room, node) in crate::net::peer_auth::rooms_for_did(audience) {
        sent |= crate::auth_state::send_grants(&room, &node, std::slice::from_ref(&raw))
            .await
            .is_ok();
    }
    sent
}

async fn present_held() {
    if crate::auth_state::blocked() || crate::daemon::external_connections_blocked() {
        return;
    }
    let mut sent = HashSet::new();
    let peers = crate::net::peer_auth::verified_peers()
        .into_iter()
        .filter(move |(_, node, _)| sent.insert(node.clone()));
    futures_util::stream::iter(peers)
        .for_each_concurrent(8, |(room, node, did)| async move {
            let now = Utc::now().timestamp_millis();
            let grants = {
                let store = STORE.lock().expect("authz store lock");
                if store.caps_blocked() {
                    return;
                }
                store
                    .caps
                    .held
                    .iter()
                    .rev()
                    .map(|g| &g.0)
                    .filter(|grant| {
                        let leaf = &grant.links()[0];
                        let root = &grant.links().last().expect("nonempty Grant").issuer;
                        Some(leaf.audience.as_str()) == store.local_did.as_deref()
                            && leaf.exp > now
                            // Signatures are checked with the file, not here.
                            && !matches!(leaf.purpose, Purpose::FileSign | Purpose::Agreement)
                            && !store.caps.locally_blocked(grant)
                            && leaf.verifiers.as_ref().map_or(
                                leaf.relationship == Relationship::Device || &did == root,
                                |to| to.contains(&did),
                            )
                    })
                    .take(MAX_PER_NODE)
                    .filter_map(|grant| grant.to_json().ok())
                    .collect::<Vec<_>>()
            };
            if !grants.is_empty() {
                let _ = crate::auth_state::send_grants(&room, &node, &grants).await;
            }
        })
        .await;
}

static PRESENT_RUNTIME: OnceLock<tokio::runtime::Handle> = OnceLock::new();

static PRESENTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn schedule_presentation(runtime: &tokio::runtime::Handle) {
    let Ok(guard) = PRESENTING.try_lock() else {
        return;
    };
    runtime.spawn(async move {
        let _guard = guard;
        present_held().await;
    });
}

pub(super) async fn handle(
    cmd: &str,
    args: Value,
    state: &Arc<crate::daemon::AppState>,
) -> Result<Value> {
    let identity = crate::identity::current(state).await?;
    let now = Utc::now();
    if cmd == "authz.cap.issue" {
        let grant = STORE
            .lock()
            .expect("authz store lock")
            .issue(&args, &identity, now)?;
        let leaf = &grant.links()[0];
        let notice = if leaf.relationship == Relationship::Device {
            crate::identity::join::ensure_can_issue()?;
            crate::auth_state::device_added(&identity, &leaf.audience, DeviceKind::Native)?;
            Some(
                "Your signed State record shares device DIDs and kinds with peers who receive the record. Published records cannot be withdrawn.",
            )
        } else {
            None
        };
        let cap = grant.as_json().clone();
        STORE
            .lock()
            .expect("authz store lock")
            .save_issued(grant, now)?;
        let delivered = state.network.permitted() && args["deliver"] == true && deliver(&cap).await;
        let mut result = json!({"cap": cap, "delivered": delivered});
        if let Some(notice) = notice {
            result["notice"] = json!(notice);
        }
        return Ok(result);
    }
    let mut result = STORE
        .lock()
        .expect("authz store lock")
        .cap_command(cmd, &args, &identity, now)?;
    match cmd {
        "authz.cap.import" if state.network.permitted() => {
            schedule_presentation(&tokio::runtime::Handle::current());
        }
        "authz.cap.revoke" if args["local"] != true => {
            let id: String = field(&args, "id")?;
            crate::auth_state::revoke_grants(&identity, &[id])?;
            result["state"] = json!(true);
            // Published API field: whether the revocation is on its way to others.
            result["broadcast"] = json!(state.network.permitted());
        }
        _ => {}
    }
    Ok(result)
}

static STARTED: AtomicBool = AtomicBool::new(false);

pub(super) fn start(identity: Arc<Identity>, runtime: tokio::runtime::Handle) {
    STORE.lock().expect("authz store lock").local_did = Some(identity.did().into());
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let _ = PRESENT_RUNTIME.set(runtime.clone());
    let known_runtime = runtime.clone();
    session::register_known_handler(session::Purpose::Capability, move |_, _| {
        schedule_presentation(&known_runtime);
    });
    runtime.spawn(async move {
        let mut tick = tokio::time::interval(StdDuration::from_secs(60));
        loop {
            tick.tick().await;
            {
                let mut store = STORE.lock().expect("authz store lock");
                let before = (store.caps.issued.len(), store.caps.held.len());
                store.caps.prune(Utc::now().timestamp_millis());
                store.caps.dirty |= before != (store.caps.issued.len(), store.caps.held.len());
                store.flush_best_effort(Utc::now());
            }
            schedule_presentation(&tokio::runtime::Handle::current());
        }
    });
}
