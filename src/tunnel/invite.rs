//! Invite links: one string that carries everything a guest needs to reach a
//! service this node serves (room, host node id, forward keys and a label).
//!
//! `mistl://tunnel/<base64url JSON>`. The link only says where to connect. It
//! grants nothing: the host still authorizes every connection through the
//! trust store and the pending queue. It does contain the room id, so it is
//! shared the way a room id is, and parse errors never echo it.
//!
//! What a service *is* (a game, a web app, ...) stays with the application
//! that asked for the link; nothing here depends on it.

use anyhow::{Context, Result, ensure};
use base64::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::tunnel::controller::{
    Direction, ForwardSpec, ForwardState, ForwardStatus, Proto, check_listen_port,
};
use crate::tunnel::forward_args::{
    is_valid_remote_target, listen_bind_addr, listen_host, node_scoped_target, split_node_scope,
};

pub const LINK_PREFIX: &str = "mistl://tunnel/";
const MAX_LINK_LEN: usize = 2048;
const MAX_SERVICES: usize = 8;
const MAX_ROOM_LEN: usize = 256;
const MAX_PEER_LEN: usize = 64;
const MAX_NAME_CHARS: usize = 80;
const INVALID: &str = "invalid invite link; ask for a new one and paste all of it";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Service {
    pub proto: String,
    pub port: u16,
}

impl Service {
    /// Parses a forward key (`tcp:8080`, optionally `@node`). `None` for keys
    /// an invite cannot carry, such as VM or stdio targets.
    fn from_target(target: &str) -> Option<Self> {
        if !is_valid_remote_target(target) {
            return None;
        }
        let (proto, port) = split_node_scope(target).0.split_once(':')?;
        Some(Self {
            proto: proto.to_string(),
            port: port.parse().ok()?,
        })
    }

    pub fn key(&self) -> String {
        format!("{}:{}", self.proto, self.port)
    }
}

// Unknown fields are ignored so a later version can add optional ones; an
// incompatible change raises `v`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invite {
    v: u8,
    pub room: String,
    /// Host node id. Guests pin their forwards to it, so another member of
    /// the room cannot answer in the host's place.
    pub peer: String,
    pub services: Vec<Service>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
}

impl Invite {
    pub fn new(room: String, peer: String, services: Vec<Service>, name: &str) -> Result<Self> {
        let invite = Self {
            v: 1,
            room,
            peer,
            services,
            name: name.trim().to_string(),
        };
        invite.validate()?;
        Ok(invite)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.v == 1,
            "this invite link needs a newer version of mistl"
        );
        ensure!(
            !self.room.is_empty()
                && self.room.len() <= MAX_ROOM_LEN
                && !self.room.chars().any(|c| c.is_whitespace() || hidden(c)),
            "the room id cannot be used in an invite link"
        );
        ensure!(
            !self.peer.is_empty()
                && self.peer.len() <= MAX_PEER_LEN
                && self
                    .peer
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
            "{INVALID}"
        );
        ensure!(
            self.name.chars().count() <= MAX_NAME_CHARS && !self.name.chars().any(hidden),
            "the invite name must be at most {MAX_NAME_CHARS} plain characters on one line"
        );
        ensure!(
            (1..=MAX_SERVICES).contains(&self.services.len()),
            "an invite link holds 1 to {MAX_SERVICES} services"
        );
        for (index, service) in self.services.iter().enumerate() {
            ensure!(
                matches!(service.proto.as_str(), "tcp" | "udp")
                    && service.port > 0
                    && !self.services[..index].contains(service),
                "{INVALID}"
            );
        }
        Ok(())
    }

    pub fn link(&self) -> Result<String> {
        let link = format!(
            "{LINK_PREFIX}{}",
            BASE64_URL_SAFE_NO_PAD.encode(serde_json::to_vec(self)?)
        );
        ensure!(link.len() <= MAX_LINK_LEN, "the invite link is too long");
        Ok(link)
    }

    pub fn parse(link: &str) -> Result<Self> {
        let link = link.trim();
        ensure!(link.len() <= MAX_LINK_LEN, "{INVALID}");
        let bytes = link
            .strip_prefix(LINK_PREFIX)
            .and_then(|body| BASE64_URL_SAFE_NO_PAD.decode(body).ok())
            .context(INVALID)?;
        // Serde errors can quote the input, which holds the room id.
        let invite: Self = serde_json::from_slice(&bytes).ok().context(INVALID)?;
        invite.validate()?;
        Ok(invite)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "room": self.room,
            "peer": self.peer,
            "services": self.services,
            "name": self.name,
        })
    }
}

