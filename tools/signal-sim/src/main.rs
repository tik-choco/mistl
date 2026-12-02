use std::{env, fs, io, path::PathBuf};

mod churn;
mod discovery;
mod sampled;
mod steady;
use steady::*;
#[cfg(test)]
mod tests;

const HEARTBEAT: f64 = 2.0;
const HELLO: f64 = 0.2;
const CAP: usize = 64;
const HB: usize = 0;
const HI: usize = 1;
const SIG: usize = 2;
const AD: usize = 3;
const CLIENT_SIG: usize = 4;
const CLIENT_AD: usize = 5;
const SWIM: usize = 6;
const QUERY: usize = 7;
const KINDS: usize = 8;

#[derive(Clone, Debug)]
struct Config {
    m: Vec<usize>,
    k: usize,
    g: Vec<usize>,
    rooms: Option<usize>,
    zipf: f64,
    r_sig: f64,
    r_ad: f64,
    sizes: [usize; 4],
    seed: u64,
    output: PathBuf,
    churn_output: Option<PathBuf>,
    churn_m: Vec<usize>,
    samples: usize,
    shard_size: usize,
    r_refresh: Option<f64>,
    session_s: f64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            m: vec![10, 30, 100, 300, 1000, 3000, 10000],
            k: 20,
            g: vec![8],
            rooms: None,
            zipf: 1.0,
            r_sig: 0.2,
            r_ad: 1.0 / 300.0,
            sizes: [100, 200, 1024, 500],
            seed: 42,
            churn_output: None,
            churn_m: vec![100, 1000, 10000],
            samples: 8,
            shard_size: 256,
            r_refresh: None,
            session_s: 3600.0,
            output: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/signal-sim/results.csv"),
        }
    }
}

const HELP: &str = "signal-sim [options]\n\
    --discovery                       Run the Nostr discovery comparison (see --discovery --help)\n\
    --m 10,30,100,300,1000,3000,10000   Relay counts\n\
    --k 20                            Clients per relay\n\
    --g 8[,16]                        Hierarchy group sizes\n\
    --rooms R                         Room count (default max(1,M*K/10))\n\
    --zipf 1.0                        Zipf exponent\n\
    --r-sig 0.2                       Targeted events/client/s\n\
    --r-ad 0.0033333333333333335       Ads/client/s\n\
    --heartbeat-bytes 100             Bytes per heartbeat or reply\n\
    --hello-bytes 200                 Bytes per hello\n\
    --sig-bytes 1024                  Bytes per targeted event\n\
    --ad-bytes 500                    Bytes per discovery ad\n\
    --samples 8                       Max discovery candidates per query\n\
    --shard-size 256                   Target members per room shard\n\
    --r-refresh RATE                   Query rate/client/s (default r-ad)\n\
    --session-s 3600                   Mean relay session in seconds\n\
    --churn-m 100,1000,10000           Relay counts for failure simulation\n\
    --churn-output PATH                Churn CSV (default beside results.csv)\n\
    --seed 42                         Deterministic seed\n\
    --output PATH                     CSV path (default target/signal-sim/results.csv)";

