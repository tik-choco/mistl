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
//! `until` and `limit` are dropped -- mirrored kinds are live traffic. A merge
//! too large for one filter is split, then widened to whole rooms ([`coarsen`]).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::event::Event;
use super::filter::Filter;

/// Merged filters in one cluster report; also the wire limit.
pub const MAX_FILTERS: usize = 8;
/// Merged filters the gateway mirrors for the whole cluster.
pub const MAX_MIRROR_FILTERS: usize = 16;
/// Serialized tag values per merged filter: public relays commonly cap a
/// message at 128 KB.
const MAX_FILTER_BYTES: usize = 60_000;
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
/// unconstrained filter makes the entire report All, and so does a budget
/// still exceeded after widening.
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
            let values = |letter| filter.tags.get(&letter).map(Vec::as_slice);
            builder.add(values('p'), values('d'));
        }
        builder.finish()
    }

    /// Union of per-connection projections, retaining the #p/#d pairs.
    pub fn combine<'a>(sources: impl IntoIterator<Item = &'a Self>) -> Self {
        let mut builder = DeliveryBuilder::default();
        for source in sources {
            let Self::Filters(filters) = source else {
                return Self::All;
            };
            for filter in filters {
                builder.add(filter.p.as_deref(), filter.d.as_deref());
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

/// Filters by their exact #d set. Filters that differ only in #p are one
/// filter with the union of their #p values (`None`: any #p), so clients in
/// the same room share its scopes instead of repeating them.
#[derive(Default)]
struct DeliveryBuilder<'a> {
    filters: BTreeMap<Option<Vec<&'a str>>, Option<BTreeSet<&'a str>>>,
}

impl<'a> DeliveryBuilder<'a> {
    fn add(&mut self, p: Option<&'a [String]>, d: Option<&'a [String]>) {
        let targets = self
            .filters
            .entry(d.map(sorted))
            .or_insert_with(|| Some(BTreeSet::new()));
        match (&mut *targets, p) {
            (Some(targets), Some(p)) => targets.extend(p.iter().map(String::as_str)),
            _ => *targets = None,
        }
    }

    /// Over budget, widen scopes to any #p, longest #p list first, before
    /// giving up on selective delivery. Only the final size counts, so the
    /// result does not depend on the order filters were added in.
    fn finish(self) -> DeliveryInterest {
        let mut filters: Vec<_> = self
            .filters
            .into_iter()
            .map(|(d, p)| DeliveryFilter {
                p: p.map(|p| p.into_iter().map(str::to_owned).collect()),
                d: d.map(|d| d.into_iter().map(str::to_owned).collect()),
            })
            .collect();
        if !DeliveryInterest::bounded(&filters) {
            let mut widen: Vec<_> = (0..filters.len())
                .filter(|&i| filters[i].d.is_some() && filters[i].p.is_some())
                .collect();
            widen.sort_by_key(|&i| std::cmp::Reverse(filters[i].p.as_ref().map_or(0, Vec::len)));
            let fits = widen.into_iter().any(|i| {
                filters[i].p = None;
                DeliveryInterest::bounded(&filters)
            });
            if !fits {
                return DeliveryInterest::All;
            }
        }
        filters.sort_unstable();
        DeliveryInterest::Filters(filters)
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

type GroupKey<'a> = (Vec<u32>, Option<Vec<&'a str>>, Vec<char>);
/// One filter's tags by letter, each with its sorted values.
type Tags<'a> = Vec<(char, Vec<&'a str>)>;

/// Sorted and without repeats, borrowed: a merge runs on every changed
/// subscription and visits those of all connections.
fn sorted(values: &[String]) -> Vec<&str> {
    let mut values: Vec<_> = values.iter().map(String::as_str).collect();
    values.sort_unstable();
    values.dedup();
    values
}

/// Merges mirrored filters into at most `max` superset filters,
/// deterministically ordered (so an unchanged interest compares equal).
pub fn merge<'a>(filters: impl IntoIterator<Item = &'a Filter>, max: usize) -> Vec<Filter> {
    limit(pack(filters), max)
}

/// The second half of [`merge`], for already packed filters.
pub fn limit(mut merged: Vec<Filter>, max: usize) -> Vec<Filter> {
    if merged.len() > max {
        merged = coarsen(&merged);
    }
    if merged.len() > max {
        tracing::warn!(
            filters = merged.len(),
            max,
            "nostr: too many mirrored subscriptions, some are not mirrored"
        );
        merged.truncate(max);
    }
    merged
}

/// A smaller superset: whole rooms (#d) instead of their #p targets, with one
/// kind list, so mistlib's two filters per room need its scopes only once.
pub fn coarsen(filters: &[Filter]) -> Vec<Filter> {
    let mut filters = filters.to_vec();
    let mut kinds = BTreeSet::new();
    let whole_room = |f: &Filter| f.authors.is_none() && f.tags.keys().eq([&'d']);
    for filter in &mut filters {
        if filter.tags.contains_key(&'d') {
            filter.tags.remove(&'p');
        }
        if whole_room(filter) {
            kinds.extend(filter.kinds.iter().flatten().copied());
        }
    }
    for filter in filters.iter_mut().filter(|f| whole_room(f)) {
        filter.kinds = Some(kinds.iter().copied().collect());
    }
    pack(&filters)
}

/// Unions filters of the same shape, starting another one when the size
/// limits are reached. A source filter with several letters is never split:
/// its #d and #p values have to stay together.
pub fn pack<'a>(filters: impl IntoIterator<Item = &'a Filter>) -> Vec<Filter> {
    let mut groups: BTreeMap<GroupKey, BTreeSet<Tags>> = BTreeMap::new();
    for filter in filters {
        let mut kinds = filter.kinds.clone().unwrap_or_default();
        kinds.sort_unstable();
        kinds.dedup();
        let letters = filter.tags.keys().copied().collect();
        let sources = groups
            .entry((kinds, filter.authors.as_deref().map(sorted), letters))
            .or_default();
        match filter.tags.iter().next() {
            Some((letter, values)) if filter.tags.len() == 1 && !values.is_empty() => {
                sources.extend(
                    values
                        .iter()
                        .map(|value| vec![(*letter, vec![value.as_str()])]),
                );
            }
            _ => {
                sources.insert(filter.tags.iter().map(|(l, v)| (*l, sorted(v))).collect());
            }
        }
    }
    let mut result = Vec::new();
    for ((kinds, authors, _), sources) in groups {
        let mut finish = |tags: BTreeMap<char, BTreeSet<&str>>| {
            result.push(Filter {
                kinds: Some(kinds.clone()),
                authors: authors
                    .as_ref()
                    .map(|a| a.iter().map(ToString::to_string).collect()),
                tags: tags
                    .into_iter()
                    .map(|(letter, values)| {
                        (letter, values.into_iter().map(str::to_owned).collect())
                    })
                    .collect(),
                ..Filter::default()
            });
        };
        let mut tags: BTreeMap<char, BTreeSet<&str>> = BTreeMap::new();
        let mut bytes = 0;
        for source in sources {
            let added = |tags: &BTreeMap<char, BTreeSet<&str>>| {
                let mut fits = true;
                let mut added = 0;
                for (letter, values) in &source {
                    let current = tags.get(letter);
                    let new = values
                        .iter()
                        .filter(|value| current.is_none_or(|set| !set.contains(*value)));
                    let mut count = current.map_or(0, BTreeSet::len);
                    for value in new {
                        count += 1;
                        added += value.len() + 3; // quotes and comma
                    }
                    fits &= count <= MAX_TAG_VALUES;
                }
                (fits, added)
            };
            let (fits, mut more) = added(&tags);
            if !tags.is_empty() && (!fits || bytes + more > MAX_FILTER_BYTES) {
                finish(std::mem::take(&mut tags));
                bytes = 0;
                more = added(&tags).1;
            }
            bytes += more;
            for (letter, values) in source {
                tags.entry(letter).or_default().extend(values);
            }
        }
        finish(tags);
    }
    result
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
        let merged = merge(&filters, MAX_FILTERS);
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
        assert_eq!(merge(&reversed, MAX_FILTERS), merged);
    }

    #[test]
    fn different_tag_letters_or_authors_stay_separate_and_output_is_bounded() {
        let filters = [
            f(json!({"kinds": [25050], "#p": ["a"]})),
            f(json!({"kinds": [25050], "#d": ["a"]})),
            f(json!({"kinds": [25050], "authors": ["b".repeat(64)], "#d": ["a"]})),
        ];
        assert_eq!(merge(&filters, MAX_FILTERS).len(), 3);
        let many: Vec<Filter> = (0..20)
            .map(|i| f(json!({"kinds": [25049], "authors": [format!("{i:064x}")]})))
            .collect();
        assert_eq!(merge(&many, MAX_FILTERS).len(), MAX_FILTERS);
        let wide: Vec<Filter> = (0..2000)
            .map(|i| f(json!({"kinds": [25049], "#d": [format!("{i}")]})))
            .collect();
        let merged = merge(&wide, MAX_FILTERS);
        assert_eq!(merged.len(), 2);
        assert!(merged.iter().all(|f| f.tags[&'d'].len() == MAX_TAG_VALUES));
    }

    /// Rooms whose clients all stay reachable through the merged filters.
    fn mirrored_rooms(merged: &[Filter], rooms: usize) -> usize {
        (0..rooms)
            .filter(|&room| {
                let client = room_client(room, 0);
                let own = client.tags[&'p'].last().unwrap();
                client.tags[&'d'].iter().all(|d| {
                    merged.iter().any(|f| {
                        f.kinds.as_ref().unwrap().contains(&25050)
                            && f.tags[&'d'].binary_search(d).is_ok()
                            && f.tags
                                .get(&'p')
                                .is_none_or(|p| p.binary_search(own).is_ok())
                    })
                })
            })
            .count()
    }

    #[test]
    fn large_merges_split_then_widen_without_losing_rooms() {
        let filters = |rooms: usize| -> Vec<Filter> {
            (0..rooms)
                .flat_map(|room| {
                    let client = room_client(room, 0);
                    let ad = f(json!({"kinds": [25049], "#d": client.tags[&'d']}));
                    [ad, client]
                })
                .collect()
        };
        // Truncating at 1000 values used to lose every room over 333.
        for rooms in [100, 334, 1000, 3000] {
            let source = filters(rooms);
            let merged = merge(&source, MAX_MIRROR_FILTERS);
            assert!(merged.len() <= MAX_MIRROR_FILTERS);
            assert_eq!(mirrored_rooms(&merged, rooms), rooms);
            for filter in &merged {
                let bytes: usize = filter.tags.values().flatten().map(|v| v.len() + 3).sum();
                assert!(bytes <= MAX_FILTER_BYTES);
                assert!(mirrored(filter, &[25049, 25050]));
            }
            let mut reversed = source.clone();
            reversed.reverse();
            assert_eq!(merge(&reversed, MAX_MIRROR_FILTERS), merged);
        }
        // While it fits, directed traffic stays constrained to its target.
        let scope = room_client(5, 0).tags[&'d'][0].clone();
        let hits = |rooms| {
            merge(&filters(rooms), MAX_MIRROR_FILTERS)
                .iter()
                .any(|f| f.matches(&signal("stranger", &scope)))
        };
        assert!(!hits(334));
        assert!(hits(3000));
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
            .map(|i| f(json!({"#d": [format!("{i}")]})))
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

    /// mistlib's 25050 filter: three room scopes, own key and three sentinels.
    fn room_client(room: usize, client: usize) -> Filter {
        let tag = |kind: u8, n: usize| format!("{kind:02x}{room:030x}{n:032x}");
        f(json!({
            "kinds": [25050],
            "#d": (0..3).map(|n| tag(1, n)).collect::<Vec<_>>(),
            "#p": (0..3).map(|n| tag(2, n)).chain([tag(3, client)]).collect::<Vec<_>>(),
        }))
    }

    /// Clients that can be added before the report stops being selective.
    fn selective_capacity(client: impl Fn(usize) -> Filter) -> usize {
        let mut filters = Vec::new();
        while DeliveryInterest::from_filters(&filters) != DeliveryInterest::All {
            filters.push(client(filters.len()));
            if filters.len() > 1000 {
                break;
            }
        }
        filters.len() - 1
    }

    #[test]
    fn delivery_shares_room_scopes_and_widens_before_giving_up() {
        // One filter per client used to overflow at 19 clients in both cases.
        assert_eq!(selective_capacity(|i| room_client(i, 0)), 42);
        assert_eq!(selective_capacity(|i| room_client(0, i)), 1000);

        let exact: Vec<_> = (0..122).map(|i| room_client(0, i)).collect();
        let DeliveryInterest::Filters(report) = DeliveryInterest::from_filters(&exact) else {
            panic!("selective report expected");
        };
        assert_eq!(report.len(), 1);
        assert_eq!(report[0].p.as_ref().unwrap().len(), 125);

        // A busy room loses its #p constraint; a small one keeps it.
        let mut filters: Vec<_> = (0..200).map(|i| room_client(0, i)).collect();
        filters.push(room_client(1, 0));
        let report = DeliveryInterest::from_filters(&filters);
        for filter in &filters {
            for p in &filter.tags[&'p'] {
                for d in &filter.tags[&'d'] {
                    assert!(report.matches(&signal(p, d)));
                }
            }
        }
        assert!(report.matches(&signal("stranger", &filters[0].tags[&'d'][0])));
        assert!(!report.matches(&signal("stranger", &filters[200].tags[&'d'][0])));
        assert!(!report.matches(&signal("stranger", "other room")));
        filters.reverse();
        assert_eq!(DeliveryInterest::from_filters(&filters), report);
        // Same result when each client is its own connection.
        let sources: Vec<_> = filters
            .iter()
            .map(|filter| DeliveryInterest::from_filters(std::slice::from_ref(filter)))
            .collect();
        assert_eq!(DeliveryInterest::combine(&sources), report);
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
