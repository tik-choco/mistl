mod benchmark;
mod benchmark_record;
mod cache;
mod catalog;
mod chat;
mod discovery;
mod doctor;
mod download;
mod engine;
mod estimate;
mod gpu;
mod hardware;
mod mlx;
mod ollama;
mod optimize;
mod proxy;
mod session;

use anyhow::{Context, Result, bail, ensure};
use cache::Cache;
use catalog::{MODELS, Model, State, resolve};
use clap::{Args, Subcommand};
use download::{Downloader, Network};
use gpu::{Adapter, Backend, Choice, Device};
use serde::Serialize;
use serde_json::json;
use session::{Kind, Owner, Signals};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// Context used by the CLI and Dashboard for local inference and fit estimates.
pub const DEFAULT_CONTEXT_TOKENS: u32 = 8192;

#[derive(Args)]
pub struct LmArgs {
    /// Use this cache directory instead of MISTLM_CACHE_DIR or the system default.
    #[arg(long, global = true, value_name = "DIR")]
    cache_dir: Option<PathBuf>,
    /// Use only cached assets and skip internet checks.
    #[arg(long, global = true)]
    offline: bool,
    /// Write machine-readable output for search, ls, ps, show, hardware, recommend, doctor, and optimize.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: LmCommand,
}

#[derive(Subcommand)]
enum LmCommand {
    /// Chat with a model.
    Run(RunArgs),
    /// Measure a cached model on this CPU without downloading or saving results.
    Benchmark(benchmark::BenchmarkArgs),
    /// Run a model in the background and register it as a local provider.
    Serve(ServeArgs),
    /// List active sessions.
    Ps,
    /// Stop active sessions, optionally for a single model.
    Stop { model: Option<String> },
    /// Show hardware and rank models in the pinned catalog without downloading.
    Search(SearchArgs),
    /// View or explicitly refresh public Hub metadata, without installing models.
    Discover(discovery::DiscoverArgs),
    /// Download a model and the engine for the device it would run on.
    Pull {
        model: String,
        #[arg(long, value_enum, default_value_t, value_name = "DEVICE")]
        device: Choice,
    },
    /// List cached models.
    Ls {
        /// List the models Ollama has on this machine instead.
        #[arg(long)]
        ollama: bool,
    },
    /// Show a model's pin, installation status, and engine pin.
    Show { model: String },
    /// Remove a model, the cached engines, or both.
    Rm {
        #[arg(required_unless_present = "engine")]
        model: Option<String>,
        #[arg(long)]
        engine: bool,
    },
    /// Bring the cache in line with this build of mistl.
    Update,
    /// Inspect this machine's CPU, RAM, disk and GPUs without downloading.
    Hardware,
    /// Recommend an installed or curated model without downloading.
    Recommend(RecommendArgs),
    /// Preview model cache usage and protections without changing anything.
    Optimize {
        /// Make the preview-only behavior explicit (also the default).
        #[arg(long = "dry-run")]
        _dry_run: bool,
        /// Protect this model in this preview; may be repeated.
        #[arg(long, value_name = "MODEL")]
        keep: Vec<String>,
    },
    /// Check the cache, models, engine, and system.
    Doctor,
    #[command(name = "__supervise", hide = true)]
    Supervise {
        #[command(flatten)]
        serve: ServeArgs,
        #[arg(long)]
        session_id: String,
    },
}

#[derive(Args)]
struct EngineArgs {
    /// Context size in tokens.
    #[arg(long, default_value_t = DEFAULT_CONTEXT_TOKENS, value_parser = clap::value_parser!(u32).range(1..), value_name = "N")]
    ctx: u32,
    /// Set the number of CPU threads used by the engine (default: half of the CPU threads, at most 8).
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), value_name = "N")]
    threads: Option<u32>,
    /// Where to run. `auto` uses a GPU if one works and the CPU otherwise; the others never switch by themselves.
    #[arg(long, value_enum, default_value_t, value_name = "DEVICE")]
    device: Choice,
    /// Enable parallel serving with this many slots, each with --ctx tokens.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=8), value_name = "N")]
    parallel: Option<u32>,
    /// Maximum waiting requests (default: four per slot).
    #[arg(long, requires = "parallel", value_parser = clap::value_parser!(u32).range(0..=64), value_name = "N")]
    queue: Option<u32>,
    /// Maximum time to wait for a slot (default: 60 seconds).
    #[arg(long, requires = "parallel", value_parser = clap::value_parser!(u64).range(1..=600), value_name = "SECS")]
    queue_wait: Option<u64>,
}

impl EngineArgs {
    /// More threads than free cores stall llama.cpp: each step waits for the
    /// slowest one. On a busy 16-core machine, 16 threads fell to 0.7 tokens/s
    /// where 4 to 8 kept about 20.
    fn threads(&self) -> u32 {
        self.threads.unwrap_or_else(|| {
            let cpus = std::thread::available_parallelism().map_or(4, |n| n.get() as u32);
            if cpus <= 4 {
                cpus
            } else {
                (cpus / 2).clamp(4, 8)
            }
        })
    }

    fn append(&self, command: &mut Command) {
        command.args([
            "--ctx",
            &self.ctx.to_string(),
            "--device",
            self.device.name(),
        ]);
        if let Some(threads) = self.threads {
            command.args(["--threads", &threads.to_string()]);
        }
        if let Some(parallel) = self.parallel {
            command.args(["--parallel", &parallel.to_string()]);
        }
        if let Some(queue) = self.queue {
            command.args(["--queue", &queue.to_string()]);
        }
        if let Some(queue_wait) = self.queue_wait {
            command.args(["--queue-wait", &queue_wait.to_string()]);
        }
    }

    fn total_context(&self) -> Result<u32> {
        self.ctx.checked_mul(self.parallel.unwrap_or(1)).context(
            "The product of --ctx and --parallel is too large. Use fewer slots or a smaller --ctx.",
        )
    }

    fn check_memory(&self, model: &Model) -> Result<()> {
        if let Some(slots @ 2..) = self.parallel {
            ensure!(
                model.local.is_none(),
                "--parallel {slots} cannot be used for {} because its RAM need is unknown. Use --parallel 1.",
                model.alias()
            );
            self.total_context()?;
            hardware::check_parallel_memory(model, self.ctx, slots, hardware::memory().1)?;
        }
        Ok(())
    }
}

#[derive(Args)]
struct SearchArgs {
    query: Option<String>,
    #[command(flatten)]
    filters: LocalSearchFilters,
    #[command(flatten)]
    engine: EngineArgs,
}

