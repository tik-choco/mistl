//! Local authorization, open by default. Node ids key P2P accounts; allows
//! require an authenticated session, while node-id denies also cover unverified
//! senders. Usage accounts are bounded and excess principals share `*`.

mod capability;
mod delegation;
mod events;
mod policy;
mod tokens;
mod usage;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Duration, Utc};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::net::session::{AuthenticatedPeer, Sender};
use mist_auth::grant::Purpose;
use mist_auth::state::StateStore;

pub use capability::{room_segment, writer_did as escrow_writer_did};
pub(crate) use delegation::{adopt_joined, forget_joined};
pub use delegation::{expired_tunnel_issuers, receive_grants};
#[allow(unused_imports)] // Public types for service and command integrations.
pub use policy::{
    AccessMode, Action, ApiPolicy, LimitOverride, Limits, Period, Policy, Rule, Service,
    ServicePolicy,
};
use tokens::TokenBook;
pub(crate) use tokens::bearer;
pub use tokens::{ApiToken, Scope};
use usage::UsageBook;

static STORE: LazyLock<Mutex<Store>> = LazyLock::new(|| Mutex::new(Store::default()));

/// Who asks. Outside this module it can only be made from a [`Sender`], so
/// `did` always comes from an authenticated session.
#[derive(Clone, Debug, Serialize)]
pub struct Principal {
    node: String,
    did: Option<String>,
    pub person: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    chain_dids: Vec<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PersonCheck {
    pub person: Option<String>,
    pub persons: Vec<String>,
    pub guest: bool,
    pub denied_dids: Vec<String>,
    pub stopped: bool,
}

impl From<&Sender> for Principal {
    fn from(from: &Sender) -> Self {
        Self {
            node: from.node().into(),
            did: from.authenticated().map(|peer| peer.did().into()),
            person: None,
            chain_dids: Vec::new(),
        }
    }
}

impl Principal {
    /// Whoever only claims a node id is metered apart from its owner.
    pub fn account(&self) -> String {
        match &self.did {
            // One account per DID, whichever of its node ids is in use.
            Some(did) if crate::identity::is_key_bound_node_id(&self.node) => {
                format!("node:{}", crate::identity::node_id_for_did(did))
            }
            Some(_) => format!("node:{}", self.node),
            None => format!("unverified:{}", self.node),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Denied {
    pub code: &'static str,
    pub message: String,
}

impl Denied {
    fn forbidden() -> Self {
        Self {
            code: "forbidden",
            message: "Access denied".into(),
        }
    }

    fn unauthorized() -> Self {
        Self {
            code: "unauthorized",
            message: "A valid API token is required".into(),
        }
    }

    fn usage_limit() -> Self {
        Self {
            code: "usage_limit_exceeded",
            message: "Usage limit exceeded".into(),
        }
    }

    fn scope_required() -> Self {
        Self {
            code: "scope_required",
            message: "API token lacks the required scope".into(),
        }
    }

    pub fn http_status(&self) -> u16 {
        match self.code {
            "unauthorized" => 401,
            "usage_limit_exceeded" => 429,
            _ => 403,
        }
    }
}

/// Proof of authorization, retaining the accounts and period to charge.
#[derive(Clone, Debug)]
pub struct Authorized {
    // Who was authorized; kept for callers that log or audit decisions.
    #[allow(dead_code)]
    pub principal: Option<Principal>,
    #[allow(dead_code)]
    pub token: Option<String>,
    pub action: Action,
    pub op: Option<&'static str>,
    pub model: Option<String>,
    accounts: Vec<String>,
    service: Service,
    limits: Limits,
    cap_accounts: Vec<usage::GrantCharge>,
    person_metered: bool,
    cap_ids: Vec<String>,
}

impl Authorized {
    pub fn anonymous() -> Self {
        Self {
            principal: None,
            token: None,
            action: Action::Infer,
            op: None,
            model: None,
            accounts: Vec::new(),
            service: Service::Ai,
            limits: Limits::default(),
            cap_accounts: Vec::new(),
            person_metered: false,
            cap_ids: Vec::new(),
        }
    }

    pub fn with_op(mut self, op: &'static str) -> Self {
        self.op = Some(op);
        self
    }

    pub fn with_model(mut self, model: Option<&str>) -> Self {
        self.model = model.map(|m| {
            let mut end = m.len().min(256);
            while !m.is_char_boundary(end) {
                end -= 1;
            }
            m[..end].to_owned()
        });
        self
    }

    pub fn record(&self, requests: u64, output_chars: u64) {
        let metered = !self.accounts.is_empty() || !self.cap_accounts.is_empty();
        if !metered && self.principal.is_none() && self.token.is_none() {
            return;
        }
        let now = Utc::now();
        let mut store = STORE.lock().expect("authz store lock");
        store.record(self, requests, output_chars, now);
        if metered && now.signed_duration_since(store.last_flush) >= Duration::seconds(30) {
            store.flush_best_effort(now);
        }
    }
}

#[derive(Clone)]
struct Store {
    policy: Policy,
    tokens: TokenBook,
    usage: UsageBook,
    dir: Option<PathBuf>,
    usage_dirty: bool,
    tokens_dirty: bool,
    last_flush: DateTime<Utc>,
    caps: delegation::Book,
    local_did: Option<String>,
    events: events::EventLog,
    faults: Vec<Fault>,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            policy: Policy::default(),
            tokens: TokenBook::default(),
            usage: UsageBook::default(),
            dir: None,
            usage_dirty: false,
            tokens_dirty: false,
            last_flush: Utc::now(),
            caps: delegation::Book::default(),
            local_did: None,
            events: events::EventLog::default(),
            faults: Vec::new(),
        }
    }
}

impl Store {
    fn load(data_dir: &Path, now: DateTime<Utc>) -> Result<Self> {
        let dir = data_dir.join("authz");
        crate::statefile::create_private_dir(&dir)?;
        let mut faults = Vec::new();
        let f = &mut faults;
        let mut store = Self {
            policy: load_or_recover(&dir, "policy.json", now, f, Policy::validate),
            tokens: load_or_recover(&dir, "tokens.json", now, f, TokenBook::validate),
            usage: load_or_recover(&dir, "usage.json", now, f, UsageBook::validate),
            caps: delegation::Book::load(&dir, now, f),
            events: events::EventLog::load(&dir),
            dir: Some(dir),
            last_flush: now,
            ..Self::default()
        };
        store.faults = faults;
        if store.faults.iter().any(|f| f.file == "policy.json") {
            store.policy = Policy::locked();
        }
        Ok(store)
    }