/// Control characters and the zero-width/bidi ones that could make a label
/// read differently from what it contains.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

/// Picks the services to put in a link from what this node serves now.
/// Without `targets` there must be exactly one candidate, so a link never
/// names a service the user did not mean to share.
pub fn select_services(served: &[String], targets: &[String]) -> Result<Vec<Service>> {
    let mut available: Vec<Service> = Vec::new();
    for service in served.iter().filter_map(|t| Service::from_target(t)) {
        if !available.contains(&service) {
            available.push(service);
        }
    }
    if targets.is_empty() {
        ensure!(
            !available.is_empty(),
            "nothing is served yet; name the service to share, e.g. `mistl tunnel invite 8080`"
        );
        ensure!(
            available.len() == 1,
            "several services are served ({}); name the ones to invite to",
            available
                .iter()
                .map(Service::key)
                .collect::<Vec<_>>()
                .join(", ")
        );
        return Ok(available);
    }
    let mut selected = Vec::new();
    for target in targets {
        let service = Service::from_target(target)
            .with_context(|| format!("{target:?} is not a service (expected e.g. tcp:8080)"))?;
        ensure!(
            available.contains(&service),
            "{} is not served; run `mistl tunnel serve` for it first",
            service.key()
        );
        if !selected.contains(&service) {
            selected.push(service);
        }
    }
    Ok(selected)
}

/// What joining does for one service.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// A working forward is already there.
    Keep(ForwardSpec),
    /// Add this forward, after removing the current one when `replace`.
    Add { spec: ForwardSpec, replace: bool },
}

impl Plan {
    pub fn spec(&self) -> &ForwardSpec {
        match self {
            Self::Keep(spec) | Self::Add { spec, .. } => spec,
        }
    }

    /// Address an application on this machine opens.
    pub fn local(&self) -> String {
        let spec = self.spec();
        listen_bind_addr(&listen_host(&spec.addr), spec.listen_port)
    }
}

/// Decides the local listener of every service in `invite`, given the
/// `current` forwards. Joining again with the same link keeps the addresses,
/// so whatever the user saved in their application goes on working.
pub fn plan(
    invite: &Invite,
    current: &[ForwardStatus],
    other_rooms: &[ForwardStatus],
    listen_port: Option<u16>,
) -> Result<Vec<Plan>> {
    plan_with_probe(invite, current, other_rooms, listen_port, |proto, port| {
        check_listen_port(proto, "", port)
    })
}

