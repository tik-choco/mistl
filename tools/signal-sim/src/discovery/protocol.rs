//! Local bootstrap and delivery-reservation state, mirroring mistlib's
//! bootstrap.rs and exchange.rs. None of these methods consult live membership.

use super::*;

const REFRESH_SPAN: Time = 30 * SECOND;
pub(super) const BOOTSTRAP_DELAY: Time = 500;
const MAX_RETRIES: u8 = 3;
const MAX_SESSION_RETRIES: usize = 12;
const MAX_PROBES: usize = 6;

// Nostr created_at is in whole Unix seconds. Offset the simulated epoch by
// one second so zero can still stand for "no signed timestamp".
pub(super) fn signed(at: Time) -> Time {
    at / SECOND * SECOND + SECOND
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Evidence {
    pub(super) refreshed: bool,
    pub(super) latest: Time,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Observation {
    pub(super) evidence: Evidence,
    first: Option<Time>,
}

impl Observation {
    pub(super) fn ad(&mut self, at: Time, joined: Time) {
        let first = self.first.get_or_insert(at);
        *first = (*first).min(at);
        self.evidence.refreshed |= at.saturating_sub(joined) >= REFRESH_SPAN;
        self.activity(at);
    }

    pub(super) fn activity(&mut self, at: Time) {
        self.evidence.latest = self.evidence.latest.max(at);
        self.evidence.refreshed |= self
            .first
            .is_some_and(|first| self.evidence.latest.saturating_sub(first) >= REFRESH_SPAN);
    }

    fn copy_hint(&mut self, hint: Evidence) {
        self.evidence.refreshed |= hint.refreshed;
        self.evidence.latest = self.evidence.latest.max(hint.latest);
        if hint.latest > 0 {
            self.first.get_or_insert(hint.latest);
        }
    }
}

#[derive(Default)]
pub(super) struct Bootstrap {
    pub(super) rounds: u8,
    pub(super) next: Option<Time>,
    pub(super) finished: bool,
    pub(super) observations: HashMap<usize, Observation>,
    probed: HashSet<usize>,
}

impl Bootstrap {
    pub(super) fn open(&self) -> bool {
        !self.finished && self.rounds < 2
    }

    // Return true for a new observation, allowing the simulator to index
    // mailbox recipients by author rather than scan the whole room.
    pub(super) fn ad(&mut self, peer: usize, at: Time, joined: Time, now: Time) -> bool {
        if !self.open() {
            return false;
        }
        self.next.get_or_insert(now + BOOTSTRAP_DELAY);
        let new = !self.observations.contains_key(&peer);
        self.observations.entry(peer).or_default().ad(at, joined);
        new
    }

    pub(super) fn activity(&mut self, peer: usize, at: Time) -> bool {
        if !self.open() {
            return false;
        }
        if let Some(observation) = self.observations.get_mut(&peer) {
            observation.activity(at);
            true
        } else {
            false
        }
    }

    pub(super) fn evidence(&self, peer: usize) -> Evidence {
        self.observations
            .get(&peer)
            .map(|o| o.evidence)
            .unwrap_or_default()
    }

    pub(super) fn stop(&mut self) {
        self.finished = true;
        self.observations.clear();
        self.next = None;
    }

    pub(super) fn poll(
        &mut self,
        now: Time,
        local: usize,
        expires: &[Time],
        requested: &HashSet<usize>,
        connected: usize,
    ) -> Vec<usize> {
        if connected >= TARGET_PEERS {
            self.stop();
        }
        if !self.open() || self.next.is_none_or(|at| at > now) {
            return Vec::new();
        }
        self.observations.retain(|&peer, _| expires[peer] > now);
        // reverse(responder_pubkeys_for(self, all)): forward rank order.
        let mut candidates: Vec<_> = (local + 1..expires.len())
            .chain(0..local)
            .filter(|p| expires[*p] > now && !requested.contains(p) && !self.probed.contains(p))
            .collect();
        candidates.sort_by_key(|p| Reverse(self.evidence(*p)));
        let batch = if connected > 0 {
            1
        } else if self.rounds == 0 {
            4
        } else {
            2
        };
        candidates.truncate(batch.min(MAX_PROBES - self.probed.len()));
        self.probed.extend(candidates.iter().copied());
        self.rounds += 1;
        if self.rounds == 2 {
            // Keep selected hints for exchange reservations, but ignore any
            // subsequent activity/ads in this completed bootstrap window.
            self.observations.retain(|key, _| self.probed.contains(key));
            self.next = None;
        } else {
            self.next = Some(now + BOOTSTRAP_DELAY);
        }
        candidates
    }
}

pub(super) fn retry_delay(retries: u8) -> Time {
    1500 << retries.min(2)
}

#[derive(Debug)]
pub(super) struct Exchange {
    pub(super) next: Time,
    pub(super) retries: u8,
    pub(super) progressed: bool,
    pub(super) queued: bool,
    pub(super) observation: Observation,
    retry_window: Option<Time>,
}

#[derive(Default)]
pub(super) struct Exchanges {
    pub(super) peers: HashMap<usize, Exchange>,
    retries: usize,
    budget_started: Option<Time>,
}

impl Exchanges {
    fn refresh_budget(&mut self, now: Time) {
        let start = self.budget_started.get_or_insert(now);
        if now.saturating_sub(*start) >= TTL {
            *start = now;
            self.retries = 0;
        }
    }

    // Initial reservation or due retry. Queue state and backoff are distinct
    // from discovery-table expiry; completed peers remain suppressed.
    pub(super) fn reserve(&mut self, peer: usize, now: Time) -> bool {
        self.refresh_budget(now);
        if let Some(p) = self.peers.get_mut(&peer) {
            if p.queued
                || p.progressed
                || now < p.next
                || p.retries >= MAX_RETRIES
                || self.retries >= MAX_SESSION_RETRIES
            {
                return false;
            }
            p.retry_window = self.budget_started;
            p.retries += 1;
            self.retries += 1;
            p.next = now + retry_delay(p.retries);
        } else {
            self.peers.insert(
                peer,
                Exchange {
                    next: now + retry_delay(0),
                    retries: 0,
                    progressed: false,
                    queued: false,
                    observation: Observation::default(),
                    retry_window: None,
                },
            );
        }
        true
    }

    pub(super) fn queue(&mut self, peer: usize, hint: Evidence) {
        let p = self.peers.get_mut(&peer).expect("reservation");
        p.observation.copy_hint(hint);
        p.queued = true;
    }

    pub(super) fn release(&mut self, peer: usize, now: Time) {
        let Some(p) = self.peers.get_mut(&peer) else {
            return;
        };
        if p.retries == 0 && !p.progressed {
            self.peers.remove(&peer);
        } else {
            p.queued = false;
            if p.retries > 0 {
                p.retries -= 1;
                if p.retry_window == self.budget_started {
                    self.retries = self.retries.saturating_sub(1);
                }
                p.next = now;
            }
        }
    }

    pub(super) fn sent(&mut self, peer: usize, now: Time) -> u8 {
        let p = self.peers.get_mut(&peer).expect("reservation");
        p.queued = false;
        p.next = now + retry_delay(p.retries);
        p.retries
    }

    pub(super) fn ad(&mut self, peer: usize, at: Time, joined: Time) {
        if let Some(p) = self.peers.get_mut(&peer) {
            p.observation.ad(at, joined);
        }
    }

    pub(super) fn activity(&mut self, peer: usize, at: Time) -> bool {
        if let Some(p) = self.peers.get_mut(&peer) {
            // Completed exchanges can never use evidence again. Do not retain
            // them in the reverse activity index.
            if !p.progressed {
                p.observation.activity(at);
                return true;
            }
        }
        false
    }

    pub(super) fn progress(&mut self, peer: usize) {
        if let Some(p) = self.peers.get_mut(&peer) {
            p.progressed = true;
        }
    }

    pub(super) fn next_due(&self) -> Option<Time> {
        let budget = if self.retries >= MAX_SESSION_RETRIES {
            self.budget_started.unwrap() + TTL
        } else {
            0
        };
        self.peers
            .values()
            .filter(|p| !p.progressed && !p.queued && p.retries < MAX_RETRIES)
            .map(|p| p.next.max(budget))
            .min()
    }

    pub(super) fn poll(
        &mut self,
        now: Time,
        bootstrap: &Bootstrap,
        lexical: impl Fn(usize) -> u64,
    ) -> Vec<usize> {
        self.refresh_budget(now);
        let mut keys: Vec<_> = self.peers.keys().copied().collect();
        keys.sort_unstable_by_key(|&key| {
            let peer = &self.peers[&key];
            let hint = bootstrap.evidence(key);
            // Unlike bootstrap, latest signed evidence wins FIRST. Refresh
            // history only breaks ties; then fewer retries, then pubkey order.
            let evidence = peer.observation.evidence;
            (
                Reverse((
                    evidence.latest.max(hint.latest),
                    evidence.refreshed || hint.refreshed,
                )),
                peer.retries,
                lexical(key),
                key,
            )
        });
        let mut protected = 0;
        let mut due = Vec::new();
        for key in keys {
            let peer = &self.peers[&key];
            if peer.progressed || peer.retries >= MAX_RETRIES {
                continue;
            }
            // Protect one future reservation for each more recent not-yet-due
            // exchange; stale due peers cannot exhaust the shared budget.
            if MAX_SESSION_RETRIES - self.retries <= protected {
                break;
            }
            if self.reserve(key, now) {
                due.push(key);
            } else {
                protected += 1;
            }
        }
        due
    }
}