/// Offline search filters shared between the CLI and the Dashboard.
#[derive(Args, Default, serde::Deserialize)]
#[serde(default)]
pub struct LocalSearchFilters {
    /// Show only models estimated to fit.
    #[arg(long)]
    pub fit: bool,
    /// Newest first, by the publisher's repository date; a pin is not a release date.
    #[arg(long)]
    pub latest: bool,
    /// Prefer the largest fitting model file, like `run auto:quality`. Answer quality is not evaluated.
    #[arg(long, conflicts_with = "fastest")]
    pub best: bool,
    /// Prefer measured models by speed, then smaller fitting models without data.
    #[arg(long)]
    pub fastest: bool,
    /// Only explicitly classified uncensored models; none are executable by default.
    #[arg(long)]
    pub uncensored: bool,
    /// coding, agent, creative or japanese: the same choice as `run auto:TASK`. No task benchmark exists yet.
    #[arg(long)]
    pub task: Option<String>,
    /// Show only models with a matching local cache record.
    #[arg(long)]
    pub installed: bool,
    /// Include non-fitting models; already shown by default.
    #[arg(long, conflicts_with = "fit")]
    pub all: bool,
}
/// How `--task TASK` and `run auto:TASK` choose: by size only, because no
/// comparable task benchmark exists.
pub(crate) fn task_mode(task: &str) -> Option<hardware::Mode> {
    match task {
        "coding" | "agent" | "creative" => Some(hardware::Mode::Best),
        // The label Hugging Face gives every model in the catalog.
        "japanese" | "text-generation" => Some(hardware::Mode::Balanced),
        _ => None,
    }
}

#[derive(Serialize)]
struct TaskReport<'a> {
    requested: &'a str,
    known: bool,
    /// Always false until a validated ranking exists.
    ranked: bool,
}

impl LocalSearchFilters {
    fn mode(&self) -> hardware::Mode {
        if self.best {
            hardware::Mode::Best
        } else if self.fastest {
            hardware::Mode::Fast
        } else {
            self.task.as_deref().and_then(task_mode).unwrap_or_default()
        }
    }
}

#[derive(Serialize)]
struct LocalSearchReport<'a> {
    hardware: hardware::Hardware,
    recommendation: hardware::Report,
    query: Option<&'a str>,
    task: Option<TaskReport<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    discovery: Option<discovery::CachedSearch>,
    note: String,
}

fn build_local_search_report<'a>(
    path: &Path,
    query: Option<&'a str>,
    engine_args: &EngineArgs,
    offline: bool,
    filters: &'a LocalSearchFilters,
) -> LocalSearchReport<'a> {
    search_report(
        hardware::Hardware::probe(path),
        path,
        query,
        engine_args,
        offline,
        filters,
    )
}

fn search_report<'a>(
    snapshot: hardware::Hardware,
    path: &Path,
    query: Option<&'a str>,
    engine_args: &EngineArgs,
    offline: bool,
    filters: &'a LocalSearchFilters,
) -> LocalSearchReport<'a> {
    let mut report = hardware::recommend_for(
        &snapshot,
        path,
        filters.mode(),
        engine_args.ctx,
        engine_args.device,
        offline,
    );
    hardware::filter(&mut report, query, filters);
    // A CPU measurement says nothing about a run that may use a GPU.
    if report.device.is_cpu() {
        hardware::apply_cpu_speed(
            &mut report,
            &snapshot,
            path,
            engine_args.ctx,
            engine_args.threads(),
            filters.fastest,
        );
    }
    let mut note = String::from(
        "Curated pinned models only. Unknown speed means no comparable local measurement and no checked way to estimate it.",
    );
    let discovery = if (filters.latest || filters.uncensored || filters.all)
        && !(filters.fit || filters.installed)
    {
        match discovery::cached_search(path, query, filters) {
            Ok(report) => Some(report),
            Err(_) => {
                note.push_str(" No usable Hub snapshot. Run mistl lm discover --refresh to fetch metadata explicitly.");
                None
            }
        }
    } else {
        None
    };
    if filters.uncensored {
        note.push_str(" No curated model is classified as uncensored; publisher-tagged results, if present, are metadata only.");
    }
    let task = filters.task.as_deref().map(|requested| TaskReport {
        requested,
        known: task_mode(requested).is_some(),
        ranked: false,
    });
    match &task {
        Some(task) if task.known => note.push_str(&format!(
            " No validated ranking for the task {:?} is available; neither the choice nor the order says anything about task accuracy.",
            task.requested
        )),
        Some(task) => note.push_str(&format!(
            " Unknown task {:?}; it did not affect the result. Use coding, agent, creative or japanese.",
            clean(task.requested)
        )),
        None => {}
    }
    if report.has_speed() {
        note.push_str(" Speeds come from saved benchmarks, not from this moment: search does not measure, and a busy machine is slower.");
    }
    if report.has_estimate() {
        note.push_str(&format!(
            " ~ is a guide for low load, estimated from the saved low-load measurement of another model here; 9 of 10 checks were within {}%.",
            estimate::ERROR_PERCENT
        ));
    }
    if report.can_be_measured() {
        note.push_str(&format!(
            " To see the speed of an installed model here, run mistl lm benchmark MODEL --ctx {} --threads {} --record while it is not busy.",
            engine_args.ctx,
            engine_args.threads()
        ));
    }
    LocalSearchReport {
        hardware: snapshot,
        recommendation: report,
        query,
        task,
        discovery,
        note,
    }
}

/// Local read-only model and machine report, identical to the default CLI JSON.
pub fn local_search_report(
    query: Option<&str>,
    cache_dir: Option<PathBuf>,
    context_tokens: u32,
) -> Result<serde_json::Value> {
    local_search_report_filtered(
        query,
        cache_dir,
        context_tokens,
        &LocalSearchFilters::default(),
    )
}

/// Local-only search applying the same projection as `mistl lm search`.
pub fn local_search_report_filtered(
    query: Option<&str>,
    cache_dir: Option<PathBuf>,
    context_tokens: u32,
    filters: &LocalSearchFilters,
) -> Result<serde_json::Value> {
    ensure!(context_tokens > 0, "Context must be positive.");
    ensure!(
        !(filters.best && filters.fastest),
        "Choose one ranking preference."
    );
    ensure!(
        !(filters.fit && filters.all),
        "Choose either fitting models or all models."
    );
    Ok(serde_json::to_value(build_local_search_report(
        &Cache::path(cache_dir)?,
        query,
        &EngineArgs {
            ctx: context_tokens,
            threads: None,
            device: Choice::Auto,
            parallel: None,
            queue: None,
            queue_wait: None,
        },
        false,
        filters,
    ))?)
}

pub fn local_hardware_report(
    cache_dir: Option<PathBuf>,
    context_tokens: u32,
) -> Result<serde_json::Value> {
    local_search_report(None, cache_dir, context_tokens)
}

#[derive(Args)]
struct RecommendArgs {
    /// `best`: the largest file. `fast`: by speed if every fitting model has a saved measurement here, else the smallest file.
    #[arg(long, value_enum, default_value_t)]
    mode: hardware::Mode,
    #[command(flatten)]
    engine: EngineArgs,
}

#[derive(Args)]
struct RunArgs {
    /// Model name, or auto to select a model for this machine.
    #[arg(default_value = "auto")]
    model: String,
    /// Prefer the largest fitting model file, like `auto:quality`. Answer quality is not evaluated.
    #[arg(long, conflicts_with = "fast")]
    best: bool,
    /// Prefer the fastest model if every fitting one has a saved measurement here, else the smallest; like `auto:fast`.
    #[arg(long)]
    fast: bool,
    prompt: Vec<String>,
    #[command(flatten)]
    engine: EngineArgs,
    /// Enable model reasoning and show it on stderr.
    #[arg(long)]
    think: bool,
    /// Set the system message for the conversation.
    #[arg(long, value_name = "TEXT")]
    system: Option<String>,
    /// Show engine startup and generation timings on stderr.
    #[arg(long)]
    verbose: bool,
}

