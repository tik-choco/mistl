use super::*;
use std::fmt::Write as _;
use std::{fs, io};

fn ratio(n: f64, d: f64) -> f64 {
    if d == 0.0 { 0.0 } else { n / d }
}

fn seconds(ms: Time) -> f64 {
    ms as f64 / SECOND as f64
}

fn nearest_rank(sorted: &[Time], percentile: usize) -> Option<f64> {
    if sorted.is_empty() {
        None
    } else {
        Some(seconds(
            sorted[(percentile * sorted.len()).div_ceil(100) - 1],
        ))
    }
}

fn decimal(value: f64) -> String {
    format!("{value:.6}")
}

fn optional(value: Option<f64>) -> String {
    value.map(decimal).unwrap_or_default()
}

fn short(value: Option<f64>) -> String {
    value
        .map(|v| format!("{v:.2}"))
        .unwrap_or_else(|| "-".into())
}

fn cohort(workload: &Workload) -> impl Iterator<Item = (usize, &Session)> {
    workload.sessions.iter().enumerate().filter(|(_, s)| {
        workload.measured(s.join)
            && (workload.scenario != Scenario::MassDeparture || s.join >= DISRUPTION)
    })
}

#[derive(Debug, PartialEq)]
struct Latency {
    completed: usize,
    missed_60: usize,
    missed_300: usize,
    p50: Option<f64>,
    p95: Option<f64>,
    max: Option<f64>,
}

impl Latency {
    fn new(workload: &Workload, times: &[Option<Time>]) -> Self {
        let mut completed = Vec::new();
        let mut missed_60 = 0;
        let mut missed_300 = 0;
        for (id, session) in cohort(workload) {
            if let Some(at) =
                times[id].filter(|&at| at < session.leave && at <= session.join + FOLLOWUP)
            {
                let delay = at - session.join;
                completed.push(delay);
                missed_60 += usize::from(delay > 60 * SECOND);
            } else {
                missed_60 += 1;
                missed_300 += 1;
            }
        }
        completed.sort_unstable();
        Self {
            completed: completed.len(),
            missed_60,
            missed_300,
            p50: nearest_rank(&completed, 50),
            p95: nearest_rank(&completed, 95),
            max: completed.last().copied().map(seconds),
        }
    }

    fn label(&self) -> String {
        format!(
            "{}/{}/{}",
            short(self.p50),
            short(self.p95),
            short(self.max)
        )
    }

    fn csv(&self, joiners: usize) -> Vec<String> {
        vec![
            self.completed.to_string(),
            optional(self.p50),
            optional(self.p95),
            optional(self.max),
            self.missed_60.to_string(),
            self.missed_300.to_string(),
            decimal(ratio(self.missed_60 as f64, joiners as f64)),
            decimal(ratio(self.missed_300 as f64, joiners as f64)),
        ]
    }

    fn misses(&self, joiners: usize) -> String {
        format!(
            "{:.2}/{:.2}",
            ratio(self.missed_60 as f64 * 100.0, joiners as f64),
            ratio(self.missed_300 as f64 * 100.0, joiners as f64)
        )
    }
}

struct Summary {
    joiners: usize,
    early_leaves: usize,
    first: Latency,
    second: Latency,
    dead: DeadStats,
    graph_samples: usize,
    components_mean: f64,
    components_max: usize,
    components_end: usize,
    largest_mean: f64,
    largest_min: f64,
    largest_end: f64,
    one_component_fraction: f64,
    second_largest_max: usize,
    isolated_end: usize,
    first_all_after_event: Option<f64>,
    recovery: Option<f64>,
    refill_at: Option<f64>,
    post_event_largest_min: Option<f64>,
}

fn largest(p: &GraphPoint) -> f64 {
    ratio(p.largest as f64, p.members as f64)
}

