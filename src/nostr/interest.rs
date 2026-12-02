//! What the cluster's clients want from external relays ("interest").
//!
//! The gateway mirrors client subscriptions instead of pulling whole kinds:
//! only filters whose kinds are all in `[nostr] mirror_kinds` (by default
//! mistlib's signaling kinds) are collected -- from local WebSocket clients
//! and, via the cluster, from followers' clients -- and merged into a few
//! broad filters the gateway subscribes with upstream.
//!
//! Merging is a superset: filters with the same `kinds` and the same set of
//! tag letters (and no ids/authors) become one filter with the union of each
//! tag's values. That can let a few extra events through (mistlib's
//! `#d`x`#p` cross product), never fewer, and it keeps the upstream REQ at a
//! handful of filters however many rooms and nodes there are. `since`,
//! `until` and `limit` are dropped -- mirrored kinds are live traffic.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::event::Event;
use super::filter::Filter;

/// Merged filters kept at most; extra groups are dropped (logged by callers).
pub const MAX_FILTERS: usize = 8;
/// Values per tag letter in one merged filter: the parser's own cap, so a
/// merged filter always re-parses (over the mesh and on upstream relays).
pub const MAX_TAG_VALUES: usize = super::filter::MAX_FILTER_VALUES;

pub const ROUTED_KIND: u32 = 25050;
pub const DISCOVERY_KIND: u32 = 25049;

/// Independent delivery reports: stage-1 relays only understand Signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryKind {
    Signal,
    Discovery,
}

impl DeliveryKind {
    pub const ALL: [Self; 2] = [Self::Signal, Self::Discovery];

    pub fn of(kind: u32) -> Option<Self> {
        match kind {
            ROUTED_KIND => Some(Self::Signal),
            DISCOVERY_KIND => Some(Self::Discovery),
            _ => None,
        }
    }
}
pub const MAX_DELIVERY_FILTERS: usize = 64;
pub const MAX_DELIVERY_VALUES: usize = 256;
const MAX_DELIVERY_TAG_BYTES: usize = 8 * 1024;
pub const MAX_DELIVERY_WIRE_BYTES: usize = 16 * 1024;

/// The exact #p/#d projection of one subscription filter. The two conditions
/// are ANDed; separate filters are ORed. Other conditions are deliberately
/// ignored: they may admit extra deliveries, but never exclude a match.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryFilter {
    pub p: Option<Vec<String>>,
    pub d: Option<Vec<String>>,
}

impl DeliveryFilter {
    fn matches(&self, event: &Event) -> bool {
        [("p", &self.p), ("d", &self.d)]
            .into_iter()
            .all(|(name, values)| {
                values.as_ref().is_none_or(|values| {
                    event
                        .tag_values(name)
                        .any(|tag| values.iter().any(|v| v == tag))
                })
            })
    }
}

/// Unlike upstream mirroring, delivery interest must never truncate. An
/// unconstrained filter or any exceeded budget makes the entire report All.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryInterest {
    All,
    Filters(Vec<DeliveryFilter>),
}

impl DeliveryInterest {
    pub fn empty() -> Self {
        Self::Filters(Vec::new())
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Filters(filters) if filters.is_empty())
    }

    pub fn matches(&self, event: &Event) -> bool {
        match self {
            Self::All => true,
            Self::Filters(filters) => filters.iter().any(|filter| filter.matches(event)),
        }
    }

    /// The same validator is used for local construction and remote reports.
    pub fn bounded(filters: &[DeliveryFilter]) -> bool {
        if filters.len() > MAX_DELIVERY_FILTERS {
            return false;
        }
        let mut count = 0;
        let mut bytes = 0;
        for filter in filters {
            if filter.p.is_none() && filter.d.is_none() {
                return false;
            }
            for value in [&filter.p, &filter.d].into_iter().flatten().flatten() {
                count += 1;
                bytes += value.len();
                if count > MAX_DELIVERY_VALUES
                    || bytes > MAX_DELIVERY_TAG_BYTES
                    || value.len() > 1024
                {
                    return false;
                }
            }
        }
        true
    }

    /// All actual local subscriptions, even ones that aren't mirrored.
    pub fn from_filters(filters: &[Filter]) -> Self {
        let mut builder = DeliveryBuilder::default();
        for filter in filters.iter().filter(|filter| {
            filter
                .kinds
                .as_ref()
                .is_none_or(|kinds| kinds.contains(&ROUTED_KIND))
        }) {
            let projected = DeliveryFilter {
                p: filter.tags.get(&'p').cloned(),
                d: filter.tags.get(&'d').cloned(),
            };
            if !builder.add(projected) {
                return Self::All;
            }
        }
        builder.finish()
    }

    /// Union of per-connection projections, retaining the filter boundaries.
    pub fn combine<'a>(sources: impl IntoIterator<Item = &'a Self>) -> Self {
        let mut builder = DeliveryBuilder::default();
        for source in sources {
            let Self::Filters(filters) = source else {
                return Self::All;
            };
            for filter in filters {
                if !builder.add(filter.clone()) {
                    return Self::All;
                }
            }
        }
        builder.finish()
    }

    /// Discovery subscriptions need only a union of their rotating #d scopes.
    /// All other conditions are ignored, including #p and timestamps.
    pub fn from_scope_filters(filters: &[Filter]) -> Self {
        let mut builder = ScopeBuilder::default();
        for filter in filters {
            let Some(kinds) = &filter.kinds else {
                return Self::All;
            };
            if !kinds.contains(&DISCOVERY_KIND) {
                continue;
            }
            let Some(scopes) = filter.tags.get(&'d') else {
                return Self::All;
            };
            if !builder.add(scopes) {
                return Self::All;
            }
        }
        builder.finish()
    }

    pub fn combine_scopes<'a>(sources: impl IntoIterator<Item = &'a Self>) -> Self {
        let mut builder = ScopeBuilder::default();
        for source in sources {
            let Self::Filters(filters) = source else {
                return Self::All;
            };
            for filter in filters {
                let Some(scopes) = &filter.d else {
                    return Self::All;
                };
                if !builder.add(scopes) {
                    return Self::All;
                }
            }
        }
        builder.finish()
    }
}