#[derive(Args)]
struct ServeArgs {
    model: String,
    #[command(flatten)]
    engine: EngineArgs,
}

/// How `run` chooses its model; `None` if the user named one.
fn auto_mode(args: &RunArgs) -> Result<Option<hardware::Mode>> {
    if args.model != "auto" && !args.model.starts_with("auto:") {
        ensure!(
            !args.fast && !args.best,
            "Use --fast or --best with an automatic model, or give a model name without a preset."
        );
        return Ok(None);
    }
    let mode = match args.model.as_str() {
        "auto" if args.best => hardware::Mode::Best,
        "auto" if args.fast => hardware::Mode::Fast,
        "auto" => hardware::Mode::Balanced,
        "auto:fast" => hardware::Mode::Fast,
        "auto:quality" => hardware::Mode::Best,
        name => name.strip_prefix("auto:").and_then(task_mode).context(
            "Unknown automatic model profile. Use auto:fast, auto:quality, auto:coding, auto:agent, auto:creative, or auto:japanese.",
        )?,
    };
    ensure!(
        args.model == "auto" || !(args.best || args.fast),
        "Choose either an auto profile or a --best/--fast flag."
    );
    Ok(Some(mode))
}

pub struct Endpoint {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

pub trait Host {
    /// Relaunch this executable with the current global options. The caller appends the `lm ...` arguments.
    fn relaunch(&self) -> anyhow::Result<Command>;
    /// Make the endpoint a local-only AI provider of mistl. Never shares it over P2P.
    fn register(&self, endpoint: &Endpoint) -> anyhow::Result<()>;
    fn unregister(&self) -> anyhow::Result<()>;
}

pub fn run(args: LmArgs, host: &dyn Host) -> Result<()> {
    let mut builder = match &args.command {
        LmCommand::Supervise { serve, .. } if serve.engine.parallel.is_some() => {
            // The host probes the proxy during synchronous registration.
            let mut builder = tokio::runtime::Builder::new_multi_thread();
            builder.worker_threads(1);
            builder
        }
        _ => tokio::runtime::Builder::new_current_thread(),
    };
    let runtime = builder.enable_all().build()?;
    match runtime.block_on(dispatch(args, host)) {
        Err(error) if broken_pipe(&error) => Ok(()),
        result => result,
    }
}

async fn dispatch(args: LmArgs, host: &dyn Host) -> Result<()> {
    let LmArgs {
        cache_dir,
        offline,
        json: machine,
        command,
    } = args;
    let path = Cache::path(cache_dir)?;
    if let LmCommand::Discover(args) = command {
        return discovery::run(&path, args, offline, machine).await;
    }
    if let LmCommand::Search(args) = command {
        let result = build_local_search_report(
            &path,
            args.query.as_deref(),
            &args.engine,
            offline,
            &args.filters,
        );
        return if machine {
            output_json(&result)
        } else {
            output(&format!(
                "{}\n\n{}\n{}{}",
                result.hardware.human(),
                result.recommendation.human(),
                result.note,
                result
                    .discovery
                    .as_ref()
                    .map(|d| format!("\n\n{}", d.human()))
                    .unwrap_or_default(),
            ))
        };
    }
    if matches!(command, LmCommand::Hardware) {
        let snapshot = hardware::Hardware::probe(&path);
        return if machine {
            output_json(&snapshot)
        } else {
            output(&snapshot.human())
        };
    }
    if let LmCommand::Recommend(args) = command {
        let snapshot = hardware::Hardware::probe(&path);
        let report = hardware::recommend(&snapshot, &path, args.mode, &args.engine, offline);
        return if machine {
            output_json(&report)
        } else {
            output(&report.human())
        };
    }
    if let LmCommand::Optimize { keep, .. } = &command {
        let report = optimize::preview(&path, keep)?;
        if machine {
            return output_json(&report);
        }
        output("Model optimization preview only. Nothing will be changed.")?;
        if report.cached_models.is_empty() {
            output("No cached catalog models found.")?;
        }
        for item in report.cached_models {
            let size = item
                .bytes
                .map(cache::mib)
                .unwrap_or_else(|| "unknown size".into());
            let reasons = item
                .protection
                .into_iter()
                .map(optimize::Protection::label)
                .collect::<Vec<_>>()
                .join(", ");
            output(&format!(
                "{}{}  {}  {}  keep: {}",
                item.model,
                if item.format == "mlx" { " (MLX)" } else { "" },
                size,
                item.state,
                reasons
            ))?;
        }
        return output("Reclaimable: 0 bytes (application use cannot be verified).");
    }
    if matches!(command, LmCommand::Doctor) {
        let downloads = Downloader::new(offline, Network::default())?;
        return doctor::run(&path, &downloads, machine).await;
    }
    let cache = Cache::open(&path).with_context(|| {
        format!(
            "Opening the mistlm cache at {}. Check permissions or use --cache-dir",
            path.display()
        )
    })?;
    match command {
        LmCommand::Run(mut args) => {
            if let Some(mode) = auto_mode(&args)? {
                if matches!(
                    args.model.as_str(),
                    "auto:coding" | "auto:agent" | "auto:creative" | "auto:japanese"
                ) {
                    eprintln!(
                        "No comparable task benchmark is available for {}.",
                        args.model
                    );
                }
                let snapshot = hardware::Hardware::probe(&path);
                let report = hardware::recommend(&snapshot, &path, mode, &args.engine, offline);
                args.model = report.selected.clone().with_context(|| report.human())?;
                eprintln!("Selected {} (estimated fit). {}", args.model, report.why());
            }
            let model = &locate(&args.model)?;
            let downloads = Downloader::new(offline, Network::default())?;
            run_chat(args, model, &cache, &downloads).await
        }
        LmCommand::Benchmark(args) => benchmark::run(args, &cache, machine).await,
        LmCommand::Serve(args) => {
            let model = &locate(&args.model)?;
            let downloads = Downloader::new(offline, Network::default())?;
            serve(args, model, &cache, &downloads, host).await
        }
        LmCommand::Supervise { serve, session_id } => {
            let model = &locate(&serve.model)?;
            let downloads = Downloader::new(offline, Network::default())?;
            supervise(serve, model, &cache, &downloads, host, session_id).await
        }
        LmCommand::Ps => ps(&cache, machine),
        LmCommand::Stop { model } => {
            let alias = model.as_deref().map(alias).transpose()?;
            let records = session::stop(&cache, alias.as_deref()).await?;
            // A killed supervisor cannot remove its own registration.
            let (live, _) = session::scan(&cache)?;
            if !live.iter().any(|record| record.kind == Kind::Serve) {
                host.unregister()
                    .context("Removing the local provider from mistl")?;
            }
            if records.is_empty() {
                output("No matching sessions.")?;
            }
            for record in records {
                output(&format!(
                    "Stopped {} {} ({}).",
                    record.kind, record.model, record.id
                ))?;
            }
            Ok(())
        }
        LmCommand::Pull { model, device } => {
            let model = &locate(&model)?;
            let downloads = Downloader::new(offline, Network::default())?;
            let _lock = cache.lock().await?;
            let (plan, _) = prepare(&cache, &downloads, model, device).await?;
            if let Some(note) = &plan.note {
                eprintln!("Prepared for the CPU. {note}");
            }
            output(&format!(
                "{} and {} ({}) are verified and ready.",
                model.alias(),
                engine::pin(plan.backend)?.product(),
                plan.backend
            ))
        }
        LmCommand::Ls { ollama: false } => ls(&cache, machine),
        LmCommand::Ls { ollama: true } => ls_ollama(&cache, machine),
        LmCommand::Show { model } => show(&cache, &locate(&model)?, machine),
        LmCommand::Rm { model, engine } => {
            if let Some(name) = model
                .as_deref()
                .and_then(|m| m.strip_prefix(ollama::PREFIX))
            {
                bail!("That file belongs to Ollama. Remove it with `ollama rm {name}`.");
            }
            let model = model.as_deref().map(resolve).transpose()?;
            rm(&cache, model, engine).await
        }
        LmCommand::Update => {
            let downloads = Downloader::new(offline, Network::default())?;
            update(&cache, &downloads).await
        }
        LmCommand::Search(_)
        | LmCommand::Discover(_)
        | LmCommand::Hardware
        | LmCommand::Recommend(_)
        | LmCommand::Doctor
        | LmCommand::Optimize { .. } => unreachable!(),
    }
}

/// A pinned model, or one Ollama has already downloaded.
fn locate(query: &str) -> Result<Model> {
    if query.starts_with(ollama::PREFIX) {
        ollama::find(query)
    } else {
        resolve(query).cloned()
    }
}

/// The full name of a model, which may no longer exist.
fn alias(query: &str) -> Result<String> {
    ollama::alias(query).unwrap_or_else(|| resolve(query).map(Model::alias))
}

/// The engine to start, and on which GPU.
struct Plan {
    backend: Backend,
    dir: PathBuf,
    gpu: Option<Device>,
    /// Why `auto` uses the CPU although there is a GPU.
    note: Option<String>,
}

async fn plan(cache: &Cache, downloads: &Downloader, alias: &str, choice: Choice) -> Result<Plan> {
    let mut notes = Vec::new();
    match choice.fixed() {
        Some(Backend::Cpu) => {}
        Some(backend) => {
            let result = async {
                let adapters = gpu::adapters();
                gpu::blocked(backend, &adapters)?;
                if backend == Backend::Mlx {
                    let dir = engine::pin(backend)?
                        .ensure(cache, downloads, alias)
                        .await?;
                    return Ok(Plan {
                        backend,
                        dir,
                        gpu: None,
                        note: None,
                    });
                }
                gpu_plan(
                    cache,
                    downloads,
                    alias,
                    engine::pin(backend)?,
                    &adapters,
                    false,
                )
                .await
            }
            .await;
            return result.map_err(|error| refused(backend, &error));
        }
        None => {
            let adapters = gpu::adapters();
            let mut failure = None;
            for pin in Backend::GPU_ORDER
                .into_iter()
                .filter_map(|backend| engine::pin(backend).ok())
            {
                if let Err(error) = gpu::blocked(pin.backend, &adapters) {
                    failure = Some(error);
                    continue;
                }
                if !pin.auto_allowed(cache, downloads.offline) {
                    if pin.requires_explicit_install() {
                        notes.push(pin.download_note(downloads.offline));
                    }
                    continue;
                }
                match gpu_plan(cache, downloads, alias, pin, &adapters, true).await {
                    Ok(plan) => return Ok(plan),
                    Err(error) => failure = Some(error),
                }
            }
            if let Some(error) = failure.filter(|_| !adapters.is_empty()) {
                notes.push(format!("{error:#}"));
            }
        }
    }
    let dir = engine::pin(Backend::Cpu)?
        .ensure(cache, downloads, alias)
        .await?;
    Ok(Plan {
        backend: Backend::Cpu,
        dir,
        gpu: None,
        note: (!notes.is_empty()).then(|| notes.join(" ")),
    })
}

fn refused(backend: Backend, error: &anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!(
        "--device {backend} cannot be used: {error:#}\nNothing was run on the CPU instead. Use `--device auto` or `--device cpu` for that; `mistl lm doctor` lists the GPUs."
    )
}

async fn gpu_plan(
    cache: &Cache,
    downloads: &Downloader,
    alias: &str,
    pin: &engine::Pin,
    adapters: &[Adapter],
    auto: bool,
) -> Result<Plan> {
    let backend = pin.backend;
    let dir = if auto && pin.requires_explicit_install() {
        pin.verify(cache)?;
        pin.dir(cache)
    } else {
        pin.ensure(cache, downloads, alias).await?
    };
    let devices = engine::devices(&dir, cache, backend, adapters).await?;
    let gpu = gpu::best(devices)
        .with_context(|| format!("The {backend} engine found no GPU it can use."))?;
    Ok(Plan {
        backend,
        dir,
        gpu: Some(gpu),
        note: None,
    })
}

async fn prepare(
    cache: &Cache,
    downloads: &Downloader,
    model: &Model,
    choice: Choice,
) -> Result<(Plan, PathBuf)> {
    if choice == Choice::Mlx {
        let weights = model.mlx.with_context(|| {
            refused(
                Backend::Mlx,
                &anyhow::anyhow!("{} has no MLX edition.", model.alias()),
            )
        })?;
        let plan = plan(cache, downloads, &model.alias(), choice).await?;
        let dir = weights
            .ensure(&model.alias(), cache, downloads, false)
            .await?;
        return Ok((plan, dir));
    }
    if let Some(path) = model.local {
        ollama::check(&model.alias(), path, model.size)?;
    }
    let new = match model.state(cache)? {
        State::Missing => true,
        State::Unverified => model.local.is_some(),
        State::Verified => false,
    };
    // mistl cannot repair a file of another application, so do not download an
    // engine for a bad one. The check below then only compares the stamp.
    if model.local.is_some() {
        model.ensure(cache, downloads, false).await?;
    }
    let plan = plan(cache, downloads, &model.alias(), choice).await?;
    let file = model.ensure(cache, downloads, false).await?;
    if new {
        eprintln!("{}: {}", model.alias(), model.note);
    }
    Ok((plan, file))
}

/// Starts the planned engine and notes in the session what it runs on. Only
/// `auto` moves on to the CPU if the GPU fails.
async fn start(
    plan: Plan,
    file: &Path,
    owner: &mut Owner,
    cache: &Cache,
    downloads: &Downloader,
    args: &EngineArgs,
    client: &reqwest::Client,
) -> Result<(engine::Process, Endpoint)> {
    if plan.backend == Backend::Mlx {
        let (process, endpoint, offload) =
            mlx::start(&plan.dir, file, &owner.record, cache, args, client)
                .await
                .map_err(|error| refused(plan.backend, &error))?;
        owner.record.device = plan.backend;
        owner.record.offload = offload;
        return Ok((process, endpoint));
    }
    let mut plan = plan;
    let result = engine::start(
        &plan.dir,
        file,
        &owner.record,
        cache,
        args,
        plan.gpu.as_ref(),
        client,
    )
    .await;
    let (process, endpoint, offload) = match result {
        Err(error) if plan.gpu.is_some() => {
            if args.device != Choice::Auto {
                return Err(refused(plan.backend, &error));
            }
            let alias = owner.record.model.clone();
            let adapters = gpu::adapters();
            let mut notes = Backend::GPU_ORDER
                .into_iter()
                .filter_map(|backend| engine::pin(backend).ok())
                .filter(|pin| {
                    pin.requires_explicit_install()
                        && !pin.auto_allowed(cache, downloads.offline)
                        && gpu::blocked(pin.backend, &adapters).is_ok()
                })
                .map(|pin| pin.download_note(downloads.offline))
                .collect::<Vec<_>>();
            notes.push(format!("{error:#}"));
            plan = Plan {
                backend: Backend::Cpu,
                dir: engine::pin(Backend::Cpu)?
                    .ensure(cache, downloads, &alias)
                    .await?,
                gpu: None,
                note: Some(notes.join(" ")),
            };
            engine::start(&plan.dir, file, &owner.record, cache, args, None, client).await?
        }
        result => result.map_err(|error| {
            if owner.record.model.starts_with(ollama::PREFIX) {
                error.context(format!(
                    "This llama.cpp may not support the model. {}",
                    ollama::VIA_API
                ))
            } else {
                error
            }
        })?,
    };
    owner.record.device = plan.backend;
    owner.record.offload = offload;
    owner.record.note = plan
        .note
        .map(|note| clean(&note).chars().take(600).collect());
    Ok((process, endpoint))
}

async fn run_chat(
    args: RunArgs,
    model: &Model,
    cache: &Cache,
    downloads: &Downloader,
) -> Result<()> {
    let alias = model.alias();
    let client = engine::local_client()?;
    let mut signals = Signals::new()?;
    let lock = tokio::select! {
        result = cache.lock() => result?,
        _ = signals.next() => bail!("Interrupted."),
    };
    let (records, _) = session::scan(cache)?;
    if let Some(record) = records
        .iter()
        .find(|record| record.kind == Kind::Serve && record.model == alias)
    {
        drop(lock);
        if let Some(wanted) = args.engine.device.fixed()
            && wanted != record.device
        {
            bail!(
                "{alias} is already served on {}. Run `mistl lm stop {alias}` first, or leave out --device {wanted}.",
                record.device_text()
            );
        }
        if args.verbose {
            eprintln!(
                "Using the running serve session for {alias} ({}).",
                record.device_text()
            );
        }
        let watch = chat::Watch::Reused {
            cache,
            id: &record.id,
        };
        return chat::run(args, &client, &record.endpoint(), watch, &mut signals).await;
    }

    args.engine.check_memory(model)?;
    let (plan, file) = tokio::select! {
        result = prepare(cache, downloads, model, args.engine.device) => result?,
        _ = signals.next() => bail!("Interrupted."),
    };
    let mut owner = Owner::new(cache, cache::random_id(), alias, Kind::Chat)?;
    let now = Instant::now();
    let (mut process, endpoint) = tokio::select! {
        result = start(plan, &file, &mut owner, cache, downloads, &args.engine, &client) => result?,
        _ = signals.next() => bail!("Interrupted."),
    };
    owner.publish(&endpoint)?;
    drop(lock);
    if let Some(note) = &owner.record.note {
        eprintln!("Using the CPU. {note}");
    }
    if args.verbose {
        eprintln!(
            "Engine ready in {:.2} s on {}.",
            now.elapsed().as_secs_f64(),
            owner.record.device_text()
        );
    }
    let watch = chat::Watch::Owned {
        owner: &owner,
        process: &mut process,
    };
    chat::run(args, &client, &endpoint, watch, &mut signals).await
}

fn ensure_no_serve(cache: &Cache) -> Result<()> {
    let (records, _) = session::scan(cache)?;
    if let Some(record) = records.iter().find(|record| record.kind == Kind::Serve) {
        bail!(
            "{} is already serving in session {} on port {}. Run `mistl lm stop {}` first.",
            record.model,
            record.id,
            record.port,
            record.model
        );
    }
    Ok(())
}

async fn serve(
    args: ServeArgs,
    model: &Model,
    cache: &Cache,
    downloads: &Downloader,
    host: &dyn Host,
) -> Result<()> {
    args.engine.check_memory(model)?;
    let mut signals = Signals::new()?;
    let prepared = async {
        let _lock = cache.lock().await?;
        ensure_no_serve(cache)?;
        prepare(cache, downloads, model, args.engine.device).await
    };
    tokio::select! {
        result = prepared => { result?; }
        _ = signals.next() => bail!("Interrupted."),
    };
    let id = cache::random_id();
    let alias = model.alias();
    let mut command = host
        .relaunch()
        .context("Preparing the mistl supervisor command")?;
    command.arg("lm").arg("--cache-dir").arg(&cache.root);
    if downloads.offline {
        command.arg("--offline");
    }
    command.args(["__supervise", &alias, "--session-id", &id]);
    args.engine.append(&mut command);

    let log = cache.logs.join(format!("{id}.supervisor.log"));
    let output_file = cache::new_file(&log)?;
    detach(&mut command, output_file)?;
    let mut child = command
        .spawn()
        .context("Starting the detached mistl supervisor")?;
    let deadline = Instant::now() + engine::STARTUP_TIMEOUT + std::time::Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            bail!(
                "The mistl supervisor exited ({status}).\n{}",
                engine::tail(&log)
            );
        }
        if let Some(record) = session::read(cache, &id)? {
            if let Some(note) = &record.note {
                eprintln!("Using the CPU. {note}");
            }
            return output(&format!(
                "Serving {} on 127.0.0.1:{}, for this machine only; it is not shared over P2P.\nRunning on {}.\nChat with `mistl lm run {}`. mistl's AI settings, `mistl ai chat` and local API can use it too, also while external connections are OFF.\nStop it with `mistl lm stop {}`.",
                record.model,
                record.port,
                record.device_text(),
                record.model,
                record.model
            ));
        }
        tokio::select! {
            // The supervisor publishes the session as soon as the engine is ready.
            _ = tokio::time::sleep(engine::READY_POLL) => {},
            _ = signals.next() => {
                session::request_stop(cache, &id)?;
                bail!("Interrupted.");
            }
        }
    }
    session::request_stop(cache, &id)?;
    bail!(
        "The mistl supervisor did not become ready. Check its log and run `mistl lm doctor`.\n{}",
        engine::tail(&log)
    )
}