    fn unavailable() -> Self {
        Self {
            policy: Policy::locked(),
            faults: [
                "policy.json",
                "tokens.json",
                "usage.json",
                delegation::ISSUED,
                delegation::HELD,
                delegation::BLOCKED,
            ]
            .map(|file| Fault {
                file,
                problem: "unreadable",
                restricted: RESTRICTING.contains(&file),
                keep: true,
            })
            .into(),
            ..Self::default()
        }
    }

    /// Without the deny rules or the revocations, no capability can be trusted.
    fn caps_blocked(&self) -> bool {
        self.faults.iter().any(|f| f.restricted)
    }

    fn meters_available(&self) -> bool {
        !self.faults.iter().any(|fault| fault.file == "usage.json")
    }

    fn ensure_writable(&self, file: &str) -> Result<()> {
        if let Some(fault) = self.faults.iter().find(|f| f.file == file && f.keep) {
            bail!(
                "authz/{file} is {} and was left untouched; repair or restore it, then restart the daemon (see docs/authorization.md)",
                fault.problem
            );
        }
        Ok(())
    }

    fn save<T: Serialize>(&self, file: &str, value: &T) -> Result<()> {
        self.ensure_writable(file)?;
        if let Some(dir) = &self.dir {
            crate::statefile::write_private(&dir.join(file), &serde_json::to_vec_pretty(value)?)?;
        }
        Ok(())
    }

    fn flush_best_effort(&mut self, now: DateTime<Utc>) {
        self.flush_grants();
        if self.usage_dirty {
            match self.save("usage.json", &self.usage) {
                Ok(()) => self.usage_dirty = false,
                Err(error) => tracing::warn!(%error, "failed to save authorization usage"),
            }
        }
        if self.tokens_dirty {
            match self.save("tokens.json", &self.tokens) {
                Ok(()) => self.tokens_dirty = false,
                Err(error) => tracing::warn!(%error, "failed to save API token activity"),
            }
        }
        self.last_flush = now;
    }

    #[cfg(test)]
    fn authorize_peer(
        &mut self,
        service: Service,
        action: Action,
        principal: Principal,
        resource: Option<&str>,
        now: DateTime<Utc>,
    ) -> std::result::Result<Authorized, Denied> {
        let request = delegation::Request {
            purpose: service.purpose(),
            action: action.grant_action(),
            resource: resource.unwrap_or("*"),
            owner: None,
            now,
            grants_available: true,
        };
        self.authorize_peer_owned(
            service,
            action,
            principal,
            request,
            &StateStore::default(),
            0,
        )
    }

    fn authorize_peer_owned(
        &mut self,
        service: Service,
        action: Action,
        mut principal: Principal,
        request: delegation::Request<'_>,
        states: &StateStore,
        stored_bytes: u64,
    ) -> std::result::Result<Authorized, Denied> {
        let policy = self.policy.service(service);
        let holder = principal.did.clone();
        if let Some(holder) = &holder {
            if capability::stopped(states, holder, request.purpose) {
                return Err(Denied::forbidden());
            }
            principal.chain_dids = self.chain_dids(holder);
        }
        if policy.denied(&principal, request.now) {
            return Err(Denied::forbidden());
        }
        let direct = policy.access_allowed(&principal, request.now);
        let candidates = holder
            .as_deref()
            .map(|holder| self.candidates(holder, request, states))
            .unwrap_or_default();
        let mut options = Vec::new();
        for candidate in candidates {
            let mut resolved = principal.clone();
            resolved.person = Some(candidate.person);
            if direct || candidate.guest || policy.explicitly_allowed(&resolved, request.now) {
                let meters = usage::grant_charges(candidate.grant);
                let ids = candidate
                    .grant
                    .links()
                    .iter()
                    .map(|link| link.id.clone())
                    .collect();
                options.push((resolved, meters, ids));
            }
        }
        if options.is_empty() {
            if !direct {
                return Err(Denied::forbidden());
            }
            options.push((principal, Vec::new(), Vec::new()));
        }
        // A person override takes precedence over the leaf's default account.
        options.sort_by_key(|(principal, _, _)| policy.person_override(principal).is_none());
        for (principal, cap_accounts, cap_ids) in options {
            let account = self.usage.account(service, &policy.account_for(&principal));
            if policy.person_override(&principal).is_some()
                && (account == "*" || !self.meters_available())
            {
                continue;
            }
            let limits = if account == "*" {
                &policy.limits
            } else {
                policy.limits_for(&principal)
            };
            let limits = limits.clone();
            let person_metered = service == Service::Ai && principal.person.is_some();
            if service == Service::Ai
                && !self.usage.can_use(service, &account, &limits, request.now)
            {
                continue;
            }
            if (!cap_accounts.is_empty() && !self.meters_available())
                || self
                    .usage
                    .reserve_grants(&cap_accounts, stored_bytes, request.now)
                    .is_err()
            {
                continue;
            }
            let accounts = if service == Service::Ai {
                let requests = u64::from(person_metered);
                self.usage
                    .record(service, &account, &limits, requests, 0, request.now);
                vec![account]
            } else {
                Vec::new()
            };
            self.usage_dirty |= !accounts.is_empty() || !cap_accounts.is_empty();
            return Ok(Authorized {
                principal: Some(principal),
                accounts,
                service,
                limits,
                cap_accounts,
                action,
                cap_ids,
                person_metered,
                ..Authorized::anonymous()
            });
        }
        Err(Denied::usage_limit())
    }

