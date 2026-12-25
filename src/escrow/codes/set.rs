//! The set of vault codes that a root hands to its devices, and how it changes.
//! Rules only: no storage, no clock, no network.

use serde::{Deserialize, Serialize};

/// Clock difference tolerated between a device and the root.
const MAX_AHEAD_MS: i64 = 5 * 60_000;
pub(super) const MAX_PREVIOUS: usize = 32;
/// Devices may bring in codes of their own up to this many previous ones.
const MAX_JOINED: usize = 16;

// Codes open every app's data, so neither type prints them outside of tests.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct Previous {
    pub code: String,
    /// Read-only at the root since the code was replaced.
    pub sealed: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct CodeSet {
    pub at: i64,
    pub code: String,
    pub previous: Vec<Previous>,
}

pub(super) struct Outcome {
    /// The set to save, if it changed.
    pub set: Option<CodeSet>,
    pub reply: bool,
    /// The device's code was left out: too many previous ones already.
    pub full: bool,
}

fn joined(code: &str) -> Previous {
    Previous {
        code: code.to_owned(),
        sealed: false,
    }
}

impl CodeSet {
    pub fn codes(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.code.as_str()).chain(self.previous.iter().map(|p| p.code.as_str()))
    }

    fn holds(&self, code: &str) -> bool {
        self.codes().any(|known| known == code)
    }

    fn next_at(&self, now: i64) -> i64 {
        now.max(self.at + 1)
    }

    /// `new_code` replaces the current code, and everything before it is sealed.
    fn replaced(&self, at: i64, new_code: String) -> Self {
        let previous = self.codes().map(|code| Previous {
            code: code.to_owned(),
            sealed: true,
        });
        Self {
            at,
            code: new_code,
            previous: previous.collect(),
        }
    }

    /// The set after a device was removed. More than [`MAX_PREVIOUS`] codes
    /// drop the oldest.
    pub fn after_removal(&self, now: i64, new_code: String) -> Self {
        let mut set = self.replaced(self.next_at(now), new_code);
        set.previous.truncate(MAX_PREVIOUS);
        set
    }

    /// Marks a previous code as read-only.
    pub fn sealing(&self, now: i64, code: &str) -> Self {
        let mut set = self.clone();
        set.at = self.next_at(now);
        for previous in set.previous.iter_mut().filter(|p| p.code == code) {
            previous.sealed = true;
        }
        set
    }

    pub fn without(&self, now: i64, code: &str) -> Self {
        let mut set = self.clone();
        set.at = self.next_at(now);
        set.previous.retain(|p| p.code != code);
        set
    }
}

/// A device's `hello`: the code it uses, and the `at` of the set it came with.
/// `clean` means that no device was ever removed and no root came before.
pub(super) fn hello(
    set: Option<&CodeSet>,
    clean: bool,
    now: i64,
    new_code: impl FnOnce() -> String,
    at: Option<i64>,
    code: Option<&str>,
) -> Result<Outcome, &'static str> {
    if at.is_some_and(|at| at > now + MAX_AHEAD_MS) {
        return Err("future");
    }
    let changed = |set| Outcome {
        set: Some(set),
        reply: true,
        full: false,
    };
    let same = |reply, full| Outcome {
        set: None,
        reply,
        full,
    };
    let Some(set) = set else {
        return Ok(changed(match code {
            Some(code) if at.is_none() && clean => CodeSet {
                at: now,
                code: code.to_owned(),
                previous: Vec::new(),
            },
            // A removed device may know this code.
            code => CodeSet {
                at: at.map_or(now, |at| now.max(at + 1)),
                code: new_code(),
                previous: code.map(joined).into_iter().collect(),
            },
        }));
    };
    if let Some(at) = at.filter(|at| *at > set.at) {
        // This root forgot sets it had handed out: it was restored from a backup.
        let mut next = set.replaced(now.max(at + 1), new_code());
        if let Some(code) = code.filter(|code| !set.holds(code)) {
            next.previous.insert(0, joined(code));
        }
        next.previous.truncate(MAX_PREVIOUS);
        return Ok(changed(next));
    }
    let Some(code) = code else {
        return Ok(same(true, false));
    };
    if code == set.code {
        return Ok(same(at != Some(set.at), false));
    }
    if set.holds(code) {
        return Ok(same(true, false));
    }
    if set.previous.len() >= MAX_JOINED {
        return Ok(same(true, true));
    }
    let mut next = set.clone();
    next.at = set.next_at(now);
    next.previous.insert(0, joined(code));
    Ok(changed(next))
}