/// Sets a command up to outlive this process, with its output in a log file.
fn detach(command: &mut Command, log: std::fs::File) -> Result<()> {
    command
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // setsid isolates the supervisor from the invoking terminal.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};
        command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
        keep_standard_handles();
    }
    Ok(())
}

/// A child gets every inheritable handle of this process, not only the ones it
/// is given as its own. If our output is a pipe, the supervisor would keep it
/// open and whoever reads it (`$(mistl lm serve)`) would wait until it ends.
/// The daemon start in mistl does the same.
#[cfg(windows)]
fn keep_standard_handles() {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for name in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: changes one flag of a handle this process owns. Without such
        // a handle the call fails, and there is nothing to inherit.
        unsafe {
            SetHandleInformation(GetStdHandle(name), HANDLE_FLAG_INHERIT, 0);
        }
    }
}

async fn supervise(
    args: ServeArgs,
    model: &Model,
    cache: &Cache,
    downloads: &Downloader,
    host: &dyn Host,
    id: String,
) -> Result<()> {
    let mut signals = Signals::new()?;
    let lock = tokio::select! {
        result = cache.lock() => result?,
        _ = signals.next() => bail!("Interrupted."),
    };
    ensure_no_serve(cache)?;
    let mut owner = Owner::new(cache, id, model.alias(), Kind::Serve)?;
    if owner.stopping() {
        return Ok(());
    }
    let (plan, file) = prepare(cache, downloads, model, args.engine.device).await?;
    args.engine.check_memory(model)?;
    let client = engine::local_client()?;
    let stop = owner.wait_for_stop();
    let (mut process, endpoint) = tokio::select! {
        result = start(plan, &file, &mut owner, cache, downloads, &args.engine, &client) => result?,
        _ = signals.next() => bail!("Interrupted."),
        _ = stop => return Ok(()),
    };
    let mut proxy_task = tokio::task::JoinSet::new();
    let endpoint = if let Some(slots) = args.engine.parallel {
        let queue = args.engine.queue.unwrap_or(4 * slots);
        let queue_wait = Duration::from_secs(args.engine.queue_wait.unwrap_or(60));
        let log = cache.logs.join(format!("{}.queue.log", owner.record.id));
        let (proxy, endpoint) =
            proxy::Proxy::bind(endpoint, client, slots, queue, queue_wait, &log).await?;
        proxy_task.spawn(proxy.run());
        owner.record.parallel = Some(slots);
        endpoint
    } else {
        endpoint
    };
    host.register(&endpoint).map_err(|error| {
        anyhow::anyhow!(
            "Registering the local provider failed. Check mistl's provider settings and retry. {}",
            redact(&error, &endpoint)
        )
    })?;
    let result = async {
        owner.publish(&endpoint)?;
        drop(lock);
        let mut watch = chat::Watch::Owned {
            owner: &owner,
            process: &mut process,
        };
        tokio::select! {
            end = watch.finished() => end,
            _ = signals.next() => Ok(()),
            Some(end) = proxy_task.join_next(), if !proxy_task.is_empty() => end?,
        }
    }
    .await;
    drop(proxy_task);
    drop(process);
    let unregister = host.unregister().map_err(|error| {
        anyhow::anyhow!(
            "Removing the local provider failed. Check mistl's provider settings. {}",
            redact(&error, &endpoint)
        )
    });
    match (result, unregister) {
        (Err(error), Err(cleanup)) => bail!("{error:#}\n{cleanup:#}"),
        (result, cleanup) => result.and(cleanup),
    }
}