    fn authorize_api(
        &mut self,
        authorization: Option<&str>,
        model: Option<&str>,
        now: DateTime<Utc>,
    ) -> std::result::Result<Authorized, Denied> {
        let Some(token) = self
            .tokens
            .lookup(authorization, self.policy.api.require_token, now)?
            .cloned()
        else {
            return Ok(Authorized::anonymous());
        };
        if !token.has_scope(Scope::Infer) {
            return Err(Denied::scope_required());
        }
        if !token.models.is_empty()
            && !model.is_some_and(|m| token.models.iter().any(|allowed| allowed == m))
        {
            return Err(Denied {
                code: "model_not_allowed",
                message: "Model is not allowed by this API token".into(),
            });
        }
        let account = self
            .usage
            .account(Service::Ai, &format!("token:{}", token.id));
        self.usage_dirty = true;
        self.usage
            .check(Service::Ai, &account, &token.limits, now)?;
        self.touch_token(&token.id, now);
        Ok(Authorized {
            principal: None,
            token: Some(token.id),
            accounts: vec![account],
            service: Service::Ai,
            limits: token.limits,
            cap_accounts: Vec::new(),
            ..Authorized::anonymous()
        }
        .with_model(model))
    }

    fn model_filter(
        &mut self,
        authorization: Option<&str>,
        now: DateTime<Utc>,
    ) -> std::result::Result<Option<Vec<String>>, Denied> {
        let token = self
            .tokens
            .lookup(authorization, self.policy.api.require_token, now)?
            .cloned();
        if let Some(token) = token {
            if !token.has_scope(Scope::Infer) {
                return Err(Denied::scope_required());
            }
            self.touch_token(&token.id, now);
            Ok((!token.models.is_empty()).then_some(token.models))
        } else {
            Ok(None)
        }
    }

    fn authorize_service(
        &mut self,
        authorization: Option<&str>,
        scope: Scope,
        now: DateTime<Utc>,
    ) -> std::result::Result<String, Denied> {
        let token = self
            .tokens
            .lookup(authorization, true, now)?
            .ok_or_else(Denied::unauthorized)?;
        if !token.has_scope(scope) {
            return Err(Denied::scope_required());
        }
        let id = token.id.clone();
        self.touch_token(&id, now);
        Ok(id)
    }

    fn touch_token(&mut self, id: &str, now: DateTime<Utc>) {
        if let Some(token) = self.tokens.0.iter_mut().find(|token| token.id == id) {
            token.last_used_at = Some(now);
            self.tokens_dirty = true;
        }
    }

    fn record(
        &mut self,
        authorized: &Authorized,
        requests: u64,
        output_chars: u64,
        now: DateTime<Utc>,
    ) {
        for account in &authorized.accounts {
            self.usage.record(
                authorized.service,
                account,
                &authorized.limits,
                requests.saturating_sub(u64::from(authorized.person_metered)),
                output_chars,
                now,
            );
        }
        self.usage
            .record_grant_output(&authorized.cap_accounts, output_chars, now);
        self.usage_dirty |= !authorized.accounts.is_empty() || !authorized.cap_accounts.is_empty();
        if (authorized.principal.is_some() || authorized.token.is_some())
            && self
                .tokens
                .0
                .iter()
                .any(|t| t.live(now) && t.has_scope(Scope::Usage))
        {
            self.events
                .record(self.dir.as_deref(), authorized, requests, output_chars, now);
        }
    }