fn plan_with_probe(
    invite: &Invite,
    current: &[ForwardStatus],
    other_rooms: &[ForwardStatus],
    listen_port: Option<u16>,
    probe: impl Fn(Proto, i32) -> Result<()>,
) -> Result<Vec<Plan>> {
    ensure!(
        listen_port.is_none() || invite.services.len() == 1,
        "a local port can only be chosen for an invite with one service"
    );
    // Other rooms reserve ports, but only this room can reuse a target.
    let mut taken: Vec<(Proto, i32)> = Vec::new();
    let targets: Vec<String> = invite
        .services
        .iter()
        .map(|service| node_scoped_target(&service.key(), &invite.peer))
        .collect();
    for forward in current.iter().chain(other_rooms) {
        let failed = matches!(forward.state, ForwardState::Error(_));
        if forward.spec.direction == Direction::Connect && !failed {
            taken.push((forward.spec.proto, forward.spec.listen_port));
        }
    }
    let mut plans = Vec::new();
    for (service, target) in invite.services.iter().zip(targets) {
        let existing = current.iter().find(|f| f.spec.target == target);
        if let Some(forward) = existing
            && forward.spec.direction == Direction::Connect
            && forward.state == ForwardState::Listening
            && forward.spec.listen_port > 0
            && listen_port.is_none_or(|port| i32::from(port) == forward.spec.listen_port)
        {
            plans.push(Plan::Keep(forward.spec.clone()));
            continue;
        }
        let proto = Proto::from_name(&service.proto)?;
        let free = |port: i32| {
            ensure!(
                !taken.contains(&(proto, port)),
                "127.0.0.1:{port} is already used by another forward; choose a different port"
            );
            probe(proto, port)
        };
        let port = match listen_port {
            Some(port) => {
                ensure!(port > 0, "the local port must be 1-65535");
                free(port.into())?;
                port.into()
            }
            None => {
                let port = i32::from(service.port);
                // Like the dashboard: privileged ports move up by 10000.
                let first = if port < 1024 { port + 10000 } else { port };
                (first..=(first + 200).min(65535))
                    .chain(49152..=49352)
                    .find(|&port| free(port).is_ok())
                    .with_context(|| format!("no free local port near {first}"))?
            }
        };
        taken.push((proto, port));
        plans.push(Plan::Add {
            spec: ForwardSpec {
                direction: Direction::Connect,
                proto,
                addr: format!("127.0.0.1:{port}"),
                listen_port: port,
                target,
            },
            replace: existing.is_some(),
        });
    }
    Ok(plans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service(proto: &str, port: u16) -> Service {
        Service {
            proto: proto.into(),
            port,
        }
    }

    fn invite(services: Vec<Service>) -> Invite {
        Invite::new(
            "dummy-room".into(),
            "0123456789abcdef".into(),
            services,
            " テスト ",
        )
        .unwrap()
    }

    fn encode(value: Value) -> String {
        format!(
            "{LINK_PREFIX}{}",
            BASE64_URL_SAFE_NO_PAD.encode(value.to_string())
        )
    }

    fn status(spec: ForwardSpec, state: ForwardState) -> ForwardStatus {
        ForwardStatus {
            key: spec.target.clone(),
            spec,
            active_conns: 0,
            bytes_in: 0,
            bytes_out: 0,
            state,
            peers: Vec::new(),
        }
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[test]
    fn link_round_trips() {
        let invite = invite(vec![service("tcp", 8080), service("udp", 8080)]);
        assert_eq!(invite.name, "テスト");
        let link = invite.link().unwrap();
        assert_eq!(Invite::parse(&format!("  {link}\n")).unwrap(), invite);
    }

    #[test]
    fn rejects_bad_links_without_echoing_them() {
        let good =
            json!({"v":1,"room":"secret-room","peer":"abc","services":[{"proto":"tcp","port":80}]});
        Invite::parse(&encode(good.clone())).unwrap();
        for (field, value) in [
            ("v", json!(2)),
            ("room", json!("")),
            ("room", json!("a b")),
            ("room", json!("r".repeat(MAX_ROOM_LEN + 1))),
            ("peer", json!("")),
            ("peer", json!("a@b")),
            ("peer", json!("a b")),
            ("services", json!([])),
            ("services", json!([{"proto":"stdio","port":80}])),
            ("services", json!([{"proto":"tcp","port":0}])),
            ("services", json!([{"proto":"tcp","port":65536}])),
            (
                "services",
                json!([{"proto":"tcp","port":80},{"proto":"tcp","port":80}]),
            ),
            (
                "services",
                (1..=9)
                    .map(|p| json!({"proto":"tcp","port":p}))
                    .collect::<Value>(),
            ),
            ("name", json!("two\nlines")),
            ("name", json!("evil\u{202e}txt")),
            ("name", json!("n".repeat(MAX_NAME_CHARS + 1))),
        ] {
            let mut bad = good.clone();
            bad[field] = value;
            let error = Invite::parse(&encode(bad)).unwrap_err();
            assert!(!format!("{error:#}").contains("secret"), "{field}");
        }
        for bad in ["", "abc12345", "mistl://tunnel/", "mistl://tunnel/%%%"] {
            assert!(Invite::parse(bad).is_err(), "{bad}");
        }
        assert!(Invite::parse(&format!("{LINK_PREFIX}{}", "A".repeat(MAX_LINK_LEN))).is_err());
    }

    #[test]
    fn selects_only_served_and_unambiguous_services() {
        let served = |targets: &[&str]| targets.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        // VM targets are not `proto:port` keys and never count.
        let one = served(&["tcp:8080", "vm-ssh:dummy"]);
        assert_eq!(
            select_services(&one, &[]).unwrap(),
            vec![service("tcp", 8080)]
        );
        let two = served(&["tcp:8080", "udp:9000@self"]);
        assert!(select_services(&two, &[]).is_err());
        assert_eq!(
            select_services(&two, &served(&["udp:9000"])).unwrap(),
            vec![service("udp", 9000)]
        );
        assert!(select_services(&two, &served(&["tcp:1"])).is_err());
        assert!(select_services(&[], &[]).is_err());
    }

    #[test]
    fn joining_again_keeps_the_address_and_replaces_a_failed_forward() {
        let port = free_port();
        let invite = invite(vec![service("tcp", port)]);
        let plans = plan(&invite, &[], &[], None).unwrap();
        let spec = plans[0].spec().clone();
        assert_eq!(spec.target, format!("tcp:{port}@0123456789abcdef"));
        assert!(plans[0].local().starts_with("127.0.0.1:"));

        let listening = status(spec.clone(), ForwardState::Listening);
        assert_eq!(
            plan(&invite, std::slice::from_ref(&listening), &[], None).unwrap(),
            vec![Plan::Keep(spec.clone())]
        );
        let other = free_port();
        assert!(matches!(
            &plan(&invite, &[listening], &[], Some(other)).unwrap()[0],
            Plan::Add { spec, replace: true } if spec.listen_port == i32::from(other)
        ));
        let failed = status(spec, ForwardState::Error("busy".into()));
        assert!(matches!(
            plan(&invite, &[failed], &[], None).unwrap()[0],
            Plan::Add { replace: true, .. }
        ));
    }

    #[test]
    fn another_rooms_identical_forward_reserves_its_port_but_is_never_reused() {
        let link = invite(vec![service("tcp", 18080)]);
        let other = status(
            ForwardSpec {
                direction: Direction::Connect,
                proto: Proto::Tcp,
                addr: "127.0.0.1:18080".into(),
                listen_port: 18080,
                target: node_scoped_target("tcp:18080", &link.peer),
            },
            ForwardState::Listening,
        );
        assert!(plan(&link, &[], std::slice::from_ref(&other), Some(18080)).is_err());
        let plans = plan_with_probe(&link, &[], &[other], None, |_, _| Ok(())).unwrap();
        assert!(matches!(&plans[0], Plan::Add { replace: false, .. }));
        assert_eq!(plans[0].spec().listen_port, 18081);
    }

    #[test]
    fn busy_ports_are_skipped_unless_asked_for() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = held.local_addr().unwrap().port();
        let one = invite(vec![service("tcp", port)]);
        assert_ne!(
            plan(&one, &[], &[], None).unwrap()[0].spec().listen_port,
            i32::from(port)
        );
        assert!(plan(&one, &[], &[], Some(port)).is_err());

        // 22 moves to 10022, so the second service has to give way.
        let two = invite(vec![service("tcp", 22), service("tcp", 10022)]);
        let plans = plan(&two, &[], &[], None).unwrap();
        assert_ne!(plans[0].spec().listen_port, plans[1].spec().listen_port);
        assert!(plan(&two, &[], &[], Some(free_port())).is_err());
    }
}