fn redact(error: &anyhow::Error, endpoint: &Endpoint) -> String {
    clean(&format!("{error:#}")).replace(&endpoint.api_key, "[redacted]")
}

#[derive(Serialize)]
struct Installed {
    model: String,
    file: PathBuf,
    size: u64,
    state: State,
    format: &'static str,
}

fn ls(cache: &Cache, machine: bool) -> Result<()> {
    let mut installed = Vec::new();
    for model in MODELS {
        let state = model.state(cache)?;
        if state != State::Missing {
            let path = model.path(cache);
            let size = cache::regular(&path)?.map_or(0, |info| info.len());
            installed.push(Installed {
                model: model.alias(),
                file: model.relative_path(cache),
                size,
                state,
                format: "gguf",
            });
        }
        let Some(weights) = model.mlx else { continue };
        let state = weights.state(cache)?;
        if state != State::Missing {
            installed.push(Installed {
                model: model.alias(),
                file: Path::new("models").join(weights.dir),
                size: weights.size(),
                state,
                format: "mlx",
            });
        }
    }
    if machine {
        return output_json(&installed);
    }
    if installed.is_empty() {
        return output("No cached models. Run `mistl lm pull qwen3` to install one.");
    }
    for item in installed {
        output(&format!(
            "{}  {}  {}{}",
            item.model,
            cache::mib(item.size),
            item.state,
            if item.format == "mlx" { "  (MLX)" } else { "" }
        ))?;
    }
    Ok(())
}