    fn usage_rows(&self, service: Option<Service>, now: DateTime<Utc>) -> Value {
        let peers = crate::net::peer_auth::verified_peers();
        let mut ai = Vec::new();
        if service != Some(Service::Escrow) {
            for (key, meter) in &self.usage.grants {
                if meter.grant_use.as_deref() != Some("ai") {
                    continue;
                }
                let limits = self.caps.limits_for(key).unwrap_or_else(|| Limits {
                    period: meter.grant_period.unwrap_or_default(),
                    ..Limits::default()
                });
                let meter = self.usage.grant_snapshot(key, &limits, now);
                if let Some((issuer, id)) = key.rsplit_once('/') {
                    ai.push(json!({
                        "account": format!("grant:{key}"), "cap": id, "issuer": issuer,
                        "use": meter.grant_use, "period": limits.period, "period_start": meter.period_start,
                        "requests": meter.requests, "output_chars": meter.output_chars,
                        "stored_bytes": meter.stored_bytes, "limits": limits,
                    }));
                }
            }
            for account in self.usage.ai.keys() {
                let mut row = json!({"account": account});
                let limits = if let Some(node) = account.strip_prefix("node:") {
                    let did = peers
                        .iter()
                        .find(|(_, _, did)| crate::identity::did_has_node_id(did, node))
                        .map(|(_, _, d)| d.clone());
                    row["node"] = json!(node);
                    if let Some(did) = &did {
                        row["did"] = json!(did);
                    }
                    self.policy
                        .ai
                        .limits_for(&Principal {
                            node: node.into(),
                            did,
                            person: None,
                            chain_dids: Vec::new(),
                        })
                        .clone()
                } else if let Some(node) = account.strip_prefix("unverified:") {
                    row["node"] = json!(node);
                    row["verified"] = json!(false);
                    self.policy
                        .ai
                        .limits_for(&Principal {
                            node: node.into(),
                            did: None,
                            person: None,
                            chain_dids: Vec::new(),
                        })
                        .clone()
                } else if let Some(id) = account.strip_prefix("token:") {
                    row["token"] = json!(id);
                    if let Some(token) = self.tokens.0.iter().find(|t| t.id == id) {
                        row["name"] = json!(token.name);
                        token.limits.clone()
                    } else {
                        self.policy.ai.limits.clone()
                    }
                } else if let Some(id) = account.strip_prefix("cap:") {
                    row["cap"] = json!(id);
                    self.caps
                        .limits_for(id)
                        .unwrap_or_else(|| self.policy.ai.limits.clone())
                } else {
                    self.policy.ai.limits.clone()
                };
                let meter = self.usage.snapshot(Service::Ai, account, &limits, now);
                row["period"] = json!(meter.overflow_period.unwrap_or(limits.period));
                row["period_start"] = json!(meter.period_start);
                row["requests"] = json!(meter.requests);
                row["output_chars"] = json!(meter.output_chars);
                row["limits"] = json!(limits);
                ai.push(row);
            }
        }
        ai.sort_by(|a, b| a["account"].as_str().cmp(&b["account"].as_str()));
        let mut escrow = Vec::new();
        if service != Some(Service::Ai) {
            for (node, stored) in crate::escrow::owner_usage() {
                let did = peers
                    .iter()
                    .find(|(_, _, did)| crate::identity::did_has_node_id(did, &node))
                    .map(|(_, _, d)| d.clone());
                let principal = Principal {
                    node: node.clone(),
                    did: did.clone(),
                    person: None,
                    chain_dids: Vec::new(),
                };
                escrow.push(json!({
                    "node": node,
                    "did": did,
                    "stored_bytes": stored,
                    "limit": self.policy.escrow.limits_for(&principal).max_stored_bytes,
                }));
            }
        }
        json!({"ai": ai, "escrow": escrow})
    }

