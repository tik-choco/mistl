use std::collections::HashMap;

use chrono::{DateTime, Datelike, TimeZone, Utc};
use mist_auth::grant::{Grant, Purpose};
use serde::{Deserialize, Serialize};

use super::{Denied, Limits, Period, Service};

pub const MAX_ACCOUNTS: usize = 4096;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Meter {
    pub period_start: DateTime<Utc>,
    pub requests: u64,
    pub output_chars: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub stored_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_period: Option<Period>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_use: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_exp: Option<i64>,
    pub last_seen: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overflow_period: Option<Period>,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            period_start: DateTime::UNIX_EPOCH,
            requests: 0,
            output_chars: 0,
            stored_bytes: 0,
            grant_period: None,
            grant_use: None,
            grant_exp: None,
            last_seen: DateTime::UNIX_EPOCH,
            overflow_period: None,
        }
    }
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl Meter {
    fn within(&self, limits: &Limits, stored_bytes: u64) -> bool {
        limits.max_requests.is_none_or(|max| self.requests < max)
            && limits
                .max_output_chars
                .is_none_or(|max| self.output_chars < max)
            && limits.max_stored_bytes.is_none_or(|max| {
                stored_bytes == 0
                    || self
                        .stored_bytes
                        .checked_add(stored_bytes)
                        .is_some_and(|total| total <= max)
            })
    }

    fn rollover_account(&mut self, account: &str, period: Period, now: DateTime<Utc>) {
        if account != "*" {
            self.rollover(period, now);
            return;
        }
        // Many principals share overflow. Switching between their periods
        // must never clear counters; keep the longest period seen and carry
        // existing usage when it grows. Homogeneous overflow rolls as usual.
        let rank = |p| match p {
            Period::Day => 0,
            Period::Month => 1,
            Period::Total => 2,
        };
        match self.overflow_period {
            Some(old) if rank(period) > rank(old) => {
                self.overflow_period = Some(period);
                self.period_start = period_start(period, now);
            }
            Some(old) => self.rollover(old, now),
            None => {
                self.overflow_period = Some(period);
                self.rollover(period, now);
            }
        }
    }

    fn rollover(&mut self, period: Period, now: DateTime<Utc>) {
        let start = period_start(period, now);
        if self.period_start != start {
            self.period_start = start;
            self.requests = 0;
            self.output_chars = 0;
            self.stored_bytes = 0;
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct GrantCharge {
    key: String,
    pub(super) limits: Limits,
    expires: i64,
    purpose: Purpose,
}

pub(super) fn grant_charges(grant: &Grant) -> Vec<GrantCharge> {
    grant
        .links()
        .iter()
        .filter_map(|link| {
            Some(GrantCharge {
                key: format!("{}/{}", link.issuer, link.id),
                limits: link.limit?.into(),
                expires: link.exp,
                purpose: link.purpose,
            })
        })
        .collect()
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct UsageBook {
    pub ai: HashMap<String, Meter>,
    pub escrow: HashMap<String, Meter>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub grants: HashMap<String, Meter>,
}

impl UsageBook {
    pub fn meters(&self, service: Service) -> &HashMap<String, Meter> {
        match service {
            Service::Ai => &self.ai,
            Service::Escrow => &self.escrow,
        }
    }

    pub fn meters_mut(&mut self, service: Service) -> &mut HashMap<String, Meter> {
        match service {
            Service::Ai => &mut self.ai,
            Service::Escrow => &mut self.escrow,
        }
    }

    pub fn account(&self, service: Service, requested: &str) -> String {
        let meters = self.meters(service);
        if meters.contains_key(requested)
            || meters.len() - usize::from(meters.contains_key("*")) < MAX_ACCOUNTS
        {
            requested.to_owned()
        } else {
            "*".into()
        }
    }

    pub fn check(
        &mut self,
        service: Service,
        account: &str,
        limits: &Limits,
        now: DateTime<Utc>,
    ) -> Result<(), Denied> {
        let meter = self.meters_mut(service).entry(account.into()).or_default();
        meter.rollover_account(account, limits.period, now);
        meter.last_seen = now;
        if limits.max_requests.is_some_and(|max| meter.requests >= max)
            || limits
                .max_output_chars
                .is_some_and(|max| meter.output_chars >= max)
        {
            return Err(Denied::usage_limit());
        }
        Ok(())
    }

    pub fn record(
        &mut self,
        service: Service,
        account: &str,
        limits: &Limits,
        requests: u64,
        output_chars: u64,
        now: DateTime<Utc>,
    ) {
        // An authorization may outlive a reset; resolve the cap again before inserting.
        let account = self.account(service, account);
        let meter = self.meters_mut(service).entry(account.clone()).or_default();
        meter.rollover_account(&account, limits.period, now);
        meter.requests = meter.requests.saturating_add(requests);
        meter.output_chars = meter.output_chars.saturating_add(output_chars);
        meter.last_seen = now;
    }

    pub fn snapshot(
        &self,
        service: Service,
        account: &str,
        limits: &Limits,
        now: DateTime<Utc>,
    ) -> Meter {
        let mut meter = self
            .meters(service)
            .get(account)
            .cloned()
            .unwrap_or_default();
        meter.rollover_account(account, limits.period, now);
        meter
    }

    pub fn can_use(
        &self,
        service: Service,
        account: &str,
        limits: &Limits,
        now: DateTime<Utc>,
    ) -> bool {
        let meter = self.snapshot(service, account, limits, now);
        meter.within(limits, 0)
    }

    pub fn grant_snapshot(&self, key: &str, limits: &Limits, now: DateTime<Utc>) -> Meter {
        let mut meter = self.grants.get(key).cloned().unwrap_or_default();
        meter.rollover(limits.period, now);
        meter
    }

    pub fn reserve_grants(
        &mut self,
        accounts: &[GrantCharge],
        stored_bytes: u64,
        now: DateTime<Utc>,
    ) -> Result<(), Denied> {
        let mut pending = HashMap::new();
        for charge in accounts {
            let limits = &charge.limits;
            let mut meter = self.grant_snapshot(&charge.key, limits, now);
            if meter
                .grant_period
                .is_some_and(|period| period != limits.period)
                || meter
                    .grant_use
                    .as_deref()
                    .is_some_and(|use_| use_ != charge.purpose.as_str())
                || !meter.within(limits, stored_bytes)
            {
                return Err(Denied::usage_limit());
            }
            meter.grant_period = Some(limits.period);
            meter.grant_use = Some(charge.purpose.as_str().into());
            meter.grant_exp = Some(
                meter
                    .grant_exp
                    .map_or(charge.expires, |old| old.max(charge.expires)),
            );
            meter.requests = meter.requests.saturating_add(1);
            meter.stored_bytes = meter.stored_bytes.saturating_add(stored_bytes);
            meter.last_seen = now;
            pending.insert(charge.key.clone(), meter);
        }
        if self.grants.len()
            + pending
                .keys()
                .filter(|key| !self.grants.contains_key(*key))
                .count()
            > MAX_ACCOUNTS
        {
            self.grants.retain(|_, meter| {
                meter
                    .grant_exp
                    .is_some_and(|exp| exp > now.timestamp_millis())
            });
            if self.grants.len()
                + pending
                    .keys()
                    .filter(|key| !self.grants.contains_key(*key))
                    .count()
                > MAX_ACCOUNTS
            {
                return Err(Denied::usage_limit());
            }
        }
        self.grants.extend(pending);
        Ok(())
    }

    pub fn record_grant_output(
        &mut self,
        accounts: &[GrantCharge],
        output_chars: u64,
        now: DateTime<Utc>,
    ) {
        if output_chars == 0 {
            return;
        }
        for charge in accounts {
            if let Some(meter) = self.grants.get_mut(&charge.key) {
                meter.rollover(charge.limits.period, now);
                meter.output_chars = meter.output_chars.saturating_add(output_chars);
                meter.last_seen = now;
            }
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.grants.len() <= MAX_ACCOUNTS
                && self
                    .grants
                    .iter()
                    .all(|(key, meter)| meter.grant_period.is_some()
                        && meter.grant_exp.is_some_and(|t| t >= 0)
                        && meter
                            .grant_use
                            .as_deref()
                            .is_some_and(|name| name.parse::<Purpose>().is_ok())
                        && key.rsplit_once('/').is_some_and(|(did, id)| {
                            mist_auth::did::verifying_key(did).is_ok()
                                && super::capability::valid_id(id)
                        })),
            "invalid grant usage accounts"
        );
        for meters in [&self.ai, &self.escrow] {
            anyhow::ensure!(
                meters.len() - usize::from(meters.contains_key("*")) <= MAX_ACCOUNTS,
                "too many usage accounts"
            );
            for account in meters.keys() {
                anyhow::ensure!(
                    account == "*"
                        || account
                            .strip_prefix("node:")
                            .or_else(|| account.strip_prefix("unverified:"))
                            .is_some_and(crate::identity::is_node_id)
                        || ["token:", "cap:"].iter().any(|prefix| account
                            .strip_prefix(prefix)
                            .is_some_and(|id| !id.is_empty()
                                && id.len() <= 64
                                && id.bytes().all(|b| b.is_ascii_hexdigit()))),
                    "invalid usage account"
                );
            }
        }
        Ok(())
    }
}

pub fn period_start(period: Period, now: DateTime<Utc>) -> DateTime<Utc> {
    match period {
        Period::Day => Utc
            .with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0)
            .unwrap(),
        Period::Month => Utc
            .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
            .unwrap(),
        Period::Total => DateTime::UNIX_EPOCH,
    }
}