impl Summary {
    fn new(workload: &Workload, data: &ResultData) -> Self {
        let mut joiners = 0;
        let mut early_leaves = 0;
        let mut dead = DeadStats::default();
        for (id, s) in cohort(workload) {
            joiners += 1;
            early_leaves += usize::from(s.leave <= s.join + FOLLOWUP);
            let d = &data.dead[id];
            dead.attempts += d.attempts;
            dead.probes += d.probes;
            dead.retries += d.retries;
            dead.timeouts += d.timeouts;
            dead.timeout_ms += d.timeout_ms;
        }
        let points: Vec<_> = data
            .graph
            .iter()
            .filter(|p| p.at > workload.start && p.at <= workload.end)
            .collect();
        let count = points.len() as f64;
        let end = points.last();
        let mut first_all_after_event = None;
        let mut recovery = None;
        let mut refill_at = None;
        let mut post_event_largest_min = None;
        if matches!(
            workload.scenario,
            Scenario::MassDeparture | Scenario::Reconnect
        ) {
            // Mass departure may briefly leave a connected half-room before
            // new joiners arrive. Also require full replacement arrival for
            // the meaningful recovery measure; report the raw first time too.
            let refill = if workload.scenario == Scenario::MassDeparture {
                workload.sessions.iter().map(|s| s.join).max().unwrap()
            } else {
                DISRUPTION
            };
            refill_at = Some(seconds(refill));
            for p in data
                .graph
                .iter()
                .filter(|p| p.at >= DISRUPTION && p.at <= workload.end)
            {
                post_event_largest_min =
                    Some(post_event_largest_min.map_or(largest(p), |v: f64| v.min(largest(p))));
                if p.components == 1 {
                    first_all_after_event.get_or_insert(seconds(p.at - DISRUPTION));
                    if p.at >= refill {
                        recovery.get_or_insert(seconds(p.at - DISRUPTION));
                    }
                }
            }
        }
        Self {
            joiners,
            early_leaves,
            first: Latency::new(workload, &data.first),
            second: Latency::new(workload, &data.second),
            dead,
            graph_samples: points.len(),
            components_mean: ratio(
                points.iter().map(|p| p.components).sum::<usize>() as f64,
                count,
            ),
            components_max: points.iter().map(|p| p.components).max().unwrap_or(0),
            components_end: end.map_or(0, |p| p.components),
            largest_mean: ratio(points.iter().map(|p| largest(p)).sum(), count),
            largest_min: points
                .iter()
                .map(|p| largest(p))
                .reduce(f64::min)
                .unwrap_or(0.0),
            largest_end: end.map_or(0.0, |p| largest(p)),
            one_component_fraction: ratio(
                points.iter().filter(|p| p.components == 1).count() as f64,
                count,
            ),
            second_largest_max: points.iter().map(|p| p.second_largest).max().unwrap_or(0),
            isolated_end: end.map_or(0, |p| p.isolated),
            first_all_after_event,
            recovery,
            refill_at,
            post_event_largest_min,
        }
    }

    fn per_joiner(&self, count: u64) -> f64 {
        ratio(count as f64, self.joiners as f64)
    }
}

const CSV_HEADER: &str = "scenario,n,condition,k,routing,seed,degree,cache_capacity,mean_session_s,measurement_start_s,measurement_end_s,simulation_end_s,joiners,early_departures_before_300s,ad_publications,ad_deliveries_per_s,cache_replay_deliveries_per_s,identifying_requests_per_s,ordinary_requests_per_s,bootstrap_probes_per_s,identity_replies_per_s,retries_per_s,request_deliveries_per_s,negotiation_deliveries_per_s,total_deliveries_per_s,peak_1s_deliveries,dropped_reservations,requests_to_departed_measured,dead_requests_per_joiner,dead_bootstrap_probes_per_joiner,dead_retries_per_joiner,expired_dead_timeouts_per_joiner,wasted_timeout_peer_s_per_joiner,first_completed,first_p50_s,first_p95_s,first_max_s,first_missed_60,first_missed_300,first_no_connection_60_fraction,first_no_connection_300_fraction,second_completed,second_p50_s,second_p95_s,second_max_s,second_missed_60,second_missed_300,second_no_connection_60_fraction,second_no_connection_300_fraction,graph_samples,components_mean,components_max,components_end,largest_fraction_mean,largest_fraction_min,largest_fraction_end,one_component_fraction,second_largest_max,isolated_end,first_all_live_connected_after_event_s,recovery_s,refill_at_s,post_event_largest_fraction_min";