    fn command(&mut self, cmd: &str, args: &Value, now: DateTime<Utc>) -> Result<Value> {
        ensure!(args.is_object(), "arguments must be an object");
        match cmd {
            "authz.show" => {
                let mut show = json!({"policy": self.policy, "tokens": self.tokens.0.iter().map(ApiToken::info).collect::<Vec<_>>()});
                if !self.faults.is_empty() {
                    show["recovery"] = json!(self.faults);
                }
                return Ok(show);
            }
            "authz.token.list" => {
                return Ok(json!(
                    self.tokens.0.iter().map(ApiToken::info).collect::<Vec<_>>()
                ));
            }
            "authz.usage" => return Ok(self.usage_rows(optional_field(args, "service")?, now)),
            "authz.grant.list" => {
                let filter: Option<Service> = optional_field(args, "service")?;
                let mut grants = Vec::new();
                for service in [Service::Ai, Service::Escrow] {
                    if filter.is_some_and(|s| s != service) {
                        continue;
                    }
                    let policy = self.policy.service(service);
                    for rule in policy.allow.iter().filter(|r| r.active(now)) {
                        grants.push(grant_info(service, rule, policy));
                    }
                }
                return Ok(json!(grants));
            }
            "authz.events" => return self.events_query(args)?.run(),
            "authz.peers" => {
                return Ok(json!(
                    crate::net::peer_auth::verified_peers()
                        .into_iter()
                        .map(|(room, node, did)| json!({"room": room, "node": node, "did": did}))
                        .collect::<Vec<_>>()
                ));
            }
            _ => {}
        }

        // Persist a complete validated mutation before exposing it to running services.
        let mut next = self.clone();
        let (result, file) = match cmd {
            "authz.issuer.add" | "authz.issuer.remove" => {
                let did: String = field(args, "did")?;
                crate::identity::pubkey_from_did(&did)?;
                let issuers = &mut next.policy.service_mut(field(args, "service")?).issuers;
                if cmd.ends_with(".add") && !issuers.contains(&did) {
                    ensure!(
                        issuers.len() < policy::MAX_ENTRIES,
                        "too many capability issuers"
                    );
                    issuers.push(did);
                } else if cmd.ends_with(".remove") {
                    issuers.retain(|d| d != &did);
                }
                (None, "policy.json")
            }
            "authz.mode.set" => {
                next.policy.service_mut(field(args, "service")?).mode = field(args, "mode")?;
                (None, "policy.json")
            }
            "authz.grant.put" | "authz.grant.remove" => {
                let service = field(args, "service")?;
                let subject: String = field(args, "subject")?;
                policy::validate_subject(&subject)?;
                let policy = next.policy.service_mut(service);
                if cmd.ends_with(".put") {
                    let rule = Rule {
                        subject: subject.clone(),
                        expires_at: expiry(args, now)?,
                        note: optional_field(args, "note")?,
                    };
                    let limits: Option<Limits> = optional_field(args, "limits")?;
                    policy.allow.retain(|r| r.active(now));
                    if let Some(existing) = policy.allow.iter_mut().find(|r| r.subject == subject) {
                        *existing = rule.clone();
                    } else {
                        policy.allow.push(rule.clone());
                    }
                    if let Some(limits) = limits {
                        if let Some(existing) =
                            policy.overrides.iter_mut().find(|r| r.subject == subject)
                        {
                            existing.limits = limits;
                        } else {
                            policy.overrides.push(LimitOverride { subject, limits });
                        }
                    } else {
                        policy.overrides.retain(|r| r.subject != subject);
                    }
                    (Some(grant_info(service, &rule, policy)), "policy.json")
                } else {
                    let count = policy.allow.len() + policy.overrides.len();
                    policy.allow.retain(|r| r.subject != subject);
                    policy.overrides.retain(|r| r.subject != subject);
                    let removed = policy.allow.len() + policy.overrides.len() != count;
                    (Some(json!({"removed": removed})), "policy.json")
                }
            }
            "authz.allow.add" | "authz.deny.add" | "authz.allow.remove" | "authz.deny.remove" => {
                let subject: String = field(args, "subject")?;
                policy::validate_subject(&subject)?;
                let policy = next.policy.service_mut(field(args, "service")?);
                let rules = if cmd.starts_with("authz.allow.") {
                    &mut policy.allow
                } else {
                    &mut policy.deny
                };
                rules.retain(|r| r.active(now));
                if cmd.ends_with(".add") {
                    let rule = Rule {
                        subject: subject.clone(),
                        expires_at: expiry(args, now)?,
                        note: optional_field(args, "note")?,
                    };
                    ensure!(
                        rule.note.as_ref().is_none_or(|n| n.chars().count() <= 200),
                        "note exceeds 200 characters"
                    );
                    if let Some(existing) = rules.iter_mut().find(|r| r.subject == subject) {
                        *existing = rule;
                    } else {
                        ensure!(
                            rules.len() < policy::MAX_ENTRIES,
                            "too many policy rules (maximum {})",
                            policy::MAX_ENTRIES
                        );
                        rules.push(rule);
                    }
                } else {
                    rules.retain(|r| r.subject != subject);
                }
                (None, "policy.json")
            }
            "authz.limits.set" => {
                let subject: Option<String> = optional_field(args, "subject")?;
                let policy = next.policy.service_mut(field(args, "service")?);
                let limits = args.get("limits").context("missing `limits`")?;
                if let Some(subject) = subject {
                    policy::validate_subject(&subject)?;
                    if limits.is_null() {
                        policy.overrides.retain(|r| r.subject != subject);
                    } else {
                        let limits: Limits =
                            serde_json::from_value(limits.clone()).context("invalid `limits`")?;
                        if let Some(existing) =
                            policy.overrides.iter_mut().find(|r| r.subject == subject)
                        {
                            existing.limits = limits;
                        } else {
                            ensure!(
                                policy.overrides.len() < policy::MAX_ENTRIES,
                                "too many limit overrides"
                            );
                            policy.overrides.push(LimitOverride { subject, limits });
                        }
                    }
                } else {
                    policy.limits =
                        serde_json::from_value(limits.clone()).context("invalid `limits`")?;
                }
                (None, "policy.json")
            }
            "authz.api.set" => {
                next.policy.api.require_token = field(args, "require_token")?;
                (None, "policy.json")
            }
            "authz.usage.reset" => {
                let service = field(args, "service")?;
                let account: Option<String> = optional_field(args, "account")?;
                let meters = next.usage.meters_mut(service);
                let count = if let Some(account) = &account {
                    usize::from(meters.remove(account).is_some())
                } else {
                    let count = meters.len();
                    meters.clear();
                    count
                };
                let before = next.usage.grants.len();
                next.usage.grants.retain(|key, meter| {
                    meter.grant_use.as_deref() != Some(service.purpose().as_str())
                        || account
                            .as_ref()
                            .is_some_and(|account| account.strip_prefix("grant:") != Some(key))
                });
                let count = count + before - next.usage.grants.len();
                (Some(json!({"reset": count})), "usage.json")
            }
            "authz.token.create" => {
                let (secret, token) = next.tokens.create(
                    field(args, "name")?,
                    optional_field(args, "models")?.unwrap_or_default(),
                    optional_field(args, "limits")?.unwrap_or_default(),
                    expiry(args, now)?,
                    optional_field(args, "scopes")?,
                    now,
                )?;
                (
                    Some(json!({"token": secret, "info": token.info()})),
                    "tokens.json",
                )
            }
            "authz.token.update" | "authz.token.revoke" | "authz.token.delete" => {
                let id: String = field(args, "id")?;
                let token = next
                    .tokens
                    .0
                    .iter_mut()
                    .find(|t| t.id == id)
                    .context("unknown API token id")?;
                if cmd == "authz.token.delete" {
                    next.tokens.0.retain(|t| t.id != id);
                    (Some(json!({"deleted": true})), "tokens.json")
                } else {
                    if cmd == "authz.token.revoke" {
                        token.revoked_at = Some(now);
                    } else {
                        ensure!(
                            args.get("scopes").is_none(),
                            "token scopes cannot be changed"
                        );
                        if args.get("name").is_some() {
                            token.name = field(args, "name")?;
                        }
                        if args.get("models").is_some() {
                            token.models = field(args, "models")?;
                        }
                        if args.get("limits").is_some() {
                            token.limits = field(args, "limits")?;
                        }
                        if args.get("expires_at").is_some() || args.get("ttl_secs").is_some() {
                            token.expires_at = expiry(args, now)?;
                        }
                    }
                    token.validate()?;
                    (Some(token.info()), "tokens.json")
                }
            }
            _ => bail!("unknown authorization command: {cmd}"),
        };
        match file {
            "policy.json" => {
                next.policy.prune(now);
                next.policy.validate()?;
                next.save(file, &next.policy)?;
            }
            "tokens.json" => {
                next.tokens.validate()?;
                next.save(file, &next.tokens)?;
                next.tokens_dirty = false;
            }
            _ => {
                next.save(file, &next.usage)?;
                next.usage_dirty = false;
            }
        }
        let result = result.unwrap_or_else(|| json!(next.policy));
        *self = next;
        Ok(result)
    }
}

impl Store {
    fn events_query(&self, args: &Value) -> Result<events::Query> {
        let after = optional_field(args, "after")?.unwrap_or(0);
        let limit = optional_field(args, "limit")?.unwrap_or(100);
        ensure!(
            (1..=1000).contains(&limit),
            "limit must be between 1 and 1000"
        );
        Ok(self.events.plan(self.dir.as_deref(), after, limit))
    }
}

fn grant_info(service: Service, rule: &Rule, policy: &ServicePolicy) -> Value {
    let limits = policy
        .overrides
        .iter()
        .find(|r| r.subject == rule.subject)
        .map(|r| &r.limits);
    json!({"service": service, "subject": rule.subject, "expires_at": rule.expires_at,
        "note": rule.note, "limits": limits})
}

fn field<T: DeserializeOwned>(args: &Value, key: &str) -> Result<T> {
    serde_json::from_value(
        args.get(key)
            .with_context(|| format!("missing `{key}`"))?
            .clone(),
    )
    .with_context(|| format!("invalid `{key}`"))
}

fn optional_field<T: DeserializeOwned>(args: &Value, key: &str) -> Result<Option<T>> {
    match args.get(key) {
        Some(value) if !value.is_null() => serde_json::from_value(value.clone())
            .map(Some)
            .with_context(|| format!("invalid `{key}`")),
        _ => Ok(None),
    }
}

fn expiry(args: &Value, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
    let expires_at: Option<DateTime<Utc>> = optional_field(args, "expires_at")?;
    let ttl: Option<i64> = optional_field(args, "ttl_secs")?;
    ensure!(
        expires_at.is_none() || ttl.is_none(),
        "use either expires_at or ttl_secs"
    );
    const MAX_TTL: i64 = 10 * 366 * 24 * 60 * 60;
    if let Some(ttl) = ttl {
        ensure!(
            (60..=MAX_TTL).contains(&ttl),
            "ttl_secs must be between 60 seconds and 10 years"
        );
        return Ok(Some(
            now.checked_add_signed(Duration::seconds(ttl))
                .context("expiry is out of range")?,
        ));
    }
    if let Some(expiry) = expires_at {
        let duration = expiry.signed_duration_since(now);
        ensure!(
            duration > Duration::zero() && duration <= Duration::seconds(MAX_TTL),
            "expires_at must be in the future within 10 years"
        );
    }
    Ok(expires_at)
}

/// A state file that could not be used at startup.
#[derive(Clone, Debug, Serialize)]
struct Fault {
    file: &'static str,
    problem: &'static str,
    /// Access is refused, rather than opened, until the file is repaired.
    restricted: bool,
    /// The original must not be replaced: it still restricts access, or no
    /// copy of it could be kept.
    #[serde(skip)]
    keep: bool,
}

/// Files whose loss would widen access. They are never reset automatically.
const RESTRICTING: [&str; 2] = ["policy.json", delegation::BLOCKED];

fn load_or_recover<T: DeserializeOwned + Default>(
    dir: &Path,
    file: &'static str,
    now: DateTime<Utc>,
    faults: &mut Vec<Fault>,
    validate: impl FnOnce(&T) -> Result<()>,
) -> T {
    let path = dir.join(file);
    let restricted = RESTRICTING.contains(&file);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        // A dangling link is configured state that is out of reach, not a first run.
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && std::fs::symlink_metadata(&path)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return T::default();
        }
        Err(error) => {
            tracing::warn!(file, restricted, %error, "cannot read authorization state; leaving it untouched");
            faults.push(Fault {
                file,
                problem: "unreadable",
                restricted,
                keep: true,
            });
            return T::default();
        }
    };
    let parsed = serde_json::from_slice(&bytes)
        .context("invalid authorization state")
        .and_then(|value| {
            validate(&value)?;
            Ok(value)
        });
    match parsed {
        Ok(value) => {
            crate::statefile::restrict_existing(&path);
            value
        }
        Err(_) => {
            tracing::warn!(
                file,
                restricted,
                "corrupt authorization state; preserving a copy"
            );
            let preserved = preserve_corrupt(dir, file, &bytes, now);
            if let Err(error) = &preserved {
                tracing::warn!(file, %error, "failed to preserve corrupt authorization state");
            }
            faults.push(Fault {
                file,
                problem: "corrupt",
                restricted,
                keep: restricted || preserved.is_err(),
            });
            T::default()
        }
    }
}

