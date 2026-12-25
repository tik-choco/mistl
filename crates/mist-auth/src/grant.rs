use std::str::FromStr;

use ed25519_dalek::{Signature, VerifyingKey};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{DAY, Result, canonical, did, fields, lower_hex, state::StateStore, valid_time};

pub const DOMAIN: &str = "mist-grant/v1\n";
pub const MAX_BYTES: usize = 8192;
pub const MAX_DEPTH: usize = 3;
pub const DEFAULT_LIFETIME_MS: i64 = 7 * DAY;
pub const MAX_LIFETIME_MS: i64 = 14 * DAY;
pub const SHORT_LIFETIME_MS: i64 = DAY;
pub const BROWSER_DEFAULT: [Purpose; 4] = [
    Purpose::Chat,
    Purpose::Profile,
    Purpose::Ai,
    Purpose::Escrow,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Purpose {
    Chat,
    Profile,
    Ai,
    Escrow,
    Tunnel,
    FileSign,
    Agreement,
}

impl Purpose {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Profile => "profile",
            Self::Ai => "ai",
            Self::Escrow => "escrow",
            Self::Tunnel => "tunnel",
            Self::FileSign => "file-sign",
            Self::Agreement => "agreement",
        }
    }

    pub const fn default_lifetime_ms(self) -> i64 {
        match self {
            Self::Chat | Self::Profile => MAX_LIFETIME_MS,
            Self::Tunnel | Self::Agreement => SHORT_LIFETIME_MS,
            _ => DEFAULT_LIFETIME_MS,
        }
    }

    pub const fn max_lifetime_ms(self) -> i64 {
        match self {
            Self::Tunnel | Self::Agreement => SHORT_LIFETIME_MS,
            _ => MAX_LIFETIME_MS,
        }
    }

    pub const fn browser_default(self) -> bool {
        matches!(self, Self::Chat | Self::Profile | Self::Ai | Self::Escrow)
    }

    pub const fn actions(self) -> &'static [&'static str] {
        match self {
            Self::Chat => &["post"],
            Self::Profile => &["publish"],
            Self::Ai => &["infer"],
            Self::Escrow => &["read", "write"],
            Self::Tunnel => &["connect", "stdio"],
            Self::FileSign => &["sign"],
            Self::Agreement => &["accept"],
        }
    }
}