const GRAPH_HEADER: &str = "scenario,n,condition,k,routing,seed,time_s,measured,live,components,largest,largest_fraction,second_largest,isolated,mean_degree";

#[derive(Clone, Copy)]
struct Condition {
    design: Design,
    routing: Routing,
}

impl Condition {
    fn label(self) -> String {
        match (self.design, self.routing) {
            (Design::Full, Routing::Broadcast) => "BASE".into(),
            (Design::Full, Routing::Directed) => "2c-only".into(),
            (Design::Newcomer(k), Routing::Broadcast) => format!("2b-only-K{k}"),
            (Design::Newcomer(k), Routing::Directed) => format!("2b+2c-K{k}"),
            (design, routing) => format!("{}-{}", design.label(), routing.name()),
        }
    }
}

impl Routing {
    fn name(self) -> &'static str {
        match self {
            Self::Broadcast => "broadcast",
            Self::Directed => "directed",
        }
    }
}

struct Row<'a> {
    n: usize,
    condition: Condition,
    settings: &'a Settings,
    workload: &'a Workload,
    data: &'a ResultData,
    summary: Summary,
}

impl Row<'_> {
    fn per_s(&self, count: u64) -> f64 {
        count as f64 / seconds(self.workload.end - self.workload.start)
    }

    fn csv(&self) -> String {
        let t = &self.data.totals;
        let s = &self.summary;
        let rate = |count| decimal(self.per_s(count));
        let mut cells = vec![
            self.workload.scenario.name().into(),
            self.n.to_string(),
            self.condition.label(),
            self.condition.design.k().to_string(),
            self.condition.routing.name().into(),
            self.settings.seed.to_string(),
            self.settings.degree.to_string(),
            self.settings.cache.to_string(),
            optional(self.workload.scenario.session_s(self.settings)),
            decimal(seconds(self.workload.start)),
            decimal(seconds(self.workload.end)),
            decimal(seconds(self.workload.horizon)),
            s.joiners.to_string(),
            s.early_leaves.to_string(),
            t.ad_publications.to_string(),
            rate(t.ad_deliveries),
            rate(t.replay_deliveries),
            rate(t.requests()),
            rate(t.ordinary),
            rate(t.probes),
            rate(t.replies),
            rate(t.retries),
            rate(t.broadcast_deliveries + t.targeted_deliveries),
            rate(t.negotiation_deliveries),
            rate(t.total_deliveries()),
            self.data.load_bins.iter().max().unwrap_or(&0).to_string(),
            t.dropped.to_string(),
            t.dead_requests.to_string(),
            decimal(s.per_joiner(s.dead.attempts)),
            decimal(s.per_joiner(s.dead.probes)),
            decimal(s.per_joiner(s.dead.retries)),
            decimal(s.per_joiner(s.dead.timeouts)),
            decimal(s.per_joiner(s.dead.timeout_ms) / SECOND as f64),
        ];
        cells.extend(s.first.csv(s.joiners));
        cells.extend(s.second.csv(s.joiners));
        cells.extend([
            s.graph_samples.to_string(),
            decimal(s.components_mean),
            s.components_max.to_string(),
            s.components_end.to_string(),
            decimal(s.largest_mean),
            decimal(s.largest_min),
            decimal(s.largest_end),
            decimal(s.one_component_fraction),
            s.second_largest_max.to_string(),
            s.isolated_end.to_string(),
            optional(s.first_all_after_event),
            optional(s.recovery),
            optional(s.refill_at),
            optional(s.post_event_largest_min),
        ]);
        debug_assert_eq!(cells.len(), CSV_HEADER.split(',').count());
        cells.join(",")
    }

    fn graph_csv(&self, csv: &mut String) {
        for p in &self.data.graph {
            writeln!(
                csv,
                "{},{},{},{},{},{},{:.3},{},{},{},{},{:.9},{},{},{:.6}",
                self.workload.scenario.name(),
                self.n,
                self.condition.label(),
                self.condition.design.k(),
                self.condition.routing.name(),
                self.settings.seed,
                seconds(p.at),
                p.at > self.workload.start && p.at <= self.workload.end,
                p.members,
                p.components,
                p.largest,
                largest(p),
                p.second_largest,
                p.isolated,
                p.mean_degree
            )
            .unwrap();
        }
    }

    fn join_markdown(&self, table: &mut String) {
        let t = &self.data.totals;
        let s = &self.summary;
        writeln!(
            table,
            "| {} | {} | {} | {:.1} | {} | {} | {} | {} | {:.3}/{:.3}/{:.3} | {:.3}/{:.3} |",
            self.n,
            self.condition.label(),
            s.joiners,
            self.per_s(t.total_deliveries()),
            s.first.label(),
            s.second.label(),
            s.first.misses(s.joiners),
            s.second.misses(s.joiners),
            s.per_joiner(s.dead.attempts),
            s.per_joiner(s.dead.probes),
            s.per_joiner(s.dead.retries),
            s.per_joiner(s.dead.timeouts),
            s.per_joiner(s.dead.timeout_ms) / SECOND as f64
        )
        .unwrap();
    }

    fn graph_markdown(&self, table: &mut String) {
        let s = &self.summary;
        let recovery = if matches!(
            self.workload.scenario,
            Scenario::MassDeparture | Scenario::Reconnect
        ) && s.recovery.is_none()
        {
            "not by end".into()
        } else {
            short(s.recovery)
        };
        writeln!(
            table,
            "| {} | {} | {:.2}/{}/{} | {:.4}/{:.4}/{:.4} | {:.2} | {} | {} | {} | {} | {} |",
            self.n,
            self.condition.label(),
            s.components_mean,
            s.components_max,
            s.components_end,
            100.0 * s.largest_mean,
            100.0 * s.largest_min,
            100.0 * s.largest_end,
            100.0 * s.one_component_fraction,
            s.second_largest_max,
            s.isolated_end,
            short(s.first_all_after_event),
            recovery,
            short(s.post_event_largest_min.map(|v| v * 100.0))
        )
        .unwrap();
    }
}