/// Keeps one copy per distinct content: a file awaiting repair is seen again
/// on every start.
fn preserve_corrupt(dir: &Path, file: &str, bytes: &[u8], now: DateTime<Utc>) -> Result<()> {
    let prefix = format!("{file}.corrupt-");
    let known = std::fs::read_dir(dir)?.filter_map(|e| e.ok()).any(|entry| {
        entry.file_name().to_string_lossy().starts_with(&prefix)
            && entry
                .metadata()
                .is_ok_and(|m| m.len() == bytes.len() as u64)
            && std::fs::read(entry.path()).is_ok_and(|copy| copy == bytes)
    });
    if known {
        return Ok(());
    }
    crate::statefile::write_private(
        &dir.join(format!(
            "{prefix}{}-{:08x}",
            now.timestamp_millis(),
            rand::random::<u32>()
        )),
        bytes,
    )
}

/// Refuses access when the state directory itself is unavailable, because a
/// policy may exist there.
pub fn init_failed() {
    let mut store = STORE.lock().expect("authz store lock");
    if store.dir.is_none() {
        *store = Store::unavailable();
    }
}

pub fn init(data_dir: &Path) -> Result<()> {
    let mut store = STORE.lock().expect("authz store lock");
    if store.dir.is_none() {
        *store = Store::load(data_dir, Utc::now())?;
    }
    Ok(())
}