#[derive(Default)]
struct ScopeBuilder {
    scopes: BTreeSet<String>,
    bytes: usize,
}

impl ScopeBuilder {
    fn add(&mut self, values: &[String]) -> bool {
        for value in values {
            if !self.scopes.contains(value) {
                self.bytes += value.len();
                if self.scopes.len() == MAX_DELIVERY_VALUES
                    || self.bytes > MAX_DELIVERY_TAG_BYTES
                    || value.len() > 1024
                    || value == "*"
                {
                    return false;
                }
                self.scopes.insert(value.clone());
            }
        }
        true
    }

    fn finish(self) -> DeliveryInterest {
        if self.scopes.is_empty() {
            DeliveryInterest::empty()
        } else {
            DeliveryInterest::Filters(vec![DeliveryFilter {
                p: None,
                d: Some(self.scopes.into_iter().collect()),
            }])
        }
    }
}

#[derive(Default)]
struct DeliveryBuilder {
    filters: Vec<DeliveryFilter>,
}

impl DeliveryBuilder {
    fn add(&mut self, mut filter: DeliveryFilter) -> bool {
        for values in [&mut filter.p, &mut filter.d].into_iter().flatten() {
            values.sort_unstable();
            values.dedup();
        }
        if self.filters.contains(&filter) {
            return true;
        }
        self.filters.push(filter);
        DeliveryInterest::bounded(&self.filters)
    }

    fn finish(mut self) -> DeliveryInterest {
        self.filters.sort_unstable();
        DeliveryInterest::Filters(self.filters)
    }
}

/// Whether `filter` is mirrored: it names kinds and all of them are in
/// `kinds`, and it does not pin ids (a one-off lookup, not a feed).
pub fn mirrored(filter: &Filter, kinds: &[u32]) -> bool {
    filter.ids.is_none()
        && filter
            .kinds
            .as_ref()
            .is_some_and(|k| !k.is_empty() && k.iter().all(|kind| kinds.contains(kind)))
}

type GroupKey = (Vec<u32>, Option<Vec<String>>, Vec<char>);

