//! Connection authorization: decides whether an incoming forward request
//! (someone dialing in through a `serve` forward this node published) may
//! proceed, via a pluggable [`ConnectionAuthorizer`]. Three implementations
//! exist: [`allow_all`] (tests / trivial setups), [`PolicyAuthorizer`]
//! (config-driven: auto-accept / allowlist / deny-unknown, consulting
//! [`TrustStore`] first), and `pending::PendingAuthorizer` (queues the
//! request for a human decision via the dashboard/TUI/control-shell,
//! surfaced through [`PendingAuthorizations`]).
//!
//! Ported verbatim from `p2p/src/auth.rs` (and its `audit`/`pending`/`trust`
//! submodules) -- no `crate::X` imports needed rewriting here since auth's
//! only cross-module dependency is on itself. [`AuthRequest`] gains a
//! `Serialize` derive (not present upstream): it's a plain struct of
//! strings, referenced from `pending::PendingAuthorization`, which needs to
//! serialize for the `tunnel.status` IPC payload (see that module's doc
//! comment). [`AuthDecision`] also gains `Serialize` (`#[serde(rename_all =
//! "snake_case")]`: `Allow`->`"allow"`, `Deny`->`"deny"`,
//! `AllowAlways`->`"allow_always"`, `DenyAlways`->`"deny_always"`) since
//! `audit::AuthEvent` embeds it and needs the same treatment.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::Serialize;

use crate::authz::{self, PersonCheck};
use crate::net::session::AuthenticatedPeer;
use mist_auth::grant::Purpose;

pub use audit::{AuthAuditLog, AuthEvent, AuthEventSource};
#[allow(unused_imports)]
pub use pending::PendingAuthorization;
pub use pending::{PendingAuthorizations, PendingAuthorizer, PendingEvent};
pub use trust::{TrustDecision, TrustEntry, TrustKey, TrustStore, default_trust_store_path};

pub mod audit;
pub mod pending;
pub mod trust;

pub type AuthFuture<'a> = Pin<Box<dyn Future<Output = AuthDecision> + Send + 'a>>;
pub type SharedAuthorizer = Arc<dyn ConnectionAuthorizer>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuthRequest {
    pub peer_id: String,
    pub forward_key: String,
    pub target_addr: String,
    pub proto: String,
    /// The authenticated peer that sent the request. Requests from the network
    /// always have one; without it nothing is approved by policy.
    #[serde(rename = "did", serialize_with = "did_only")]
    pub auth: Option<AuthenticatedPeer>,
}

fn did_only<S: serde::Serializer>(
    auth: &Option<AuthenticatedPeer>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    auth.as_ref()
        .map(AuthenticatedPeer::did)
        .serialize(serializer)
}

impl AuthRequest {
    /// The authenticated peer, only if it is the one named by `peer_id`.
    /// `None` means "unverified": such a peer is never auto-approved and no
    /// decision about it is ever remembered (see `TrustStore::lookup`).
    pub fn verified(&self) -> Option<&AuthenticatedPeer> {
        self.auth
            .as_ref()
            .filter(|peer| peer.node() == self.peer_id)
    }

    pub fn verified_did(&self) -> Option<&str> {
        self.verified().map(AuthenticatedPeer::did)
    }

    fn grant_scope(&self) -> Option<(&'static str, String)> {
        match self.proto.as_str() {
            "tcp" | "udp" => {
                let (host, port) = self.target_addr.rsplit_once(':')?;
                let host = host
                    .strip_prefix('[')
                    .and_then(|h| h.strip_suffix(']'))
                    .unwrap_or(host);
                let port: u16 = port.parse().ok()?;
                (!host.is_empty()).then(|| {
                    (
                        "connect",
                        format!("{}/{}/{port}", self.proto, authz::room_segment(host)),
                    )
                })
            }
            "stdio" => Some((
                "stdio",
                format!("stdio/{}", authz::room_segment(&self.forward_key)),
            )),
            _ => None,
        }
    }

    pub(crate) fn person_check(&self) -> PersonCheck {
        let Some(peer) = self.verified() else {
            return PersonCheck::default();
        };
        let (action, resource) = self.grant_scope().unwrap_or_default();
        authz::resolve_person(peer, Purpose::Tunnel, action, &resource)
    }

    fn use_person(&self, person: &str) -> bool {
        self.verified()
            .zip(self.grant_scope())
            .is_some_and(|(peer, (action, resource))| {
                authz::authorize_tunnel_grant(peer, Some(person), action, &resource)
            })
    }

    fn use_guest_grant(&self) -> bool {
        self.verified()
            .zip(self.grant_scope())
            .is_some_and(|(peer, (action, resource))| {
                authz::authorize_tunnel_grant(peer, None, action, &resource)
            })
    }
}

/// Whether `from` may use a connection that was approved for `bound`: only the
/// same peer. A new session after a reconnect is fine. A connection that this
/// node opened itself has no `bound`; its owner is checked by node id, which
/// belongs to the DID of `from`.
pub fn binding_holds(bound: Option<&AuthenticatedPeer>, from: &AuthenticatedPeer) -> bool {
    bound.is_none_or(|bound| from == bound)
}