pub fn flush() {
    STORE
        .lock()
        .expect("authz store lock")
        .flush_best_effort(Utc::now());
}

pub fn start(identity: Arc<crate::identity::Identity>, runtime: tokio::runtime::Handle) {
    delegation::start(identity, runtime);
}

/// DIDs whose state records matter here: rule subjects and trusted issuers.
pub fn known_roots() -> Vec<String> {
    let store = STORE.lock().expect("authz store lock");
    let mut roots = store
        .local_did
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    for policy in [&store.policy.ai, &store.policy.escrow] {
        roots.extend(policy.issuers.iter().cloned());
        roots.extend(
            policy
                .allow
                .iter()
                .chain(&policy.deny)
                .map(|rule| &rule.subject)
                .chain(policy.overrides.iter().map(|rule| &rule.subject))
                .filter(|subject| subject.starts_with("did:key:"))
                .cloned(),
        );
    }
    drop(store);
    if let Ok(Some(member)) = crate::identity::join::membership() {
        roots.insert(member.root);
    }
    if let Some(state) = crate::daemon::running_state() {
        roots.extend(
            state
                .config()
                .tunnel
                .allow_peers
                .into_iter()
                .filter(|did| mist_auth::did::verifying_key(did).is_ok()),
        );
    }
    roots.into_iter().collect()
}

pub fn resolve_person(
    peer: &AuthenticatedPeer,
    purpose: Purpose,
    action: &str,
    resource: &str,
) -> PersonCheck {
    let store = STORE.lock().expect("authz store lock");
    let request = delegation::Request {
        purpose,
        action,
        resource,
        owner: None,
        now: Utc::now(),
        grants_available: !crate::auth_state::blocked(),
    };
    crate::auth_state::with(|states| delegation::resolve_person(&store, peer, request, states))
}

/// Charges the Grant used for a person's tunnel allow rule after checking it again.
pub fn authorize_tunnel_grant(
    peer: &AuthenticatedPeer,
    person: Option<&str>,
    action: &str,
    resource: &str,
) -> bool {
    let mut store = STORE.lock().expect("authz store lock");
    let request = delegation::Request {
        purpose: Purpose::Tunnel,
        action,
        resource,
        owner: None,
        now: Utc::now(),
        grants_available: !crate::auth_state::blocked(),
    };
    let choices = crate::auth_state::with(|states| {
        store
            .candidates(peer.did(), request, states)
            .into_iter()
            .filter(|c| person.map_or(c.guest, |person| c.person == person))
            .map(|c| usage::grant_charges(c.grant))
            .collect::<Vec<_>>()
    });
    for meters in choices {
        if (meters.is_empty() || store.meters_available())
            && store.usage.reserve_grants(&meters, 0, request.now).is_ok()
        {
            store.usage_dirty |= !meters.is_empty();
            return true;
        }
    }
    false
}

pub fn access_allowed(service: Service, from: &Sender) -> bool {
    let mut principal = Principal::from(from);
    let store = STORE.lock().expect("authz store lock");
    let now = Utc::now();
    if let Some(holder) = &principal.did {
        if crate::auth_state::with(|states| capability::stopped(states, holder, service.purpose()))
        {
            return false;
        }
        principal.chain_dids = store.chain_dids(holder);
    }
    let policy = store.policy.service(service);
    !policy.denied(&principal, now)
        && (policy.access_allowed(&principal, now)
            || store.presented_access_allowed(service, &principal, now))
}