fn conditions(settings: &Settings) -> Vec<Condition> {
    let mut conditions = vec![
        Condition {
            design: Design::Full,
            routing: Routing::Broadcast,
        },
        Condition {
            design: Design::Full,
            routing: Routing::Directed,
        },
    ];
    for &k in &settings.k {
        for routing in [Routing::Broadcast, Routing::Directed] {
            conditions.push(Condition {
                design: Design::Newcomer(k),
                routing,
            });
            if settings.extra_policies {
                conditions.push(Condition {
                    design: Design::Uniform(k),
                    routing,
                });
                conditions.push(Condition {
                    design: Design::Sticky(k),
                    routing,
                });
            }
        }
    }
    conditions
}

pub(super) fn run(settings: &Settings) -> io::Result<()> {
    let mut csv = format!("{CSV_HEADER}\n");
    let mut graph_csv = format!("{GRAPH_HEADER}\n");
    let mut markdown = format!(
        "# Nostr discovery liveness evaluation

Seed: {}; max degree: {}; cache capacity: {}; normal mean session: {} s.

BASE = full ads + broadcast Requests/replies; 2b = newcomer sampled ads; 2c = directed Requests/replies.
Loads count actual live relay subscribers (including self for broadcasts), ad replay, and minimal Offer/Answer, excluding transport/overlay overhead.

Join latency is completed p50/p95/max in seconds within a fixed 300 s after each join.
Misses are percentages at 60/300 s, including early departures; mass-departure joiners are the replacement cohort.
Dead attempts/probes/retries and expired unanswered deadlines/peer-seconds are means per joiner in that same follow-up, not serialized blocked time.

Graph summaries use measurement-window 2 s snapshots (including isolates); time series include warm-up and follow-up.
Recovery is measured from t=300 s, requiring all replacements to have joined for mass departure.
The raw first all-connected snapshot after t=300 may precede refill. Reconnect preserves the P2P graph.
A dash means not applicable (or no completed latency); 'not by end' denotes censored recovery.

",
        settings.seed, settings.degree, settings.cache, settings.session_s
    );
    let conditions = conditions(settings);
    for &scenario in &settings.scenarios {
        let mut join = format!(
            "## {}: deliveries and join health

| N | Condition | Joiners | Deliveries/s | 1st p50/p95/max (s) | 2nd p50/p95/max (s) | No 1st 60/300s (%) | No 2nd 60/300s (%) | Dead attempts/probes/retries per joiner | Timeouts/peer-s per joiner |
|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|
",
            scenario.name()
        );
        let mut graph = format!(
            "## {}: overlay and recovery

| N | Condition | Components mean/max/end | Largest % mean/min/end | One component % | Max second largest | End isolated | First all after event (s) | Recovery (s) | Post-event min largest % |
|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|
",
            scenario.name()
        );
        for &n in &settings.n {
            let workload = Workload::new(n, scenario, settings);
            for &condition in &conditions {
                eprintln!("discovery: {} N={n} {}", scenario.name(), condition.label());
                let data =
                    Sim::with_routing(&workload, condition.design, condition.routing, settings)
                        .run();
                let row = Row {
                    n,
                    condition,
                    settings,
                    workload: &workload,
                    data: &data,
                    summary: Summary::new(&workload, &data),
                };
                writeln!(csv, "{}", row.csv()).unwrap();
                row.graph_csv(&mut graph_csv);
                row.join_markdown(&mut join);
                row.graph_markdown(&mut graph);
            }
        }
        markdown.push_str(&join);
        markdown.push('\n');
        markdown.push_str(&graph);
        markdown.push('\n');
    }
    if let Some(parent) = settings
        .output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let graph_path = settings.output.with_file_name(format!(
        "{}-components.csv",
        settings
            .output
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
    ));
    let markdown_path = settings.output.with_extension("md");
    fs::write(&settings.output, csv)?;
    fs::write(&graph_path, graph_csv)?;
    fs::write(&markdown_path, &markdown)?;
    print!("{markdown}");
    eprintln!(
        "CSV: {}
Components: {}
Markdown: {}",
        settings.output.display(),
        graph_path.display(),
        markdown_path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latencies_use_equal_followup_and_count_misses() {
        let workload = Workload {
            sessions: (0..6)
                .map(|ordinal| Session {
                    ordinal,
                    join: ordinal as Time * SECOND,
                    leave: 500 * SECOND,
                })
                .collect(),
            start: SECOND,
            end: 6 * SECOND,
            horizon: 500 * SECOND,
            scenario: Scenario::Churn,
        };
        let times = [
            Some(10),
            Some(1500),
            Some(62 * SECOND),
            Some(303 * SECOND),
            Some(305 * SECOND),
            None,
        ];
        let latency = Latency::new(&workload, &times);
        assert_eq!(latency.completed, 3);
        assert_eq!(latency.missed_60, 3); // 60s exactly counts as success
        assert_eq!(latency.missed_300, 2); // 300s exactly counts as success
        assert_eq!(latency.p50, Some(60.0));
        assert_eq!(latency.p95, Some(300.0));
        assert_eq!(latency.max, Some(300.0));
    }

    #[test]
    fn csv_columns_match_headers_and_accounting() {
        let settings = Settings::default();
        let workload = Workload::new(50, Scenario::Steady, &settings);
        let data = Sim::new(&workload, Design::Full, &settings).run();
        let row = Row {
            n: 50,
            condition: Condition {
                design: Design::Full,
                routing: Routing::Broadcast,
            },
            settings: &settings,
            workload: &workload,
            data: &data,
            summary: Summary::new(&workload, &data),
        };
        let line = row.csv();
        let columns: HashMap<_, _> = CSV_HEADER.split(',').zip(line.split(',')).collect();
        assert_eq!(CSV_HEADER.split(',').count(), line.split(',').count());
        assert_eq!(columns["condition"], "BASE");
        assert_eq!(
            data.load_bins.iter().sum::<u64>(),
            data.totals.total_deliveries()
        );
        let mut points = String::new();
        row.graph_csv(&mut points);
        assert_eq!(points.lines().count(), data.graph.len());
        assert!(
            points
                .lines()
                .all(|p| p.split(',').count() == GRAPH_HEADER.split(',').count())
        );
    }
}