/// Whether config policy auto-approves `req`. Never for an unverified peer.
/// `allow_peers` holds DIDs and/or node ids; a node id only matches when it
/// belongs to the authenticated DID, whichever of its ids the peer uses.
pub(crate) fn policy_allows(
    auto_accept: bool,
    allow_peers: &HashSet<String>,
    req: &AuthRequest,
) -> bool {
    let Some(did) = req.verified_did() else {
        return false;
    };
    let check = req.person_check();
    if check.stopped {
        return false;
    }
    auto_accept
        || allow_peers.contains(did)
        || allow_peers.contains(&req.peer_id)
        || allow_peers
            .iter()
            .any(|entry| crate::identity::did_has_node_id(did, entry))
        || check
            .persons
            .iter()
            .any(|person| allow_peers.contains(person) && req.use_person(person))
        || (check.guest && req.use_guest_grant())
}

/// Turns a remember-request into a one-off decision when it cannot be
/// remembered (unverified peer), so the audit trail matches what was stored.
pub(crate) fn downgrade_unremembered(decision: AuthDecision) -> AuthDecision {
    match decision {
        AuthDecision::AllowAlways => AuthDecision::Allow,
        AuthDecision::DenyAlways => AuthDecision::Deny,
        other => other,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthDecision {
    Allow,
    Deny,
    #[allow(dead_code)]
    AllowAlways,
    #[allow(dead_code)]
    DenyAlways,
}

impl AuthDecision {
    pub fn is_allowed(self) -> bool {
        matches!(self, Self::Allow | Self::AllowAlways)
    }
}

pub trait ConnectionAuthorizer: Send + Sync {
    fn authorize<'a>(&'a self, req: &'a AuthRequest) -> AuthFuture<'a>;
}

pub fn allow_all() -> SharedAuthorizer {
    Arc::new(AllowAllAuthorizer)
}

#[derive(Debug, Default)]
struct AllowAllAuthorizer;

impl ConnectionAuthorizer for AllowAllAuthorizer {
    fn authorize<'a>(&'a self, _req: &'a AuthRequest) -> AuthFuture<'a> {
        Box::pin(async { AuthDecision::Allow })
    }
}

// `AuthPolicy` and `PolicyAuthorizer` are superseded by
// `session::ConfiguredAuthorizer`, which is what's actually wired up today.
// Kept as the upstream-parity policy implementation (ported verbatim from
// `p2p/src/auth.rs`), hence the blanket dead-code allowances below.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum AuthPolicy {
    AutoAccept,
    AllowPeers(HashSet<String>),
    DenyUnknown,
}

impl AuthPolicy {
    #[allow(dead_code)]
    pub fn allow_peers<I, S>(peers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::AllowPeers(peers.into_iter().map(Into::into).collect())
    }
}

#[derive(Debug, Clone)]
pub struct PolicyAuthorizer {
    policy: AuthPolicy,
    store: TrustStore,
    audit_log: Option<AuthAuditLog>,
}

impl PolicyAuthorizer {
    #[allow(dead_code)]
    pub fn new(policy: AuthPolicy, store: TrustStore) -> Self {
        Self {
            policy,
            store,
            audit_log: None,
        }
    }

    #[allow(dead_code)]
    pub fn shared(policy: AuthPolicy, store: TrustStore) -> SharedAuthorizer {
        Arc::new(Self::new(policy, store))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_audit_log(policy: AuthPolicy, store: TrustStore, audit_log: AuthAuditLog) -> Self {
        Self {
            policy,
            store,
            audit_log: Some(audit_log),
        }
    }

    #[allow(dead_code)]
    pub fn shared_with_audit_log(
        policy: AuthPolicy,
        store: TrustStore,
        audit_log: AuthAuditLog,
    ) -> SharedAuthorizer {
        Arc::new(Self::with_audit_log(policy, store, audit_log))
    }

    async fn decide(&self, req: &AuthRequest) -> AuthDecision {
        let check = req.person_check();
        if check.stopped {
            self.record(req, AuthDecision::Deny, AuthEventSource::Policy)
                .await;
            return AuthDecision::Deny;
        }
        if let Some(decision) = self.store.lookup_request(req, &check, true).await {
            let auth_decision = match decision {
                TrustDecision::Allow => AuthDecision::Allow,
                TrustDecision::Deny => AuthDecision::Deny,
            };
            self.record(req, auth_decision, AuthEventSource::TrustStore)
                .await;
            return auth_decision;
        }

        // Policy never approves an unverified peer (see `policy_allows`).
        let decision = match &self.policy {
            AuthPolicy::AutoAccept if policy_allows(true, &HashSet::new(), req) => {
                AuthDecision::Allow
            }
            AuthPolicy::AllowPeers(peers) if policy_allows(false, peers, req) => {
                AuthDecision::Allow
            }
            AuthPolicy::DenyUnknown if policy_allows(false, &HashSet::new(), req) => {
                AuthDecision::Allow
            }
            _ => AuthDecision::Deny,
        };
        // Policy decisions are Allow/Deny (never *Always), so nothing is
        // remembered here.
        self.record(req, decision, AuthEventSource::Policy).await;
        decision
    }

    async fn record(&self, req: &AuthRequest, decision: AuthDecision, source: AuthEventSource) {
        if let Some(log) = &self.audit_log {
            log.record(req, decision, source).await;
        }
    }
}

impl ConnectionAuthorizer for PolicyAuthorizer {
    fn authorize<'a>(&'a self, req: &'a AuthRequest) -> AuthFuture<'a> {
        Box::pin(async move { self.decide(req).await })
    }
}

#[cfg(test)]
mod tests;