fn parse_list(s: &str) -> Result<Vec<usize>, String> {
    s.split(',')
        .map(|v| v.parse().map_err(|_| format!("invalid integer: {v}")))
        .collect()
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Config, String> {
    let mut c = Config::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let (flag, value) = match arg.split_once('=') {
            Some((flag, value)) => (flag.to_owned(), value.to_owned()),
            None => (
                arg.clone(),
                args.next()
                    .ok_or_else(|| format!("missing value for {arg}"))?,
            ),
        };
        macro_rules! parse {
            () => {
                value
                    .parse()
                    .map_err(|_| format!("invalid value for {flag}: {value}"))?
            };
        }
        match flag.as_str() {
            "--m" => c.m = parse_list(&value)?,
            "--k" => c.k = parse!(),
            "--g" => c.g = parse_list(&value)?,
            "--rooms" => c.rooms = Some(parse!()),
            "--zipf" => c.zipf = parse!(),
            "--r-sig" => c.r_sig = parse!(),
            "--r-ad" => c.r_ad = parse!(),
            "--heartbeat-bytes" => c.sizes[HB] = parse!(),
            "--hello-bytes" => c.sizes[HI] = parse!(),
            "--sig-bytes" => c.sizes[SIG] = parse!(),
            "--ad-bytes" => c.sizes[AD] = parse!(),
            "--samples" => c.samples = parse!(),
            "--shard-size" => c.shard_size = parse!(),
            "--r-refresh" => c.r_refresh = Some(parse!()),
            "--session-s" => c.session_s = parse!(),
            "--churn-m" => c.churn_m = parse_list(&value)?,
            "--churn-output" => c.churn_output = Some(value.into()),
            "--seed" => c.seed = parse!(),
            "--output" => c.output = value.into(),
            _ => return Err(format!("unknown flag: {flag}")),
        }
    }
    if c.k == 0
        || c.churn_m.iter().any(|&m| m < 2)
        || c.m.contains(&0)
        || c.g.iter().any(|&g| g < 2)
        || c.rooms == Some(0)
    {
        return Err("M, K and rooms must be positive; churn M and g must be at least 2".into());
    }
    if [c.zipf, c.r_sig, c.r_ad]
        .iter()
        .any(|v| !v.is_finite() || *v < 0.0)
    {
        return Err("rates and Zipf exponent must be finite and nonnegative".into());
    }
    if c.shard_size == 0
        || !c.session_s.is_finite()
        || c.session_s < 0.05
        || c.r_refresh.is_some_and(|r| !r.is_finite() || r < 0.0)
    {
        return Err(
            "shard size must be positive, session at least 0.05 s, and refresh rate finite and nonnegative"
                .into(),
        );
    }
    if c.m
        .iter()
        .chain(&c.churn_m)
        .any(|m| m.checked_mul(c.k).is_none())
    {
        return Err("M*K overflows usize".into());
    }
    if c.churn_output
        .as_ref()
        .cloned()
        .unwrap_or_else(|| c.output.with_file_name("results-churn.csv"))
        == c.output
    {
        return Err("steady and churn CSV paths must differ".into());
    }
    Ok(c)
}

// SplitMix64: stable across platforms and independent of Rust's HashMap seed.
fn hash(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

struct Rng(u64);
impl Rng {
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        (hash(self.0) >> 11) as f64 / (1u64 << 53) as f64
    }
}

struct Ring(Vec<(u64, usize)>);
impl Ring {
    fn new(m: usize, seed: u64) -> Self {
        let mut entries: Vec<_> = (0..m).map(|i| (hash(seed ^ i as u64), i)).collect();
        entries.sort_unstable();
        Self(entries)
    }

    fn owner(&self, key_hash: u64) -> usize {
        let i = self.0.partition_point(|&(token, _)| token < key_hash);
        self.0[i % self.0.len()].1
    }

    fn nodes(&self) -> Vec<usize> {
        self.0.iter().map(|&(_, node)| node).collect()
    }
}

#[derive(Debug)]
struct Group {
    level: usize,
    members: Vec<usize>, // first member is elected leader
}

fn hierarchy(mut nodes: Vec<usize>, g: usize) -> Vec<Group> {
    let mut groups = Vec::new();
    let mut level = 1;
    while nodes.len() > 1 {
        let mut parents = Vec::new();
        for chunk in nodes.chunks(g) {
            parents.push(chunk[0]);
            groups.push(Group {
                level,
                members: chunk.to_vec(),
            });
        }
        nodes = parents;
        level += 1;
    }
    groups
}

// Store only nonempty (home relay, client count) pairs in each room.
struct Room {
    size: usize,
    members: Vec<(usize, usize)>,
    rendezvous: usize,
}

fn workload(m: usize, c: &Config, ring: &Ring) -> Vec<Room> {
    let n = c.rooms.unwrap_or((m * c.k / 10).max(1));
    let mut rooms: Vec<_> = (0..n)
        .map(|i| Room {
            size: 0,
            members: Vec::new(),
            rendezvous: ring.owner(hash(c.seed ^ 0xab12_cd34_ef56_7890 ^ i as u64)),
        })
        .collect();
    let mut sum = 0.0;
    let cdf: Vec<_> = (1..=n)
        .map(|rank| {
            sum += (rank as f64).powf(-c.zipf);
            sum
        })
        .collect();
    let mut rng = Rng(c.seed ^ 0x1234_5678_9abc_def0);
    for relay in 0..m {
        for _ in 0..c.k {
            let sample = rng.unit() * sum;
            let i = cdf.partition_point(|&v| v <= sample);
            let room = &mut rooms[i.min(n - 1)];
            room.size += 1;
            match room.members.last_mut() {
                Some((home, count)) if *home == relay => *count += 1,
                _ => room.members.push((relay, 1)),
            }
        }
    }
    rooms
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.iter().any(|v| v == "--discovery") {
        return discovery::run_args(args);
    }
    if args.iter().any(|v| v == "--help" || v == "-h") {
        println!("{HELP}");
        return Ok(());
    }
    let c = parse_args(args).map_err(|e| format!("{e}\n{HELP}"))?;
    run(&c)?;
    churn::run(&c)?;
    Ok(())
}