/// Merges mirrored filters into at most [`MAX_FILTERS`] superset filters,
/// deterministically ordered (so an unchanged interest compares equal).
pub fn merge<'a>(filters: impl IntoIterator<Item = &'a Filter>) -> Vec<Filter> {
    let mut groups: BTreeMap<GroupKey, BTreeMap<char, BTreeSet<String>>> = BTreeMap::new();
    for filter in filters {
        let mut kinds = filter.kinds.clone().unwrap_or_default();
        kinds.sort_unstable();
        kinds.dedup();
        let authors = filter.authors.clone().map(|mut a| {
            a.sort();
            a.dedup();
            a
        });
        let letters: Vec<char> = filter.tags.keys().copied().collect();
        let tags = groups.entry((kinds, authors, letters)).or_default();
        for (letter, values) in &filter.tags {
            let set = tags.entry(*letter).or_default();
            for value in values {
                if set.len() < MAX_TAG_VALUES {
                    set.insert(value.clone());
                }
            }
        }
    }
    groups
        .into_iter()
        .take(MAX_FILTERS)
        .map(|((kinds, authors, _), tags)| Filter {
            kinds: Some(kinds),
            authors,
            tags: tags
                .into_iter()
                .map(|(letter, values)| (letter, values.into_iter().collect()))
                .collect(),
            ..Filter::default()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn f(value: serde_json::Value) -> Filter {
        Filter::parse(&value).unwrap()
    }

    #[test]
    fn only_filters_within_the_mirrored_kinds_count() {
        let kinds = [25049, 25050];
        assert!(mirrored(&f(json!({"kinds": [25049]})), &kinds));
        assert!(mirrored(
            &f(json!({"kinds": [25049, 25050], "#d": ["x"]})),
            &kinds
        ));
        assert!(!mirrored(&f(json!({"kinds": [25049, 1]})), &kinds));
        assert!(!mirrored(&f(json!({})), &kinds));
        assert!(!mirrored(&f(json!({"kinds": []})), &kinds));
        assert!(!mirrored(
            &f(json!({"kinds": [25050], "ids": ["a".repeat(64)]})),
            &kinds
        ));
    }

    #[test]
    fn mistlib_style_filters_collapse_to_one_per_kind() {
        let filters = [
            f(json!({"kinds": [25049], "#d": ["r1a", "r1b"], "since": 5})),
            f(json!({"kinds": [25049], "#d": ["r2a"]})),
            f(json!({"kinds": [25050], "#d": ["r1a"], "#p": ["pk1", "s1"]})),
            f(json!({"kinds": [25050], "#d": ["r2a"], "#p": ["pk2", "s2"], "limit": 3})),
            f(json!({"kinds": [25050], "#d": ["r1a"], "#p": ["pk1", "s1"]})),
        ];
        let merged = merge(&filters);
        assert_eq!(merged.len(), 2);
        assert_eq!(
            merged[0],
            f(json!({"kinds": [25049], "#d": ["r1a", "r1b", "r2a"]}))
        );
        assert_eq!(
            merged[1],
            f(json!({"kinds": [25050], "#d": ["r1a", "r2a"], "#p": ["pk1", "pk2", "s1", "s2"]}))
        );
        // Order of input does not matter.
        let mut reversed = filters.to_vec();
        reversed.reverse();
        assert_eq!(merge(&reversed), merged);
    }

    #[test]
    fn different_tag_letters_or_authors_stay_separate_and_output_is_bounded() {
        let filters = [
            f(json!({"kinds": [25050], "#p": ["a"]})),
            f(json!({"kinds": [25050], "#d": ["a"]})),
            f(json!({"kinds": [25050], "authors": ["b".repeat(64)], "#d": ["a"]})),
        ];
        assert_eq!(merge(&filters).len(), 3);
        let many: Vec<Filter> = (0..20)
            .map(|i| f(json!({"kinds": [25049], "authors": [format!("{i:064x}")]})))
            .collect();
        assert_eq!(merge(&many).len(), MAX_FILTERS);
        let wide: Vec<Filter> = (0..2000)
            .map(|i| f(json!({"kinds": [25049], "#d": [format!("{i}")]})))
            .collect();
        assert_eq!(merge(&wide)[0].tags[&'d'].len(), MAX_TAG_VALUES);
    }

    fn signal(p: &str, d: &str) -> Event {
        super::super::event::test_event(
            &[1; 32],
            100,
            ROUTED_KIND,
            vec![vec!["p".into(), p.into()], vec!["d".into(), d.into()]],
            "signal",
        )
    }

    #[test]
    fn delivery_preserves_filter_pairs_and_includes_non_mirrored_subscriptions() {
        let filters = [
            f(json!({"kinds": [25050, 1], "#p": ["a", "sentinel"], "#d": ["one"]})),
            f(json!({"#p": ["b"], "#d": ["two"], "since": 200})),
            f(json!({"kinds": [25049], "#p": ["c"]})),
        ];
        let delivery = DeliveryInterest::from_filters(&filters);
        assert!(delivery.matches(&signal("a", "one")));
        assert!(delivery.matches(&signal("sentinel", "one")));
        assert!(delivery.matches(&signal("b", "two"))); // ignores since
        assert!(!delivery.matches(&signal("a", "two")));
        assert!(!delivery.matches(&signal("b", "one")));
        assert!(!delivery.matches(&signal("c", "one")));
        assert!(
            DeliveryInterest::from_filters(&[f(json!({"#p": ["a"]}))]).matches(&signal("a", "any"))
        );
        assert!(
            DeliveryInterest::from_filters(&[f(json!({"#d": ["one"]}))])
                .matches(&signal("any", "one"))
        );
        let mut reordered = filters.clone();
        reordered.reverse();
        assert_eq!(DeliveryInterest::from_filters(&reordered), delivery);
    }

    #[test]
    fn delivery_never_truncates_or_excludes_unconstrained_filters() {
        for wildcard in [
            json!({}),
            json!({"kinds": [25050], "#e": ["other"]}),
            json!({"kinds": [25050], "ids": ["a".repeat(64)]}),
        ] {
            assert_eq!(
                DeliveryInterest::from_filters(&[f(wildcard)]),
                DeliveryInterest::All
            );
        }
        assert!(DeliveryInterest::from_filters(&[f(json!({"kinds": [25049]}))]).is_empty());
        let many: Vec<_> = (0..=MAX_DELIVERY_FILTERS)
            .map(|i| f(json!({"#p": [format!("{i}")]})))
            .collect();
        assert_eq!(DeliveryInterest::from_filters(&many), DeliveryInterest::All);
        let sources: Vec<_> = many
            .iter()
            .map(|filter| DeliveryInterest::from_filters(std::slice::from_ref(filter)))
            .collect();
        assert_eq!(DeliveryInterest::combine(&sources), DeliveryInterest::All);
        let wide =
            f(json!({"#d": (0..=MAX_DELIVERY_VALUES).map(|i| i.to_string()).collect::<Vec<_>>()}));
        assert_eq!(
            DeliveryInterest::from_filters(&[wide]),
            DeliveryInterest::All
        );
        let too_large = f(
            json!({"#p": (0..10).map(|i| format!("{i}{}", "x".repeat(1023))).collect::<Vec<_>>()}),
        );
        assert_eq!(
            DeliveryInterest::from_filters(&[too_large]),
            DeliveryInterest::All
        );
    }

    #[test]
    fn discovery_projects_only_scopes_and_unions_across_connections() {
        let first = DeliveryInterest::from_scope_filters(&[
            f(json!({"kinds": [25049], "#d": ["prev", "current", "next"], "since": 200})),
            f(json!({"kinds": [25050], "#d": ["signal-only"]})),
        ]);
        let second = DeliveryInterest::from_scope_filters(&[f(json!({
            "kinds": [25049, 1], "#d": ["current", "other"], "#p": ["ignored"]
        }))]);
        let combined = DeliveryInterest::combine_scopes([&first, &second]);
        assert_eq!(
            combined,
            DeliveryInterest::Filters(vec![DeliveryFilter {
                p: None,
                d: Some(
                    ["current", "next", "other", "prev"]
                        .map(String::from)
                        .to_vec()
                ),
            }])
        );
        for scope in ["prev", "current", "next", "other", "signal-only"] {
            let event = super::super::event::test_event(
                &[1; 32],
                100,
                DISCOVERY_KIND,
                vec![vec!["d".into(), scope.into()]],
                "ad",
            );
            assert_eq!(combined.matches(&event), scope != "signal-only");
        }
        assert!(DeliveryInterest::from_scope_filters(&[f(json!({"kinds": [25050]}))]).is_empty());
        assert!(
            DeliveryInterest::from_scope_filters(&[f(json!({"kinds": [25049], "#d": []}))])
                .is_empty()
        );
    }

    #[test]
    fn discovery_wildcard_and_overflow_are_all_not_truncated() {
        for filter in [
            json!({}),
            json!({"#d": ["scope"]}),
            json!({"kinds": [25049], "#p": ["ignored"]}),
            json!({"kinds": [25049], "#d": ["*"]}),
            json!({"kinds": [25049], "#d": (0..=MAX_DELIVERY_VALUES).map(|i| i.to_string()).collect::<Vec<_>>()}),
            json!({"kinds": [25049], "#d": (0..9).map(|i| format!("{i}{}", "x".repeat(1023))).collect::<Vec<_>>()}),
        ] {
            assert_eq!(
                DeliveryInterest::from_scope_filters(&[f(filter)]),
                DeliveryInterest::All
            );
        }
        let sources: Vec<_> = (0..=MAX_DELIVERY_VALUES)
            .map(|i| {
                DeliveryInterest::from_scope_filters(&[f(
                    json!({"kinds": [25049], "#d": [i.to_string()]}),
                )])
            })
            .collect();
        assert_eq!(
            DeliveryInterest::combine_scopes(&sources),
            DeliveryInterest::All
        );
        // Repeated scopes don't spend the budget again.
        assert_eq!(
            DeliveryInterest::combine_scopes(std::iter::repeat_n(
                &sources[0],
                MAX_DELIVERY_VALUES + 1
            )),
            sources[0]
        );
    }
}