/// Whether [`authorize_p2p_owned`] would allow this, without recording usage.
pub fn peer_allowed(
    service: Service,
    action: Action,
    from: &Sender,
    resource: Option<&str>,
    resource_owner: Option<&str>,
) -> bool {
    let mut principal = Principal::from(from);
    let store = STORE.lock().expect("authz store lock");
    let request = delegation::Request {
        purpose: service.purpose(),
        action: action.grant_action(),
        resource: resource.unwrap_or("*"),
        owner: resource_owner,
        now: Utc::now(),
        grants_available: !crate::auth_state::blocked(),
    };
    crate::auth_state::with(|states| {
        if let Some(holder) = &principal.did {
            if capability::stopped(states, holder, request.purpose) {
                return false;
            }
            principal.chain_dids = store.chain_dids(holder);
        }
        let policy = store.policy.service(service);
        if policy.denied(&principal, request.now) {
            return false;
        }
        policy.access_allowed(&principal, request.now)
            || principal.did.as_deref().is_some_and(|holder| {
                store
                    .candidates(holder, request, states)
                    .into_iter()
                    .any(|candidate| {
                        let mut resolved = principal.clone();
                        resolved.person = Some(candidate.person);
                        candidate.guest || policy.explicitly_allowed(&resolved, request.now)
                    })
            })
    })
}

pub fn authorize_p2p(
    service: Service,
    action: Action,
    from: &Sender,
    resource: Option<&str>,
) -> std::result::Result<Authorized, Denied> {
    authorize_p2p_owned(service, action, from, resource, None, 0)
}

pub fn authorize_p2p_owned(
    service: Service,
    action: Action,
    from: &Sender,
    resource: Option<&str>,
    resource_owner: Option<&str>,
    stored_bytes: u64,
) -> std::result::Result<Authorized, Denied> {
    let principal = Principal::from(from);
    let mut store = STORE.lock().expect("authz store lock");
    let request = delegation::Request {
        purpose: service.purpose(),
        action: action.grant_action(),
        resource: resource.unwrap_or("*"),
        owner: resource_owner,
        now: Utc::now(),
        grants_available: !crate::auth_state::blocked(),
    };
    let result = crate::auth_state::with(|states| {
        store.authorize_peer_owned(service, action, principal, request, states, stored_bytes)
    });
    if let Ok(authorized) = &result {
        tracing::debug!(?authorized.principal, ?service, ?action, "authorized peer");
    }
    result
}

#[cfg(test)]
pub fn escrow_byte_limit(principal: &Principal) -> Option<u64> {
    STORE
        .lock()
        .expect("authz store lock")
        .policy
        .escrow
        .limits_for(principal)
        .max_stored_bytes
}

impl Authorized {
    pub fn escrow_storage(&self, fallback: &str) -> (String, Option<u64>) {
        let owner = self
            .principal
            .as_ref()
            .and_then(|p| p.person.as_deref())
            .map(crate::identity::node_id_for_did)
            .unwrap_or_else(|| fallback.to_owned());
        (owner, self.limits.max_stored_bytes)
    }
}

pub fn authorize_api(
    authorization: Option<&str>,
    model: Option<&str>,
) -> std::result::Result<Authorized, Denied> {
    STORE
        .lock()
        .expect("authz store lock")
        .authorize_api(authorization, model, Utc::now())
}

/// Authorizes control-plane requests independently of the inference API policy.
#[allow(dead_code)] // Used by the service HTTP layer.
pub fn authorize_service(
    authorization: Option<&str>,
    scope: Scope,
) -> std::result::Result<String, Denied> {
    STORE
        .lock()
        .expect("authz store lock")
        .authorize_service(authorization, scope, Utc::now())
}

/// Whether the local OpenAI-compatible API refuses requests without a live token.
pub fn api_token_required() -> bool {
    STORE
        .lock()
        .expect("authz store lock")
        .policy
        .api
        .require_token
}

pub fn api_model_filter(
    authorization: Option<&str>,
) -> std::result::Result<Option<Vec<String>>, Denied> {
    STORE
        .lock()
        .expect("authz store lock")
        .model_filter(authorization, Utc::now())
}

/// Serialises tests that touch the process-wide store.
#[cfg(test)]
pub(crate) static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Resets the process-wide store to the in-memory open default.
#[cfg(test)]
pub(crate) fn test_reset() {
    *STORE.lock().expect("authz store lock") = Store::default();
}

/// Runs a mutating/reading `authz.*` command against the process-wide store
/// without a daemon (no `local` field in `authz.show`).
#[cfg(test)]
pub(crate) fn test_command(cmd: &str, args: Value) -> Result<Value> {
    STORE
        .lock()
        .expect("authz store lock")
        .command(cmd, &args, Utc::now())
}

pub async fn handle(cmd: &str, args: Value, state: &Arc<crate::daemon::AppState>) -> Result<Value> {
    if cmd.starts_with("authz.cap.") {
        return delegation::handle(cmd, args, state).await;
    }
    if cmd == "authz.events" {
        // Scan the log files without holding the store lock.
        let query = STORE
            .lock()
            .expect("authz store lock")
            .events_query(&args)?;
        return tokio::task::spawn_blocking(move || query.run()).await?;
    }
    let local = if cmd == "authz.show" {
        let identity = crate::identity::current(state).await?;
        Some(json!({"node": identity.node_id(), "did": identity.did()}))
    } else {
        None
    };
    let mut result = STORE
        .lock()
        .expect("authz store lock")
        .command(cmd, &args, Utc::now())?;
    if let Some(local) = local {
        result["local"] = local;
    }
    Ok(result)
}