impl FromStr for Purpose {
    type Err = crate::Reject;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "chat" => Ok(Self::Chat),
            "profile" => Ok(Self::Profile),
            "ai" => Ok(Self::Ai),
            "escrow" => Ok(Self::Escrow),
            "tunnel" => Ok(Self::Tunnel),
            "file-sign" => Ok(Self::FileSign),
            "agreement" => Ok(Self::Agreement),
            _ => Err("unknown-purpose"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Relationship {
    Device,
    Guest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Period {
    Day,
    Month,
    Total,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct UsageLimit {
    pub period: Period,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_requests: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_chars: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_stored_bytes: Option<i64>,
}

impl UsageLimit {
    fn maxima(self) -> [Option<i64>; 3] {
        [
            self.max_requests,
            self.max_output_chars,
            self.max_stored_bytes,
        ]
    }

    fn parse(value: &Value) -> Result<Self> {
        if !fields(
            value,
            &["period"],
            &["max_requests", "max_output_chars", "max_stored_bytes"],
        ) {
            return Err("schema");
        }
        let maximum = |key| {
            value
                .get(key)
                .map(|n| timestamp(n).ok_or("schema"))
                .transpose()
        };
        let limit = Self {
            period: match value["period"].as_str() {
                Some("day") => Period::Day,
                Some("month") => Period::Month,
                Some("total") => Period::Total,
                _ => return Err("schema"),
            },
            max_requests: maximum("max_requests")?,
            max_output_chars: maximum("max_output_chars")?,
            max_stored_bytes: maximum("max_stored_bytes")?,
        };
        if limit.maxima().iter().all(Option::is_none) {
            return Err("schema");
        }
        Ok(limit)
    }

    fn narrows(self, parent: Self) -> bool {
        self.period == parent.period
            && parent
                .maxima()
                .into_iter()
                .zip(self.maxima())
                .all(|(max, child)| max.is_none_or(|max| child.is_some_and(|n| n <= max)))
    }
}

#[derive(Debug)]
pub struct Context<'a> {
    pub at: i64,
    pub time_proven: bool,
    pub holder: &'a str,
    pub verifier: &'a str,
    pub purpose: &'a str,
    pub action: &'a str,
    pub resource: &'a str,
    pub trusted_roots: &'a [&'a str],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Identity {
    pub holder: String,
    pub person: String,
    pub authority: String,
}

#[derive(Clone, Debug)]
pub struct Link {
    pub issuer: String,
    pub audience: String,
    pub id: String,
    pub relationship: Relationship,
    pub purpose: Purpose,
    pub actions: Vec<String>,
    pub resource: String,
    pub nbf: i64,
    pub exp: i64,
    pub verifiers: Option<Vec<String>>,
    pub limit: Option<UsageLimit>,
    key: VerifyingKey,
    signature: Signature,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeteringLimit<'a> {
    pub issuer: &'a str,
    pub id: &'a str,
    pub limit: UsageLimit,
}

#[derive(Clone, Debug)]
pub struct Grant {
    document: Value,
    links: Vec<Link>,
}

impl Grant {
    /// Inspect the signed document after shape validation.
    pub fn as_json(&self) -> &Value {
        &self.document
    }

    pub fn to_json(&self) -> Result<String> {
        canonical::serialize(&self.document)
    }

    pub fn signing_string(&self) -> Result<String> {
        canonical::signing_string(DOMAIN, &self.document, "sig")
    }

    /// Links in presented-to-root order.
    pub fn links(&self) -> &[Link] {
        &self.links
    }

    pub fn limits(&self) -> impl Iterator<Item = MeteringLimit<'_>> {
        self.links.iter().filter_map(|link| {
            Some(MeteringLimit {
                issuer: &link.issuer,
                id: &link.id,
                limit: link.limit?,
            })
        })
    }

    pub fn verify(&self, ctx: &Context<'_>, states: &StateStore) -> Result<Identity> {
        let mut audience = ctx.holder;
        let mut document = &self.document;
        for (index, link) in self.links.iter().enumerate() {
            if !valid_time(ctx.at) || !link.valid_at(ctx.at) {
                return Err("time");
            }
            if link.audience != audience {
                return Err("audience");
            }
            if link.purpose.as_str() != ctx.purpose {
                return Err("purpose");
            }
            if !link.actions.iter().any(|action| action == ctx.action) {
                return Err("action");
            }
            if !valid_resource(ctx.resource) || !contains(&link.resource, ctx.resource) {
                return Err("resource");
            }
            if link
                .verifiers
                .as_ref()
                .is_some_and(|allowed| !allowed.iter().any(|did| did == ctx.verifier))
            {
                return Err("verifier");
            }
            if revoked(&self.links[index..], states, ctx) {
                return Err("revoked");
            }
            check_attenuation(link, self.links.get(index + 1))?;
            link.verify(document)?;
            document = &document["par"];
            audience = &link.issuer;
        }
        let authority = audience;
        let guest = self
            .links
            .iter()
            .find(|link| link.relationship == Relationship::Guest);
        if guest.is_some() && !ctx.trusted_roots.contains(&authority) {
            return Err("untrusted-root");
        }
        check_states(&self.links, authority, ctx, states)?;
        Ok(Identity {
            holder: ctx.holder.to_owned(),
            person: guest.map_or(authority, |link| &link.audience).to_owned(),
            authority: authority.to_owned(),
        })
    }

    fn verify_chain(&self, start: usize) -> Result<()> {
        let documents = std::iter::successors(Some(&self.document), |document| document.get("par"));
        for (index, (link, document)) in self.links.iter().zip(documents).enumerate().skip(start) {
            check_attenuation(link, self.links.get(index + 1))?;
            link.verify(document)?;
        }
        Ok(())
    }

    pub(crate) fn check_presentation(&self, holder: &str, now: i64) -> Result<()> {
        if !valid_time(now) || self.links.iter().any(|link| !link.valid_at(now)) {
            return Err("time");
        }
        if self
            .links
            .first()
            .is_none_or(|link| link.audience != holder)
        {
            return Err("audience");
        }
        self.verify_chain(0)
    }
}

impl Link {
    fn verify(&self, document: &Value) -> Result<()> {
        let message = canonical::signing_string(DOMAIN, document, "sig")?;
        did::verify_signature(&self.key, message.as_bytes(), &self.signature)
    }

    fn valid_at(&self, at: i64) -> bool {
        self.nbf - 120_000 <= at && at < self.exp
    }
}

pub fn verify(raw: &[u8], ctx: &Context<'_>, states: &StateStore) -> Result<Identity> {
    check_shape(raw)?.verify(ctx, states)
}

/// Parse the grant without checking signatures or granting any authority.
pub fn check_shape(raw: &[u8]) -> Result<Grant> {
    if raw.len() > MAX_BYTES {
        return Err("size");
    }
    let document = canonical::parse(raw)?;
    let mut links = Vec::with_capacity(MAX_DEPTH);
    let mut current = &document;
    loop {
        if links.len() == MAX_DEPTH {
            return Err("depth");
        }
        links.push(shape(current)?);
        current = &current["par"];
        if current.is_null() {
            break;
        }
    }
    Ok(Grant { document, links })
}

fn timestamp(value: &Value) -> Option<i64> {
    value.as_i64().filter(|&n| valid_time(n))
}

fn strings(value: &Value) -> Option<Vec<String>> {
    let items = value.as_array()?;
    if !(1..=8).contains(&items.len()) {
        return None;
    }
    let items = items
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    items
        .windows(2)
        .all(|pair| pair[0].encode_utf16().cmp(pair[1].encode_utf16()).is_lt())
        .then(|| items.into_iter().map(str::to_owned).collect())
}

fn shape(value: &Value) -> Result<Link> {
    const REQUIRED: &[&str] = &[
        "t", "v", "id", "iss", "aud", "rel", "use", "act", "res", "nbf", "exp", "par", "sig",
    ];
    if !fields(value, REQUIRED, &["to", "lim"])
        || value["t"] != "mist-grant"
        || value["v"] != 1
        || !(value["par"].is_null() || value["par"].is_object())
    {
        return Err("schema");
    }
    let str_field = |field| value[field].as_str().ok_or("schema");
    let id = str_field("id")?;
    let issuer = str_field("iss")?;
    let audience = str_field("aud")?;
    let nbf = timestamp(&value["nbf"]).ok_or("schema")?;
    let exp = timestamp(&value["exp"]).ok_or("schema")?;
    let resource = str_field("res")?;
    let purpose = str_field("use")?;
    let key = did::verifying_key(issuer)?;
    did::verifying_key(audience)?;
    if issuer == audience || nbf >= exp || !valid_resource(resource) || !lower_hex(id, 32) {
        return Err("schema");
    }
    let relationship = match str_field("rel")? {
        "device" => Relationship::Device,
        "guest" => Relationship::Guest,
        _ => return Err("schema"),
    };
    let actions = strings(&value["act"]).ok_or("schema")?;
    let signature = did::signature(str_field("sig")?)?;
    let verifiers = value
        .get("to")
        .map(|to| strings(to).ok_or("schema"))
        .transpose()?;
    for verifier in verifiers.iter().flatten() {
        did::verifying_key(verifier)?;
    }
    let limit = value.get("lim").map(UsageLimit::parse).transpose()?;

    let purpose: Purpose = purpose.parse()?;
    if !actions
        .iter()
        .all(|action| purpose.actions().contains(&action.as_str()))
    {
        return Err("unknown-action");
    }
    match relationship {
        Relationship::Guest
            if !matches!(purpose, Purpose::Ai | Purpose::Escrow | Purpose::Tunnel) =>
        {
            return Err("rel");
        }
        Relationship::Device if value["par"]["rel"] == "device" => return Err("rel"),
        _ => {}
    }
    if exp - nbf > purpose.max_lifetime_ms() {
        return Err("lifetime");
    }
    Ok(Link {
        issuer: issuer.to_owned(),
        audience: audience.to_owned(),
        id: id.to_owned(),
        relationship,
        purpose,
        actions,
        resource: resource.to_owned(),
        nbf,
        exp,
        verifiers,
        limit,
        key,
        signature,
    })
}

fn valid_resource(resource: &str) -> bool {
    if resource.len() > 512 {
        return false;
    }
    let mut segments = resource.split('/').peekable();
    let mut count = 0;
    while let Some(segment) = segments.next() {
        count += 1;
        if count > 8 || !(valid_segment(segment) || segment == "*" && segments.peek().is_none()) {
            return false;
        }
    }
    true
}

fn valid_segment(segment: &str) -> bool {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"._~:-".contains(&byte);
    let upper_hex = |byte| matches!(byte, b'0'..=b'9' | b'A'..=b'F');
    let mut bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    while let Some((&byte, rest)) = bytes.split_first() {
        if plain(byte) {
            bytes = rest;
            decoded.push(byte);
        } else if let [b'%', a, b, rest @ ..] = bytes {
            let mut octet = [0];
            if !upper_hex(*a)
                || !upper_hex(*b)
                || hex::decode_to_slice([*a, *b], &mut octet).is_err()
                || plain(octet[0])
            {
                return false;
            }
            bytes = rest;
            decoded.push(octet[0]);
        } else {
            return false;
        }
    }
    !decoded.is_empty() && std::str::from_utf8(&decoded).is_ok()
}

fn contains(parent: &str, child: &str) -> bool {
    parent == "*"
        || parent == child
        || parent
            .strip_suffix('*')
            .is_some_and(|prefix| child.starts_with(prefix))
}

fn check_attenuation(child: &Link, parent: Option<&Link>) -> Result<()> {
    let Some(parent) = parent else { return Ok(()) };
    if child.issuer == parent.audience
        && child.purpose == parent.purpose
        && child
            .actions
            .iter()
            .all(|action| parent.actions.contains(action))
        && contains(&parent.resource, &child.resource)
        && child.nbf >= parent.nbf
        && child.exp <= parent.exp
        && parent.verifiers.as_ref().is_none_or(|allowed| {
            child
                .verifiers
                .as_ref()
                .is_some_and(|list| list.iter().all(|did| allowed.contains(did)))
        })
        && parent
            .limit
            .is_none_or(|max| child.limit.is_some_and(|limit| limit.narrows(max)))
    {
        Ok(())
    } else {
        Err("attenuation")
    }
}

fn revoked(chain: &[Link], states: &StateStore, ctx: &Context<'_>) -> bool {
    let Some(entry) = chain.first() else {
        return false;
    };
    let historical =
        ctx.time_proven && matches!(entry.purpose, Purpose::FileSign | Purpose::Agreement);
    let applies = |at| !historical || ctx.at >= at;
    states.retired_at(&entry.audience).is_some_and(applies)
        || chain.iter().any(|link| {
            states.retired_at(&link.issuer).is_some_and(applies)
                || states.root(&link.issuer).is_some_and(|root| {
                    root.revocation_overflow()
                        || root.revoked_device_at(&entry.audience).is_some_and(applies)
                        || root.revoked_grant_at(&entry.id).is_some_and(applies)
                })
        })
}

fn check_states(
    chain: &[Link],
    authority: &str,
    ctx: &Context<'_>,
    states: &StateStore,
) -> Result<()> {
    let required = matches!(ctx.purpose, "tunnel" | "agreement");
    if !required && ctx.purpose != "file-sign" {
        return Ok(());
    }
    let mut issuers = vec![authority];
    for link in chain
        .iter()
        .rev()
        .filter(|link| link.relationship == Relationship::Device)
    {
        if !issuers.contains(&link.issuer.as_str()) {
            issuers.push(&link.issuer);
        }
    }
    for issuer in issuers {
        let root = states.root(issuer);
        let record = root.and_then(|root| root.latest_usable(ctx.at));
        if required && record.is_none() {
            return Err("state-unavailable");
        }
        if root.is_some_and(|root| root.conflict_evidence().is_some()) {
            return Err("state-conflict");
        }
        if let Some(record) = record.filter(|_| required) {
            if record.timestamp() < ctx.at - DAY {
                return Err("state-stale");
            }
            for link in chain
                .iter()
                .filter(|link| link.relationship == Relationship::Device && link.issuer == issuer)
            {
                if record
                    .devices()
                    .binary_search_by(|device| device.did.cmp(&link.audience))
                    .is_err()
                {
                    return Err("device-unlisted");
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug)]
pub struct IssueParams<'a> {
    pub id: &'a str,
    pub issuer: &'a str,
    pub audience: &'a str,
    pub relationship: Relationship,
    pub purpose: Purpose,
    pub actions: &'a [&'a str],
    pub resource: &'a str,
    pub nbf: i64,
    pub exp: i64,
    pub parent: Option<&'a Grant>,
    pub verifiers: Option<&'a [&'a str]>,
    pub limit: Option<UsageLimit>,
}

/// Issue the exact request. The caller supplies a fresh random ID and raw signature.
pub fn issue(params: IssueParams<'_>, sign: impl FnOnce(&[u8]) -> Vec<u8>) -> Result<Grant> {
    if params.actions.len() > 8 || params.verifiers.is_some_and(|list| list.len() > 8) {
        return Err("schema");
    }
    if [params.id, params.issuer, params.audience, params.resource]
        .into_iter()
        .chain(params.actions.iter().copied())
        .chain(params.verifiers.into_iter().flatten().copied())
        .any(|field| field.len() > MAX_BYTES)
    {
        return Err("size");
    }
    let mut document = json!({
        "t": "mist-grant", "v": 1, "id": params.id, "iss": params.issuer, "aud": params.audience,
        "rel": params.relationship, "use": params.purpose, "act": params.actions, "res": params.resource,
        "nbf": params.nbf, "exp": params.exp, "par": params.parent.map(Grant::as_json),
        "sig": did::encode_signature(&Signature::from_bytes(&[0; 64])),
    });
    if let Some(verifiers) = params.verifiers {
        document["to"] = json!(verifiers);
    }
    if let Some(limit) = params.limit {
        document["lim"] = json!(limit);
    }
    let mut grant = check_shape(canonical::serialize(&document)?.as_bytes())?;
    let (child, parents) = grant.links.split_first_mut().ok_or("schema")?;
    check_attenuation(child, parents.first())?;
    grant.verify_chain(1)?;
    let message = grant.signing_string()?;
    let child = grant.links.first_mut().ok_or("schema")?;
    child.signature = did::sign(&child.key, message.as_bytes(), sign)?;
    grant.document["sig"] = json!(did::encode_signature(&child.signature));
    Ok(grant)
}