fn ls_ollama(cache: &Cache, machine: bool) -> Result<()> {
    let list = ollama::list(cache)?;
    if machine {
        return output_json(&list);
    }
    if list.is_empty() {
        return output(
            "No Ollama models found. Set OLLAMA_MODELS if they are not in the usual place.",
        );
    }
    for item in list {
        let state = match (&item.unusable, item.size) {
            (Some(reason), _) => format!("not usable here: {reason}"),
            (None, size) => {
                let checked = match item.status {
                    ollama::Status::Verified => "verified",
                    _ => "unverified",
                };
                format!("{}  {checked}", cache::mib(size.unwrap_or_default()))
            }
        };
        output(&format!("{}  {state}", item.model))?;
    }
    Ok(())
}

fn show(cache: &Cache, model: &Model, machine: bool) -> Result<()> {
    let state = model.state(cache)?;
    let pinned = engine::pin(Backend::Cpu).ok();
    let cuda = engine::pin(Backend::Cuda).ok();
    let rocm = engine::pin(Backend::Rocm).ok();
    let vulkan = engine::pin(Backend::Vulkan).ok();
    let metal = engine::pin(Backend::Metal).ok();
    let mlx = engine::pin(Backend::Mlx).ok();
    let mlx_state = model.mlx.map(|weights| weights.state(cache)).transpose()?;
    let file = model.relative_path(cache);
    if machine {
        return output_json(&json!({
            "alias": model.alias(), "model": model, "cache_dir": cache.root.to_string_lossy(),
            "installed_path": file, "state": state, "mlx_state": mlx_state,
            "engine": {"build": engine::BUILD, "commit": engine::COMMIT, "license": engine::LICENSE, "pin": pinned, "cuda_pin": cuda, "rocm_pin": rocm, "vulkan_pin": vulkan, "metal_pin": metal, "mlx_pin": mlx,
                "mlx_packages": mlx.map(|_| mlx::wheels().collect::<Vec<_>>())}
        }));
    }
    output(&format!(
        "{}\nPublisher  {}\nRepository  {}\nRevision  {}\nFile  {}\nSize  {} bytes\nSHA-256  {}\nLicense  {}\nCache  {}\nPath  {} ({state})\nEngine  llama.cpp {} ({}, {})",
        model.alias(),
        model.publisher,
        model.repo,
        model.revision,
        model.file,
        model.size,
        model.sha256,
        model.license,
        cache.root.display(),
        file.display(),
        engine::BUILD,
        engine::COMMIT,
        engine::LICENSE
    ))?;
    if pinned.is_none() {
        output("There is no pinned engine for this platform.")?;
    }
    if let (Some(weights), Some(state)) = (model.mlx, mlx_state) {
        output(&format!(
            "MLX edition  {} at {} ({}, {} bytes, {state})",
            weights.repo,
            weights.revision,
            weights.quantization,
            weights.size()
        ))?;
    }
    if mlx.is_some() {
        output(&format!(
            "MLX engine  MLX-LM {} with {} pinned packages; --json lists them",
            mlx::VERSION,
            mlx::wheels().count()
        ))?;
    }
    for pin in [pinned, cuda, rocm, vulkan, metal, mlx]
        .into_iter()
        .flatten()
    {
        output(&format!(
            "Asset ({})  {} ({} bytes)\nArchive SHA-256  {}\nTree SHA-256  {}",
            pin.backend, pin.asset, pin.size, pin.sha256, pin.tree_sha256
        ))?;
        if let Some(runtime) = pin.runtime {
            output(&format!(
                "Runtime asset  {} ({} bytes)\nRuntime SHA-256  {}",
                runtime.asset, runtime.size, runtime.sha256
            ))?;
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct SessionInfo<'a> {
    id: &'a str,
    model: &'a str,
    kind: Kind,
    port: u16,
    started: u64,
    device: Backend,
    offload: Option<&'a gpu::Offload>,
    note: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel: Option<u32>,
}

fn ps(cache: &Cache, machine: bool) -> Result<()> {
    let (records, _) = session::scan(cache)?;
    let list: Vec<_> = records
        .iter()
        .map(|record| SessionInfo {
            id: &record.id,
            model: &record.model,
            kind: record.kind,
            port: record.port,
            started: record.started,
            device: record.device,
            offload: record.offload.as_ref(),
            note: record.note.as_deref(),
            parallel: record.parallel,
        })
        .collect();
    if machine {
        return output_json(&list);
    }
    if list.is_empty() {
        return output("No active mistlm sessions.");
    }
    for item in records {
        let slots = item
            .parallel
            .map_or_else(String::new, |n| format!("  {n} slots"));
        output(&format!(
            "{}  {}  {}  127.0.0.1:{}  {}{slots}",
            item.id,
            item.model,
            item.kind,
            item.port,
            item.device_text()
        ))?;
    }
    Ok(())
}

async fn rm(cache: &Cache, model: Option<&Model>, engine: bool) -> Result<()> {
    let _lock = cache.lock().await?;
    let (records, _) = session::scan(cache)?;
    if let Some(record) = records
        .iter()
        .find(|record| engine || model.is_some_and(|model| model.alias() == record.model))
    {
        bail!(
            "Session {} is using {}. Run `mistl lm stop {}` first.",
            record.id,
            record.model,
            record.model
        );
    }
    if let Some(model) = model {
        cache::remove(&model.dir(cache)).with_context(|| format!("Removing {}", model.alias()))?;
        cache::remove(&cache.downloads.join(format!("{}.partial", model.sha256)))?;
        if let Some(weights) = model.mlx {
            weights.remove(cache)?;
        }
        output(&format!("Removed cached files for {}.", model.alias()))?;
    }
    if engine {
        engine::remove_installs(cache, false)?;
        output("Removed cached engines.")?;
    }
    Ok(())
}

async fn update(cache: &Cache, downloads: &Downloader) -> Result<()> {
    let _lock = cache.lock().await?;
    let (records, _) = session::scan(cache)?;
    ensure!(
        records.is_empty(),
        "Stop active mistlm sessions with `mistl lm stop` before updating the cache."
    );
    // The Metal engine shares the CPU install; do not verify it twice.
    for backend in std::iter::once(Backend::Cpu)
        .chain(Backend::GPU_ORDER)
        .chain([Backend::Mlx])
        .filter(|&backend| backend != Backend::Metal)
    {
        match engine::pin(backend) {
            Ok(pin) if backend == Backend::Cpu || pin.installed(cache) => {
                pin.ensure(cache, downloads, &MODELS[0].alias()).await?;
            }
            Err(error) if backend == Backend::Cpu => return Err(error),
            _ => {}
        }
    }
    for model in MODELS {
        if model.has_cached_files(cache)? {
            model.ensure(cache, downloads, true).await?;
        }
        if let Some(weights) = model.mlx
            && weights.cached(cache)?
        {
            weights
                .ensure(&model.alias(), cache, downloads, true)
                .await?;
        }
    }
    engine::remove_installs(cache, true)?;
    output(&format!(
        "Cache updated to the pins in this mistl build (llama.cpp {}). Newer pins come with a mistl update.",
        engine::BUILD
    ))
}

pub(crate) fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

pub(crate) fn output(line: &str) -> Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{line}")?;
    stdout.flush()?;
    Ok(())
}

pub(crate) fn output_json(value: &impl Serialize) -> Result<()> {
    output(&serde_json::to_string(value)?)
}

fn broken_pipe(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        root: Root,
    }

    #[derive(Subcommand)]
    enum Root {
        Lm(LmArgs),
    }

    pub(crate) fn parse(args: &[&str]) -> Result<LmArgs, clap::Error> {
        let Root::Lm(args) =
            Cli::try_parse_from(["mistl", "lm"].into_iter().chain(args.iter().copied()))?.root;
        Ok(args)
    }

    #[test]
    fn parses_global_options_and_run_settings() {
        let args = parse(&[
            "--cache-dir",
            "my cache",
            "run",
            "qwen3",
            "hello",
            "world",
            "--think",
            "--ctx",
            "4096",
            "--threads",
            "3",
            "--system",
            "rules",
            "--offline",
            "--json",
            "--verbose",
        ])
        .unwrap();
        assert_eq!(args.cache_dir, Some(PathBuf::from("my cache")));
        assert!(args.offline && args.json);
        let LmCommand::Run(run) = args.command else {
            panic!("expected run")
        };
        assert_eq!(run.prompt, ["hello", "world"]);
        assert_eq!(run.engine.ctx, 4096);
        assert_eq!(run.engine.threads, Some(3));
        assert_eq!(run.engine.device, Choice::Auto);
        assert!(run.think && run.verbose);
        assert_eq!(run.system.as_deref(), Some("rules"));
    }

    #[test]
    fn parses_and_relays_parallel_serve_settings() {
        let LmCommand::Serve(serve) = parse(&[
            "serve",
            "qwen3",
            "--parallel",
            "1",
            "--queue",
            "0",
            "--queue-wait",
            "600",
        ])
        .unwrap()
        .command
        else {
            panic!("expected serve");
        };
        let mut supervisor = Command::new("mistl");
        serve.engine.append(&mut supervisor);
        let mut args = vec!["__supervise", "qwen3", "--session-id", "test"];
        args.extend(supervisor.get_args().map(|arg| arg.to_str().unwrap()));
        let LmCommand::Supervise { serve, .. } = parse(&args).unwrap().command else {
            panic!("expected supervisor");
        };
        assert_eq!(serve.engine.parallel, Some(1));
        assert_eq!(serve.engine.queue, Some(0));
        assert_eq!(serve.engine.queue_wait, Some(600));

        for options in [
            &["--parallel", "0"][..],
            &["--parallel", "9"],
            &["--queue", "1"],
            &["--queue-wait", "1"],
            &["--parallel", "1", "--queue", "65"],
            &["--parallel", "1", "--queue-wait", "0"],
            &["--parallel", "1", "--queue-wait", "601"],
        ] {
            assert!(parse(&[&["serve", "qwen3"], options].concat()).is_err());
        }
    }

    /// Runs this test executable again as the command that starts a detached
    /// process, and as that process.
    #[test]
    fn reading_the_output_of_a_start_ends_while_the_detached_process_runs() {
        const ROLE: &str = "MISTLM_TEST_DETACH_ROLE";
        const DIR: &str = "MISTLM_TEST_DETACH_DIR";
        let again = |role: &str, dir: &Path| {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "--nocapture"])
                .arg("tests::reading_the_output_of_a_start_ends_while_the_detached_process_runs")
                .env(ROLE, role)
                .env(DIR, dir);
            command
        };
        let wait = |file: &Path, seconds: u64| {
            let deadline = Instant::now() + Duration::from_secs(seconds);
            while !file.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            file.exists()
        };
        if let Ok(role) = std::env::var(ROLE) {
            let dir = PathBuf::from(std::env::var_os(DIR).unwrap());
            if role == "start" {
                let mut command = again("detached", &dir);
                detach(&mut command, cache::new_file(&dir.join("log")).unwrap()).unwrap();
                let mut child = command.spawn().unwrap();
                assert!(wait(&dir.join("running"), 30));
                assert!(child.try_wait().unwrap().is_none());
                println!("started");
            } else {
                std::fs::write(dir.join("running"), "").unwrap();
                wait(&dir.join("stop"), 20);
                std::fs::write(dir.join("ended"), "").unwrap();
            }
            return;
        }

        let root = cache::test_dir();
        let output = again("start", &root.0)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let ended = root.0.join("ended");
        let held = ended.exists();
        std::fs::write(root.0.join("stop"), "").unwrap();
        assert!(wait(&ended, 30));
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("started"));
        assert!(!held, "the output stayed open until the process ended");
    }

    struct UnusedHost;
    impl Host for UnusedHost {
        fn relaunch(&self) -> Result<Command> {
            unreachable!()
        }
        fn register(&self, _endpoint: &Endpoint) -> Result<()> {
            unreachable!()
        }
        fn unregister(&self) -> Result<()> {
            unreachable!()
        }
    }

    /// Nothing cached, and a model without an engine: `run auto` must stop there.
    #[test]
    fn offline_auto_names_the_missing_engine_and_downloads_nothing() {
        let root = cache::test_dir();
        let cache = Cache::open(&root.0).unwrap();
        let model = resolve("qwen3:0.6b").unwrap();
        let fail = |name: &str| {
            let args = parse(&[
                "--offline",
                "--cache-dir",
                root.0.to_str().unwrap(),
                "run",
                name,
                "hi",
            ])
            .unwrap();
            let error = run(args, &UnusedHost).unwrap_err().to_string();
            for part in [
                "No automatic recommendation.",
                "cpu engine is not in the cache, and --offline does not download it",
                "fit: engine unavailable",
            ] {
                assert!(error.contains(part), "{name}: {error}");
            }
            for dir in [&cache.engines, &cache.downloads] {
                assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0, "{name}");
            }
            error
        };
        for name in ["auto", "auto:fast", "auto:quality"] {
            assert!(!fail(name).contains("Installed"));
        }
        assert_eq!(std::fs::read_dir(&cache.models).unwrap().count(), 0);

        // A made-up file of the right size with a matching verification record.
        cache::make_dir(&model.dir(&cache), false).unwrap();
        let file = cache::new_file(&model.path(&cache)).unwrap();
        file.set_len(model.size).unwrap();
        let modified = file.metadata().unwrap().modified().unwrap();
        let mtime = modified
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        std::fs::write(
            model.dir(&cache).join("verified.json"),
            json!({"sha256": model.sha256, "size": model.size, "mtime": mtime}).to_string(),
        )
        .unwrap();
        assert!(model.state(&cache).unwrap() == State::Verified);
        for name in ["auto", "auto:fast", "auto:quality"] {
            assert_eq!(fail(name).matches("Installed").count(), 1);
        }
        assert_eq!(std::fs::read_dir(&cache.models).unwrap().count(), 1);
    }

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    #[test]
    fn explicit_metal_and_mlx_never_prepares_cpu_or_downloads_a_model() {
        for device in ["metal", "mlx"] {
            let root = cache::test_dir();
            let args = parse(&[
                "--offline",
                "--cache-dir",
                root.0.to_str().unwrap(),
                "run",
                "qwen3:4b",
                "--device",
                device,
            ])
            .unwrap();
            let error = run(args, &UnusedHost).unwrap_err().to_string();
            assert!(
                error.contains(&format!("--device {device} cannot be used")),
                "{error}"
            );
            assert!(
                error.contains("Nothing was run on the CPU instead."),
                "{error}"
            );
            let cache = Cache::open(&root.0).unwrap();
            assert_eq!(std::fs::read_dir(cache.engines).unwrap().count(), 0);
            assert_eq!(std::fs::read_dir(cache.models).unwrap().count(), 0);
        }
    }

    #[test]
    fn hardware_search_and_run_presets_share_stable_cli_arguments() {
        let LmCommand::Run(run) = parse(&["run"]).unwrap().command else {
            panic!("expected run")
        };
        assert_eq!(run.model, "auto");
        let LmCommand::Run(best) = parse(&["run", "--best"]).unwrap().command else {
            panic!("expected run")
        };
        assert!(best.best);
        assert!(parse(&["run", "--best", "--fast"]).is_err());
        assert!(matches!(
            parse(&["hardware", "--json"]).unwrap().command,
            LmCommand::Hardware
        ));
        assert!(matches!(
            parse(&["recommend", "--mode", "fast"]).unwrap().command,
            LmCommand::Recommend(_)
        ));
        let LmCommand::Search(search) =
            parse(&["search", "qwen", "--installed", "--fit", "--task", "coding"])
                .unwrap()
                .command
        else {
            panic!("expected search")
        };
        assert_eq!(search.query.as_deref(), Some("qwen"));
        assert!(search.filters.installed && search.filters.fit);
    }

    #[test]
    fn dashboard_local_search_filters_use_the_cli_json_shape() {
        let root = cache::test_dir();
        let missing = root.0.join("untouched");
        let report = local_search_report(Some("Qwen"), Some(missing.clone()), 8192).unwrap();
        assert!(report["hardware"]["platform"].is_string());
        assert_eq!(report["query"], "Qwen");
        let candidates = report["recommendation"]["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 3);
        assert!(
            candidates.iter().all(|row| row["speed_source"] == "unknown"
                && row["measured_tokens_per_second"].is_null())
        );
        let filters = LocalSearchFilters {
            installed: true,
            ..Default::default()
        };
        let filtered =
            local_search_report_filtered(None, Some(missing.clone()), 8192, &filters).unwrap();
        assert_eq!(filtered["recommendation"]["candidates"], json!([]));
        assert!(!missing.exists());
    }

    #[test]
    fn parses_engine_removal_and_checks_required_values() {
        assert!(matches!(
            parse(&["rm", "--engine"]).unwrap().command,
            LmCommand::Rm {
                model: None,
                engine: true
            }
        ));
        assert!(parse(&["rm"]).is_err());
        assert!(parse(&["run", "qwen3", "--ctx", "0"]).is_err());
        assert!(parse(&["serve", "qwen3", "--threads", "0"]).is_err());
        assert!(parse(&["run", "qwen3", "--device", "gpu"]).is_err());
        let LmCommand::Run(run) = parse(&["run", "qwen3:4b", "--device", "vulkan"])
            .unwrap()
            .command
        else {
            panic!("expected run")
        };
        assert_eq!(run.engine.device, Choice::Vulkan);
        let LmCommand::Run(run) = parse(&["run", "qwen3:4b", "--device", "metal"])
            .unwrap()
            .command
        else {
            panic!("expected run")
        };
        assert_eq!(run.engine.device.fixed(), Some(Backend::Metal));
        assert!(parse(&["__supervise", "qwen3"]).is_err());
        let LmCommand::Serve(serve) = parse(&["serve", "qwen3"]).unwrap().command else {
            panic!("expected serve")
        };
        assert_eq!(serve.engine.ctx, 8192);
    }
}
