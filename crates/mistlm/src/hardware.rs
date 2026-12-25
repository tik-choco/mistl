use crate::{
    cache::{self, Cache},
    catalog::{self, MODELS, Model, State},
    engine,
    estimate::{self, Measured},
    gpu,
    gpu::{Adapter, Backend, Choice},
    mlx::Weights,
};
use clap::ValueEnum;
use serde::Serialize;
use std::path::Path;

const MIB: u64 = 1 << 20;
const RAM_RESERVE: u64 = 512 * MIB;
const PARALLEL_SLOT_ALLOWANCE: u64 = 128 * MIB;
const DISK_RESERVE: u64 = 128 * MIB;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    #[default]
    Balanced,
    Best,
    Fast,
}

#[derive(Clone, Serialize)]
pub(crate) struct Hardware {
    platform: String,
    cpu_model: Option<String>,
    logical_cpus: Option<usize>,
    ram_total_bytes: Option<u64>,
    ram_available_bytes: Option<u64>,
    ram_source: &'static str,
    free_cache_disk_bytes: Option<u64>,
    gpus: Vec<Adapter>,
}

impl Hardware {
    pub(crate) fn probe(path: &Path) -> Self {
        let (ram_total_bytes, ram_available_bytes, ram_source) = memory();
        let free_cache_disk_bytes = path
            .ancestors()
            .filter(|p| !p.as_os_str().is_empty())
            .find(|p| p.exists())
            .or_else(|| path.is_relative().then_some(Path::new(".")))
            .and_then(|p| cache::free_space(p).ok());
        Self {
            platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            cpu_model: cpu_model(),
            logical_cpus: std::thread::available_parallelism().ok().map(|n| n.get()),
            ram_total_bytes,
            ram_available_bytes,
            ram_source,
            free_cache_disk_bytes,
            gpus: gpu::adapters(),
        }
    }

    pub(crate) fn gpus(&self) -> &[Adapter] {
        &self.gpus
    }

    pub(crate) fn ram_known(&self) -> bool {
        self.ram_total_bytes.is_some() && self.ram_available_bytes.is_some()
    }

    /// Total and currently available RAM and where the latter comes from.
    pub(crate) fn ram_text(&self) -> String {
        format!(
            "{} total / {} available ({})",
            amount(self.ram_total_bytes),
            amount(self.ram_available_bytes),
            self.ram_source,
        )
    }

    /// Shared by `search`, `recommend`, `run auto` and `doctor`.
    pub(crate) fn ram_fit(&self, model: &Model, ctx: u32) -> RamFit {
        let (need, _) = estimates(model, ctx);
        RamFit {
            need,
            available: self.ram_available_bytes,
            total: self.ram_total_bytes,
        }
    }

    pub(crate) fn human(&self) -> String {
        let mut s = format!(
            "{} · {} · {} logical CPUs\nRAM: {}\nFree cache disk: {}",
            self.platform,
            self.cpu_model.as_deref().unwrap_or("CPU model unknown"),
            self.logical_cpus
                .map_or_else(|| "unknown number of".into(), |n| n.to_string()),
            self.ram_text(),
            amount(self.free_cache_disk_bytes),
        );
        if self.gpus.is_empty() {
            s.push_str(
                "\nGPU: no adapter reported by this probe; run mistl lm doctor for backend checks.",
            );
        }
        for adapter in &self.gpus {
            s.push_str(&format!("\nGPU: {} ({})", adapter.name, adapter.describe()));
            if let Some(reason) = &adapter.blocked {
                s.push_str(&format!(" — {reason}"));
            }
        }
        s
    }
}

fn amount(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "unknown".into(), cache::mib)
}

/// The estimated RAM of a model against what the system reports.
pub(crate) struct RamFit {
    pub(crate) need: u64,
    pub(crate) available: Option<u64>,
    total: Option<u64>,
}

impl RamFit {
    /// Judged by the RAM available now. `None`: it is unknown, and the total
    /// is no substitute for it.
    pub(crate) fn fits(&self) -> Option<bool> {
        self.available.map(|available| self.need <= available)
    }

    /// Whether freeing RAM cannot help.
    pub(crate) fn exceeds_total(&self) -> bool {
        self.total.is_some_and(|total| self.need > total)
    }
}

/// The saved benchmark a speed comes from. Search starts no benchmark and does
/// not look at the load of the machine, so a speed never describes this moment.
#[derive(Clone, Serialize)]
struct SpeedConditions {
    /// The model that was measured; another one than the row if estimated.
    measured_model: String,
    measured_at_unix: Option<u64>,
    /// 1-minute load average when the benchmark started.
    load_average_at_start: Option<f64>,
    /// `null`: the load was not recorded.
    low_load: Option<bool>,
    /// Always false.
    reflects_current_load: bool,
    backend: Backend,
    context_tokens: u32,
    threads: u32,
    workload: &'static str,
}

impl SpeedConditions {
    fn load_text(&self) -> String {
        match (self.low_load, self.load_average_at_start) {
            (Some(true), _) => "at low load".into(),
            (Some(false), Some(load)) => format!("while the machine was busy, load {load:.1}"),
            _ => "at an unknown load".into(),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Candidate {
    pub(crate) model: String,
    pub(crate) parameters: &'static str,
    publisher: &'static str,
    repository: &'static str,
    /// Only under conditions where the estimate was checked (`estimate`).
    estimated_tokens_per_second: Option<f64>,
    estimate_from: Option<String>,
    estimate_error_percent: Option<u32>,
    measured_tokens_per_second: Option<f64>,
    speed_source: &'static str,
    speed_conditions: Option<SpeedConditions>,
    /// Published within the last 90 days, judged from `published`.
    latest: Option<bool>,
    published: &'static str,
    recommended: bool,
    quantization: &'static str,
    license: &'static str,
    model_bytes: u64,
    ram_estimate_bytes: u64,
    gpu_memory_estimate_bytes: u64,
    additional_disk_estimate_bytes: u64,
    // Only for a GPU of the selected backend. `null`: the CPU is selected, or
    // the device did not report enough information.
    dedicated_gpu_fit_estimate: Option<bool>,
    // Advisory metadata check, not a replacement for normal verification at run.
    pub(crate) cached_hint: bool,
    pub(crate) status: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Certainty {
    /// Nothing else can be used.
    Confirmed,
    /// The engine still has to find a GPU; `auto` falls back to the CPU.
    Expected,
    Unavailable,
}

/// The device a run with the same options would use, decided in the order of
/// `crate::plan`. Speed and VRAM fit are judged for this device only.
#[derive(Debug, Serialize)]
pub(crate) struct Target {
    requested: &'static str,
    backend: Backend,
    status: Certainty,
    /// Why this device cannot be used, or why `auto` uses no GPU.
    reason: Option<String>,
}

impl Target {
    fn new(choice: Choice, adapters: &[Adapter], cache: &Cache, offline: bool) -> Self {
        let target = |backend, status, reason| Self {
            requested: choice.name(),
            backend,
            status,
            reason,
        };
        let mut notes = Vec::new();
        if choice == Choice::Auto {
            let mut failure = None;
            for pin in Backend::GPU_ORDER
                .into_iter()
                .filter_map(|backend| engine::pin(backend).ok())
            {
                if let Err(error) = gpu::blocked(pin.backend, adapters) {
                    failure = Some(error);
                } else if pin.auto_allowed(cache, offline) {
                    return target(pin.backend, Certainty::Expected, None);
                } else if pin.requires_explicit_install() {
                    notes.push(pin.download_note(offline));
                }
            }
            if let Some(error) = failure.filter(|_| !adapters.is_empty()) {
                notes.push(format!("{error:#}"));
            }
        }
        let backend = choice.fixed().unwrap_or(Backend::Cpu);
        let problem = match gpu::blocked(backend, adapters).and_then(|_| engine::pin(backend)) {
            Err(error) => Some(format!("{error:#}")),
            Ok(pin) if offline && pin.verify(cache).is_err() => Some(format!(
                "The {backend} engine is not in the cache, and --offline does not download it."
            )),
            Ok(_) => None,
        };
        match problem {
            Some(problem) => target(backend, Certainty::Unavailable, Some(problem)),
            None if backend == Backend::Cpu => target(
                backend,
                Certainty::Confirmed,
                (!notes.is_empty()).then(|| notes.join(" ")),
            ),
            None => target(backend, Certainty::Expected, None),
        }
    }

    /// The files this device would load instead of the GGUF file.
    fn mlx(&self, model: &Model) -> Option<Weights> {
        model.mlx.filter(|_| self.backend == Backend::Mlx)
    }

    pub(crate) fn is_cpu(&self) -> bool {
        self.backend == Backend::Cpu && self.status == Certainty::Confirmed
    }

    fn vram_fit(&self, adapters: &[Adapter], need: u64) -> Option<bool> {
        (self.status == Certainty::Expected)
            .then(|| gpu::vram_fit(self.backend, adapters, need))
            .flatten()
    }

    fn human(&self) -> String {
        let reason = self.reason.as_deref().unwrap_or_default();
        match self.status {
            Certainty::Confirmed => format!("Runs on: CPU. {reason}").trim_end().into(),
            Certainty::Expected if self.requested == "auto" => format!(
                "Runs on: GPU ({}) if its engine finds one it can use, otherwise the CPU.",
                self.backend
            ),
            Certainty::Expected => {
                format!("Runs on: GPU ({}) if its engine finds one.", self.backend)
            }
            Certainty::Unavailable => format!("{} cannot be used: {reason}", self.backend),
        }
    }
}

/// Why no model is recommended, for readers that translate it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum NoSelection {
    NoNameMatch,
    NoUncensored,
    NotInstalled,
    DeviceUnavailable,
    NothingFits,
}

/// What the recommended model was chosen by, for readers that translate it.
/// None of these is a comparison of answer quality.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum SelectedBy {
    LargestFitting,
    SmallestFitting,
    DefaultModel,
    MeasuredSpeed,
    EstimatedSpeed,
}

impl SelectedBy {
    fn reason(self) -> &'static str {
        match self {
            Self::LargestFitting => {
                "Chosen by size: the largest model file among the candidates that fit."
            }
            Self::SmallestFitting => {
                "Chosen by size: the smallest model file among the candidates that fit; not measured speed."
            }
            Self::DefaultModel => "Chosen as the default: the mid-size model, because it fits.",
            Self::MeasuredSpeed => {
                "Fastest by saved speeds on this CPU, not by the speed right now; models without one may be faster."
            }
            Self::EstimatedSpeed => {
                "Fastest by a low-load estimate from another model measured earlier on this CPU, not by the speed right now; not measured itself."
            }
        }
    }
}

/// There is no evaluation that compares the catalog's exact files, with their
/// different quantizations, under equal conditions for a use. Add a variant only
/// together with such evidence (docs/lm-hardware.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Quality {
    NotEvaluated,
}

const NOTHING_FITS: &str = "No candidate passed the local RAM, disk and offline checks. Check the listed limits. If RAM is tight, try --ctx 4096, or choose an explicit model.";
const DEVICE_UNAVAILABLE: &str = "The selected device cannot be used.";

#[derive(Serialize)]
pub(crate) struct Report {
    mode: Mode,
    context_tokens: u32,
    pub(crate) device: Target,
    pub(crate) selected: Option<String>,
    reason: String,
    /// `null`: no model is recommended; see `no_selection`.
    selected_by: Option<SelectedBy>,
    quality: Quality,
    no_selection: Option<NoSelection>,
    pub(crate) candidates: Vec<Candidate>,
    estimate_note: &'static str,
}

impl Candidate {
    fn speed(&self) -> Option<f64> {
        self.measured_tokens_per_second
            .or(self.estimated_tokens_per_second)
    }

    /// Measured on a busy machine or at an unknown load: the model may be faster
    /// than its saved speed, never an argument that it is slow.
    fn may_be_faster(&self) -> bool {
        self.speed_conditions
            .as_ref()
            .is_some_and(|on| on.low_load != Some(true))
    }
}

impl Report {
    pub(crate) fn has_speed(&self) -> bool {
        self.candidates.iter().any(|c| c.speed().is_some())
    }

    pub(crate) fn has_estimate(&self) -> bool {
        self.candidates
            .iter()
            .any(|c| c.estimated_tokens_per_second.is_some())
    }

    /// Whether `benchmark --record` could replace an Unknown speed here, or one
    /// measured on a busy machine.
    pub(crate) fn can_be_measured(&self) -> bool {
        cfg!(all(target_os = "linux", target_arch = "x86_64"))
            && self.device.is_cpu()
            && self.candidates.iter().any(|c| {
                c.cached_hint && (c.measured_tokens_per_second.is_none() || c.may_be_faster())
            })
    }

    /// Why this model, in the same words for every command.
    pub(crate) fn why(&self) -> String {
        let Quality::NotEvaluated = self.quality;
        format!("{} Answer quality: not evaluated.", self.reason)
    }

    fn select(&mut self, choice: Option<(String, SelectedBy)>) {
        self.selected_by = choice.as_ref().map(|(_, by)| *by);
        if let Some(by) = self.selected_by {
            self.reason = by.reason().into();
        }
        self.selected = choice.map(|(model, _)| model);
    }

    pub(crate) fn human(&self) -> String {
        let mut s = match &self.selected {
            Some(name) => format!("Recommended: {name}. {}", self.why()),
            None => format!("No automatic recommendation. {}", self.why()),
        };
        s.push_str(&format!(" Context: {} tokens.", self.context_tokens));
        s.push_str(&format!("\n{}", self.device.human()));
        for c in &self.candidates {
            let installed = if c.cached_hint { " · Installed" } else { "" };
            let recommended = if c.recommended { " · Recommended" } else { "" };
            let new = if c.latest == Some(true) {
                " · New"
            } else {
                ""
            };
            let gpu = match c.dedicated_gpu_fit_estimate {
                Some(true) => "; dedicated GPU estimate: fits",
                Some(false) => "; dedicated GPU estimate: insufficient for full offload",
                None if self.device.status == Certainty::Expected => "; dedicated GPU fit: unknown",
                None => "",
            };
            let speed = match (
                &c.speed_conditions,
                c.measured_tokens_per_second,
                c.estimated_tokens_per_second,
            ) {
                (Some(on), Some(rate), _) => format!(
                    "{rate:.2} tok/s (measured earlier on this CPU {})",
                    on.load_text()
                ),
                (Some(on), None, Some(rate)) => format!(
                    "~{rate:.1} tok/s at low load (estimated from {} measured earlier on this CPU)",
                    on.measured_model
                ),
                _ => "Unknown".into(),
            };
            s.push_str(&format!(
                "\n{} ({} parameters, {}, {}, published {}){installed}{new}{recommended} — speed: {speed}; fit: {} ({} estimated RAM, {} additional cache disk){gpu}",
                c.model, c.parameters, c.quantization, cache::mib(c.model_bytes), c.published,
                c.status.replace('_', " "), cache::mib(c.ram_estimate_bytes),
                cache::mib(c.additional_disk_estimate_bytes),
            ));
        }
        s.push_str(&format!("\n{}", self.estimate_note));
        s
    }
}

/// Calculate conservatively from file size, measured baseline ranges and a
/// bounded per-token allowance. Neither estimate is a throughput measurement.
fn estimates(model: &Model, ctx: u32) -> (u64, u64) {
    estimates_for_tokens(model, u64::from(ctx))
}

fn estimates_for_tokens(model: &Model, tokens: u64) -> (u64, u64) {
    // Official Qwen3 configs: 8 key/value heads of 128 elements; llama.cpp
    // uses FP16 key and value caches by default. Model tensors are GGUF,
    // but their quantization does not shrink the context cache.
    let layers = match model.tag {
        "0.6b" | "1.7b" => 28,
        "4b" => 36,
        _ => 48, // Conservative default if a catalog entry is added.
    };
    let kv_allowance_per_token = layers * 8 * 128 * 2 * 2;
    let buffers = 448 * MIB;
    let runtime = model.size + buffers + tokens * kv_allowance_per_token;
    // Previous Linux CPU readings at the default context (docs/lm.md). Never
    // use a low estimate in preference to measured peak usage. At a shorter
    // context, retain this floor rather than guessing how much peak RAM fell.
    let measured_floor = match model.tag {
        "0.6b" => 1_600_000_000,
        "1.7b" => 2_800_000_000,
        "4b" => 5_400_000_000,
        _ => 0,
    } + tokens.saturating_sub(8192) * kv_allowance_per_token;
    (runtime.max(measured_floor) + RAM_RESERVE, runtime)
}

pub(crate) fn check_parallel_memory(
    model: &Model,
    ctx: u32,
    slots: u32,
    available: Option<u64>,
) -> anyhow::Result<()> {
    let alias = model.alias();
    let available = available.ok_or_else(|| {
        anyhow::anyhow!(
            "--parallel {slots} cannot be used for {alias} because available RAM is unknown. Use --parallel 1."
        )
    })?;
    // Each extra slot also grows the engine's compute buffers beyond its
    // context cache: qwen3:4b with 8 slots of 4096 peaked at 9394 MiB on a
    // Linux CPU, 3% above the cache-only estimate (docs/lm-parallel-2026-12-18.ja.md).
    let (required, _) = estimates_for_tokens(model, u64::from(ctx) * u64::from(slots));
    let required = required + u64::from(slots.saturating_sub(1)) * PARALLEL_SLOT_ALLOWANCE;
    anyhow::ensure!(
        required <= available,
        "--parallel {slots} needs about {} of RAM for {alias} with --ctx {ctx} per slot, but only {} are available. Use fewer slots or a smaller --ctx.",
        cache::mib(required),
        cache::mib(available),
    );
    Ok(())
}

fn inspector(path: &Path) -> Cache {
    // Paths only; `hardware` and `recommend` never create or modify cache files.
    Cache {
        root: path.to_owned(),
        engines: path.join("engines"),
        models: path.join("models"),
        downloads: path.join("downloads"),
        run: path.join("run"),
        logs: path.join("logs"),
    }
}

fn candidate(
    model: &Model,
    hw: &Hardware,
    target: &Target,
    ctx: u32,
    cached: bool,
    engine_bytes: Option<u64>,
    offline: bool,
) -> Candidate {
    // The estimates are those of the GGUF file, which is the larger one.
    let (_, gpu) = estimates(model, ctx);
    let ram = hw.ram_fit(model, ctx);
    let mlx = target.mlx(model);
    let size = mlx.map_or(model.size, |weights| weights.size());
    let disk = (if cached { 0 } else { size }) + engine_bytes.unwrap_or_default();
    let disk = disk + if disk == 0 { 0 } else { DISK_RESERVE };
    let status = match (engine_bytes, ram.fits(), hw.free_cache_disk_bytes) {
        (None, _, _) => "engine_unavailable",
        (_, _, _) if offline && !cached => "not_cached",
        (_, None, _) => "ram_unknown",
        (_, Some(false), _) => "insufficient_ram_estimate",
        (_, _, None) if disk > 0 => "cache_disk_unknown",
        (_, _, Some(free)) if free < disk => "insufficient_cache_disk",
        _ => "fits_estimate",
    };
    Candidate {
        model: model.alias(),
        parameters: model.tag,
        publisher: model.publisher,
        repository: mlx.map_or(model.repo, |weights| weights.repo),
        estimated_tokens_per_second: None,
        estimate_from: None,
        estimate_error_percent: None,
        measured_tokens_per_second: None,
        speed_source: "unknown",
        speed_conditions: None,
        latest: model.is_new(catalog::now()),
        published: model.published,
        recommended: false,
        quantization: match (mlx, model.tag) {
            (Some(weights), _) => weights.quantization,
            (None, "4b") => "Q4_K_M",
            _ => "Q8_0",
        },
        license: model.license,
        model_bytes: size,
        ram_estimate_bytes: ram.need,
        gpu_memory_estimate_bytes: gpu,
        additional_disk_estimate_bytes: disk,
        dedicated_gpu_fit_estimate: target.vram_fit(&hw.gpus, gpu),
        cached_hint: cached,
        status,
    }
}

fn pick(candidates: &[Candidate], mode: Mode) -> Option<(String, SelectedBy)> {
    let fitting = || candidates.iter().filter(|c| c.status == "fits_estimate");
    let smallest = || {
        let c = fitting().min_by_key(|c| c.model_bytes)?;
        Some((c, SelectedBy::SmallestFitting))
    };
    let (c, by) = match mode {
        Mode::Fast => smallest(),
        Mode::Best => fitting()
            .max_by_key(|c| c.model_bytes)
            .map(|c| (c, SelectedBy::LargestFitting)),
        Mode::Balanced => fitting()
            .find(|c| c.model == "qwen3:1.7b")
            .map(|c| (c, SelectedBy::DefaultModel))
            .or_else(smallest),
    }?;
    Some((c.model.clone(), by))
}

fn rank(candidates: &mut [Candidate], mode: Mode, selected: Option<&str>) {
    for c in &mut *candidates {
        c.recommended = Some(c.model.as_str()) == selected;
    }
    candidates.sort_by(|a, b| {
        b.recommended
            .cmp(&a.recommended)
            .then_with(|| (b.status == "fits_estimate").cmp(&(a.status == "fits_estimate")))
            .then_with(|| {
                if mode == Mode::Best {
                    b.model_bytes.cmp(&a.model_bytes)
                } else {
                    a.model_bytes.cmp(&b.model_bytes)
                }
            })
            .then_with(|| a.model.cmp(&b.model))
    });
}

pub(crate) fn apply_cpu_speed(
    report: &mut Report,
    hw: &Hardware,
    path: &Path,
    ctx: u32,
    threads: u32,
    fastest: bool,
) {
    let cache = inspector(path);
    // All models, because a filter may hide the one an estimate is based on.
    let measured: Vec<_> = MODELS
        .iter()
        .filter_map(|model| {
            let found = crate::benchmark_record::measured(&cache, model, ctx, threads)?;
            Some((model, found))
        })
        .collect();
    let conditions = estimate::Conditions {
        cpu: hw.cpu_model.as_deref(),
        logical_cpus: hw.logical_cpus,
        engine: engine::BUILD,
        ctx,
        threads,
    };
    fill_speeds(report, conditions, &measured);
    if fastest {
        rank_fastest(report);
    }
}

fn fill_speeds(report: &mut Report, on: estimate::Conditions, measured: &[(&Model, Measured)]) {
    let saved = |model: &Model, found: &Measured| SpeedConditions {
        measured_model: model.alias(),
        measured_at_unix: found.at,
        load_average_at_start: found.load,
        low_load: estimate::low_load(found.load, on.logical_cpus),
        reflects_current_load: false,
        backend: Backend::Cpu,
        context_tokens: on.ctx,
        threads: on.threads,
        workload: crate::benchmark_record::PROFILE,
    };
    let record = |model: &Model| measured.iter().find(|(m, _)| m.sha256 == model.sha256);
    for c in &mut report.candidates {
        let Ok(model) = crate::resolve(&c.model) else {
            continue;
        };
        if let Some((_, found)) = record(model) {
            c.speed_conditions = Some(saved(model, found));
            c.measured_tokens_per_second = Some(found.rate);
            c.speed_source = "measured_local_cpu";
        } else if let Some((rate, from)) = estimate::speed(on, model, measured) {
            c.speed_conditions = record(from).map(|(_, found)| saved(from, found));
            c.estimated_tokens_per_second = Some(rate);
            c.estimate_from = Some(from.alias());
            c.estimate_error_percent = Some(estimate::ERROR_PERCENT);
            c.speed_source = "estimated";
        }
    }
}

/// Whether every fitting model was itself measured here with these settings.
/// An estimate does not count, and one missing model could be the fastest.
fn all_measured(report: &Report) -> bool {
    let mut fitting = report
        .candidates
        .iter()
        .filter(|c| c.status == "fits_estimate")
        .peekable();
    fitting.peek().is_some() && fitting.all(|c| c.measured_tokens_per_second.is_some())
}

/// `run auto:fast` and `recommend --mode fast`: the choice of `search --fastest`
/// if measurements cover every fitting model, else still the smallest one.
fn rank_fast(report: &mut Report) {
    if all_measured(report) {
        rank_fastest(report);
    }
}

/// Orders by saved speeds. The load during the search plays no part.
fn rank_fastest(report: &mut Report) {
    let fits = |c: &Candidate| c.status == "fits_estimate";
    // Stable sort preserves the existing size ordering for the others.
    report.candidates.sort_by(|a, b| {
        fits(b).cmp(&fits(a)).then_with(|| {
            let speed = |c: &Candidate| c.speed().unwrap_or(0.0);
            speed(b).total_cmp(&speed(a))
        })
    });
    let Some(c) = report
        .candidates
        .first()
        .filter(|c| fits(c) && c.speed().is_some())
    else {
        return;
    };
    let by = if c.measured_tokens_per_second.is_some() {
        SelectedBy::MeasuredSpeed
    } else {
        SelectedBy::EstimatedSpeed
    };
    let choice = Some((c.model.clone(), by));
    report.select(choice);
    for c in &mut report.candidates {
        c.recommended = Some(c.model.as_str()) == report.selected.as_deref();
    }
    let busy: Vec<_> = report
        .candidates
        .iter()
        .filter(|c| fits(c) && c.may_be_faster())
        .map(|c| c.model.as_str())
        .collect();
    if !busy.is_empty() {
        report.reason.push_str(&format!(
            " Not measured at low load, so possibly faster than shown: {}.",
            busy.join(", ")
        ));
    }
}

pub(crate) fn filter(report: &mut Report, query: Option<&str>, flags: &crate::LocalSearchFilters) {
    let text = query.unwrap_or_default();
    let query = text.to_ascii_lowercase();
    let rows = &mut report.candidates;
    let mut empty = None;
    rows.retain(|c| {
        [
            c.model.as_str(),
            c.repository,
            c.publisher,
            c.license,
            c.quantization,
        ]
        .iter()
        .any(|text| text.to_ascii_lowercase().contains(&query))
    });
    if rows.is_empty() {
        empty = Some(NoSelection::NoNameMatch);
    }
    if flags.uncensored {
        rows.clear();
        empty = empty.or(Some(NoSelection::NoUncensored));
    }
    if flags.installed {
        rows.retain(|c| c.cached_hint);
        if rows.is_empty() {
            empty = empty.or(Some(NoSelection::NotInstalled));
        }
    }
    if flags.fit {
        rows.retain(|c| c.status == "fits_estimate");
    }
    report.select(pick(&report.candidates, report.mode));
    rank(
        &mut report.candidates,
        report.mode,
        report.selected.as_deref(),
    );
    if flags.latest && !flags.best && !flags.fastest {
        // Stable: models published on the same day keep their order.
        report.candidates.sort_by(|a, b| {
            (b.status == "fits_estimate")
                .cmp(&(a.status == "fits_estimate"))
                .then_with(|| b.published.cmp(a.published))
        });
    }
    if report.selected.is_some() {
        return;
    }
    let cause = empty.unwrap_or(if report.device.status == Certainty::Unavailable {
        NoSelection::DeviceUnavailable
    } else {
        NoSelection::NothingFits
    });
    report.no_selection = Some(cause);
    report.reason = match cause {
        NoSelection::NoNameMatch => {
            format!(
                "No model in the curated catalog matches {:?}.",
                crate::clean(text)
            )
        }
        NoSelection::NoUncensored => "No curated model is classified as uncensored.".into(),
        NoSelection::NotInstalled => "No matching model is installed.".into(),
        NoSelection::DeviceUnavailable => DEVICE_UNAVAILABLE.into(),
        NoSelection::NothingFits => NOTHING_FITS.into(),
    };
}

/// What `run auto` and `recommend` choose. Reads saved measurements, never makes any.
pub(crate) fn recommend(
    hw: &Hardware,
    path: &Path,
    mode: Mode,
    args: &crate::EngineArgs,
    offline: bool,
) -> Report {
    let mut report = recommend_for(hw, path, mode, args.ctx, args.device, offline);
    // A CPU measurement says nothing about a run that may use a GPU.
    if mode == Mode::Fast && report.device.is_cpu() {
        apply_cpu_speed(&mut report, hw, path, args.ctx, args.threads(), false);
        rank_fast(&mut report);
    }
    report
}

pub(crate) fn recommend_for(
    hw: &Hardware,
    path: &Path,
    mode: Mode,
    ctx: u32,
    choice: Choice,
    offline: bool,
) -> Report {
    let cache = inspector(path);
    let device = Target::new(choice, &hw.gpus, &cache, offline);
    let required = choice.fixed().unwrap_or(Backend::Cpu);
    let engine_bytes = engine::pin(required).ok().and_then(|pin| {
        if device.status == Certainty::Unavailable {
            return None;
        }
        if pin.installed(&cache) && pin.verify(&cache).is_ok() {
            return Some(0);
        }
        (!offline).then(|| pin.install_space_estimate())
    });
    // When auto can try a second engine before CPU fallback, budget for both.
    let engine_bytes = engine_bytes.map(|base| {
        if offline || choice != Choice::Auto {
            return base;
        }
        let cpu_dir = engine::pin(Backend::Cpu).ok().map(|pin| pin.dir(&cache));
        Backend::GPU_ORDER
            .into_iter()
            .filter_map(|backend| engine::pin(backend).ok())
            .filter(|pin| Some(pin.dir(&cache)) != cpu_dir && !pin.requires_explicit_install())
            .filter(|pin| gpu::blocked(pin.backend, &hw.gpus).is_ok())
            .filter(|pin| !pin.installed(&cache) || pin.verify(&cache).is_err())
            .fold(base, |total, pin| {
                total.saturating_add(pin.install_space_estimate())
            })
    });
    let mut candidates: Vec<_> = MODELS
        .iter()
        .map(|model| {
            let cached = match device.mlx(model) {
                Some(weights) => {
                    matches!(weights.state(&cache), Ok(State::Verified))
                        || (offline && matches!(weights.verify(&cache), Ok(true)))
                }
                None => {
                    matches!(model.state(&cache), Ok(State::Verified))
                        || (offline && matches!(model.verify(&cache), Ok(true)))
                }
            };
            candidate(model, hw, &device, ctx, cached, engine_bytes, offline)
        })
        .collect();
    let choice = pick(&candidates, mode);
    rank(
        &mut candidates,
        mode,
        choice.as_ref().map(|(model, _)| model.as_str()),
    );
    let no_selection = choice
        .is_none()
        .then_some(if device.status == Certainty::Unavailable {
            NoSelection::DeviceUnavailable
        } else {
            NoSelection::NothingFits
        });
    let mut report = Report {
        mode,
        context_tokens: ctx,
        reason: match no_selection {
            Some(NoSelection::DeviceUnavailable) => DEVICE_UNAVAILABLE,
            _ => NOTHING_FITS,
        }
        .into(),
        no_selection,
        device,
        selected: None,
        selected_by: None,
        quality: Quality::NotEvaluated,
        candidates,
        estimate_note: "Estimates only; full CPU fallback must fit RAM. Reported GPU memory does not guarantee runtime offload. Models are limited to the built-in curated catalog.",
    };
    report.select(choice);
    report
}

fn cpu_model() -> Option<String> {
    #[cfg(target_arch = "x86_64")]
    #[allow(unused_unsafe, reason = "CPUID requires unsafe on Rust 1.93")]
    {
        use std::arch::x86_64::__cpuid;
        // CPUID is available on all x86-64 CPUs. Only query extended brand
        // leaves when the CPU reports that they exist.
        if unsafe { __cpuid(0x8000_0000) }.eax >= 0x8000_0004 {
            let mut bytes = Vec::with_capacity(48);
            for leaf in 0x8000_0002..=0x8000_0004 {
                let x = unsafe { __cpuid(leaf) };
                for register in [x.eax, x.ebx, x.ecx, x.edx] {
                    bytes.extend(register.to_le_bytes());
                }
            }
            let name = crate::clean(String::from_utf8_lossy(&bytes).trim_matches('\0').trim());
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(cpu) = std::fs::read_to_string("/proc/cpuinfo") {
            for line in cpu.lines() {
                if let Some((key, value)) = line.split_once(':')
                    && matches!(key.trim(), "model name" | "Hardware")
                    && !value.trim().is_empty()
                {
                    return Some(crate::clean(value.trim()));
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(name) = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "machdep.cpu.brand_string"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| crate::clean(s.trim()))
        .filter(|s| !s.is_empty())
    {
        return Some(name);
    }
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn memory() -> (Option<u64>, Option<u64>, &'static str) {
    use std::{
        fs,
        path::{Component, PathBuf},
    };
    let mem = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let field = |key| {
        mem.lines()
            .find_map(|line| line.strip_prefix(key))?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    };
    let (mut total, mut available) = (field("MemTotal:"), field("MemAvailable:"));
    let cap_path = fs::read_to_string("/proc/self/cgroup").ok().and_then(|s| {
        s.lines()
            .find_map(|line| line.strip_prefix("0::"))
            .map(str::to_owned)
    });
    let mount = Path::new("/sys/fs/cgroup");
    let suffix = cap_path.as_deref().unwrap_or("/").trim_start_matches('/');
    let cap = if Path::new(suffix)
        .components()
        .all(|p| matches!(p, Component::Normal(_)))
    {
        mount.join(suffix)
    } else {
        PathBuf::from(mount)
    };
    let integer = |path| fs::read_to_string(path).ok()?.trim().parse::<u64>().ok();
    let mut restricted = false;
    for path in cap.ancestors().take_while(|p| p.starts_with(mount)) {
        if let Some(limit) = integer(path.join("memory.max")) {
            restricted = true;
            total = total.map(|ram| ram.min(limit));
            let remaining =
                integer(path.join("memory.current")).map(|used| limit.saturating_sub(used));
            available = match (available, remaining) {
                (Some(ram), Some(left)) => Some(ram.min(left)),
                _ => None,
            };
        }
    }
    (
        total,
        available,
        if restricted {
            "Linux MemAvailable capped by cgroup v2 headroom"
        } else {
            "Linux MemAvailable"
        },
    )
}

#[cfg(target_os = "macos")]
pub(crate) fn memory() -> (Option<u64>, Option<u64>, &'static str) {
    use std::process::Command;
    let total = Command::new("/usr/sbin/sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse().ok());
    let available = Command::new("/usr/bin/vm_stat")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| {
            let size = s
                .lines()
                .next()?
                .split("page size of ")
                .nth(1)?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()?;
            let pages = |key| {
                s.lines()
                    .find_map(|line| line.strip_prefix(key))?
                    .trim()
                    .trim_end_matches('.')
                    .parse::<u64>()
                    .ok()
            };
            pages("Pages free:")?
                .saturating_add(pages("Pages inactive:")?)
                .checked_mul(size)
        });
    (total, available, "macOS free + inactive pages estimate")
}

#[cfg(windows)]
pub(crate) fn memory() -> (Option<u64>, Option<u64>, &'static str) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) } != 0;
    (
        ok.then_some(status.ullTotalPhys),
        ok.then_some(status.ullAvailPhys),
        "Windows available physical memory",
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn memory() -> (Option<u64>, Option<u64>, &'static str) {
    (None, None, "not supported on this platform")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn hw_with_ram(total: Option<u64>, available: Option<u64>) -> Hardware {
        Hardware {
            ram_total_bytes: total,
            ..hw(available, None)
        }
    }

    /// The status `search` and `recommend` give a cached model.
    pub(crate) fn search_status(hw: &Hardware, model: &Model, ctx: u32) -> &'static str {
        candidate(model, hw, &cpu(), ctx, true, Some(0), true).status
    }

    /// Runs on every system of the CI. Only the plausibility is checked.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn this_system_reports_total_and_available_ram() {
        let (total, available, source) = memory();
        let (total, available) = (total.expect(source), available.expect(source));
        assert!(total >= 256 * MIB, "{total} bytes in total");
        assert!(available <= total, "{available} of {total} bytes available");
    }

    #[test]
    fn parallel_memory_budget_accounts_for_each_slots_context() {
        let model = catalog::resolve("qwen3:4b").unwrap();
        let ctx = 4096;
        let slots = 8;
        let (single, _) = estimates(model, ctx);
        let error = check_parallel_memory(model, ctx, slots, Some(single)).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("--parallel 8 needs about"));
        assert!(message.contains("for qwen3:4b with --ctx 4096 per slot"));
        assert!(check_parallel_memory(model, ctx, slots, Some(32 << 30)).is_ok());
        let error = check_parallel_memory(model, ctx, slots, None).unwrap_err();
        assert!(error.to_string().contains("available RAM is unknown"));
    }

    /// Peak RSS of llama-server b13358 on a Linux CPU with N slots of 4096
    /// tokens (docs/lm-parallel-2026-12-18.ja.md). The budget must not be lower.
    #[test]
    fn parallel_memory_budget_covers_measured_peaks() {
        for (alias, slots, peak_mib) in [
            ("qwen3:0.6b", 2, 1770),
            ("qwen3:0.6b", 4, 2770),
            ("qwen3:0.6b", 8, 4774),
            ("qwen3:4b", 8, 9394),
        ] {
            let model = catalog::resolve(alias).unwrap();
            let peak = peak_mib * MIB;
            assert!(
                check_parallel_memory(model, 4096, slots, Some(peak)).is_err(),
                "{alias} with {slots} slots fits in its measured peak"
            );
        }
    }

    fn hw(ram: Option<u64>, disk: Option<u64>) -> Hardware {
        Hardware {
            platform: "fixture".into(),
            cpu_model: None,
            logical_cpus: Some(4),
            ram_total_bytes: None,
            ram_available_bytes: ram,
            ram_source: "fixture",
            free_cache_disk_bytes: disk,
            gpus: Vec::new(),
        }
    }

    fn cpu() -> Target {
        Target {
            requested: "cpu",
            backend: Backend::Cpu,
            status: Certainty::Confirmed,
            reason: None,
        }
    }

    fn big_gpu(blocked: bool) -> Adapter {
        Adapter {
            name: "Example Card".into(),
            nvidia: true,
            driver_version: Some("580.10".into()),
            gfx: None,
            total: Some(64 << 30),
            free: Some(64 << 30),
            memory: gpu::Memory::Dedicated,
            blocked: blocked.then(|| "closed".into()),
        }
    }

    #[test]
    fn a_gpu_that_is_not_selected_does_not_affect_the_report() {
        let root = cache::test_dir();
        let mut hw = hw(Some(8 << 30), Some(64 << 30));
        hw.gpus = vec![big_gpu(false)];
        let report = recommend_for(&hw, &root.0, Mode::Balanced, 8192, Choice::Cpu, false);
        assert!(report.device.is_cpu());
        assert!(
            report
                .candidates
                .iter()
                .all(|c| c.dedicated_gpu_fit_estimate.is_none())
        );
        assert!(!report.human().contains("GPU estimate"));
        // ROCm cannot use an NVIDIA card.
        let report = recommend_for(&hw, &root.0, Mode::Balanced, 8192, Choice::Rocm, false);
        assert_eq!(report.device.status, Certainty::Unavailable);
        assert_eq!(report.no_selection, Some(NoSelection::DeviceUnavailable));
        assert!(report.selected.is_none());
        assert!(
            report
                .candidates
                .iter()
                .all(|c| c.dedicated_gpu_fit_estimate.is_none())
        );
        assert!(report.human().contains("rocm cannot be used: "));
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn auto_confirms_the_cpu_only_if_no_gpu_can_be_tried() {
        let root = cache::test_dir();
        let cache = inspector(&root.0);
        assert!(Target::new(Choice::Auto, &[], &cache, false).is_cpu());
        let closed = Target::new(Choice::Auto, &[big_gpu(true)], &cache, false);
        assert!(closed.is_cpu());
        assert!(closed.reason.unwrap().contains("closed"));
        // Whether this machine has a Vulkan loader decides the open one.
        let open = [big_gpu(false)];
        let target = Target::new(Choice::Auto, &open, &cache, false);
        assert_eq!(
            target.is_cpu(),
            gpu::blocked(Backend::Vulkan, &open).is_err()
        );
    }

    #[test]
    fn an_empty_result_names_the_filter_and_not_the_hardware() {
        let root = cache::test_dir();
        let hw = hw(Some(8 << 30), Some(64 << 30));
        let search = |query, flags: &crate::LocalSearchFilters, ctx| {
            let mut r = recommend_for(&hw, &root.0, Mode::Balanced, ctx, Choice::Cpu, false);
            filter(&mut r, query, flags);
            r
        };
        let none = crate::LocalSearchFilters::default();
        let flags = |installed, uncensored| crate::LocalSearchFilters {
            installed,
            uncensored,
            ..Default::default()
        };
        let report = search(Some("no-such-model"), &none, 8192);
        assert_eq!(report.no_selection, Some(NoSelection::NoNameMatch));
        assert!(report.reason.contains("no-such-model"));
        for (flags, ctx, cause) in [
            (flags(true, false), 8192, Some(NoSelection::NotInstalled)),
            (flags(false, true), 8192, Some(NoSelection::NoUncensored)),
            (
                flags(false, false),
                4_000_000,
                Some(NoSelection::NothingFits),
            ),
            (flags(false, false), 8192, None),
        ] {
            assert_eq!(search(Some("qwen"), &flags, ctx).no_selection, cause);
        }
    }

    #[test]
    fn saved_speeds_keep_their_conditions_and_the_order_says_what_is_uncertain() {
        let root = cache::test_dir();
        let hw = hw(Some(8 << 30), Some(64 << 30));
        let on = estimate::Conditions {
            cpu: Some("AMD Ryzen 9 7950X 16-Core Processor"),
            logical_cpus: Some(32),
            engine: engine::BUILD,
            ctx: 8192,
            threads: 8,
        };
        let saved = |rate, load| Measured {
            rate,
            load,
            at: Some(42),
        };
        let fastest = |measured: &[(&Model, Measured)]| {
            let mut r = recommend_for(&hw, &root.0, Mode::Fast, 8192, Choice::Cpu, false);
            fill_speeds(&mut r, on, measured);
            rank_fastest(&mut r);
            r
        };
        let [small, middle, large] = MODELS else {
            panic!("three models")
        };
        let row = |r: &Report, model: &Model| {
            let rows = serde_json::to_value(&r.candidates).unwrap();
            let rows = rows.as_array().unwrap().clone();
            rows.into_iter()
                .find(|c| c["model"] == model.alias())
                .unwrap()
        };

        // The small model was measured on a busy machine, the middle one was not.
        let r = fastest(&[
            (small, saved(14.0, Some(35.0))),
            (middle, saved(24.0, Some(2.0))),
        ]);
        assert_eq!(r.selected.as_deref(), Some("qwen3:1.7b"));
        assert!(r.reason.contains("not by the speed right now"));
        assert!(
            r.reason
                .ends_with("possibly faster than shown: qwen3:0.6b.")
        );
        let order: Vec<_> = r.candidates.iter().map(|c| c.model.as_str()).collect();
        assert_eq!(order, ["qwen3:1.7b", "qwen3:4b", "qwen3:0.6b"]);
        let busy = row(&r, small);
        assert_eq!(busy["measured_tokens_per_second"], 14.0);
        assert_eq!(busy["speed_conditions"]["low_load"], false);
        let estimated = row(&r, large);
        assert_eq!(estimated["speed_source"], "estimated");
        let conditions = &estimated["speed_conditions"];
        assert_eq!(conditions["measured_model"], "qwen3:1.7b");
        assert_eq!(conditions["measured_at_unix"], 42);
        assert_eq!(conditions["load_average_at_start"], 2.0);
        assert_eq!(conditions["low_load"], true);
        assert_eq!(conditions["reflects_current_load"], false);
        assert_eq!(conditions["backend"], "cpu");
        assert_eq!(conditions["context_tokens"], 8192);
        assert_eq!(conditions["threads"], 8);
        let text = r.human();
        assert!(text.contains(
            "14.00 tok/s (measured earlier on this CPU while the machine was busy, load 35.0)"
        ));
        assert!(text.contains("24.00 tok/s (measured earlier on this CPU at low load)"));
        assert!(text.contains("tok/s at low load (estimated from qwen3:1.7b measured earlier"));

        // Being measured on a busy machine does not push a faster model down.
        let r = fastest(&[
            (small, saved(65.0, Some(12.6))),
            (middle, saved(25.0, Some(2.0))),
        ]);
        assert_eq!(r.selected.as_deref(), Some("qwen3:0.6b"));
        assert!(
            r.reason
                .ends_with("possibly faster than shown: qwen3:0.6b.")
        );

        // An unlabeled record is no basis for an estimate, and is named.
        for load in [Some(35.0), None] {
            let r = fastest(&[(large, saved(9.0, load))]);
            assert_eq!(r.selected.as_deref(), Some("qwen3:4b"));
            assert!(r.reason.contains("models without one may be faster"));
            assert!(r.reason.ends_with("possibly faster than shown: qwen3:4b."));
            assert!(row(&r, small)["speed_conditions"].is_null());
        }

        // All at low load: an estimate may win, and the reason says so.
        let r = fastest(&[(large, saved(18.0, Some(2.0)))]);
        assert_eq!(r.selected.as_deref(), Some("qwen3:0.6b"));
        assert!(r.reason.contains("low-load estimate"));
        assert!(!r.reason.contains("than shown"));
    }

    #[test]
    fn the_fast_profile_needs_measurements_of_every_fitting_model() {
        let root = cache::test_dir();
        let on = estimate::Conditions {
            cpu: Some("AMD Ryzen 9 7950X 16-Core Processor"),
            logical_cpus: Some(32),
            engine: "b13358",
            ctx: 8192,
            threads: 8,
        };
        let saved = |rate, load| Measured {
            rate,
            load,
            at: Some(42),
        };
        // (`run auto:fast`, `search --fastest`)
        let both = |ram, measured: &[(&Model, Measured)]| {
            [rank_fast as fn(&mut Report), rank_fastest].map(|rank| {
                let mut hw = hw(Some(ram), Some(64 << 30));
                hw.logical_cpus = Some(32);
                let mut r = recommend_for(&hw, &root.0, Mode::Fast, 8192, Choice::Cpu, false);
                fill_speeds(&mut r, on, measured);
                rank(&mut r);
                serde_json::to_value(&r).unwrap()
            })
        };
        let [small, middle, large] = MODELS else {
            panic!("three models")
        };
        let quiet = Some(2.0);

        // All measured: the fastest, not the smallest, exactly as in the search;
        // also if one was measured on a busy machine, which the reason says.
        for load in [quiet, Some(35.0), None] {
            let [fast, search] = both(
                16 << 30,
                &[
                    (small, saved(20.0, load)),
                    (middle, saved(25.0, quiet)),
                    (large, saved(18.0, quiet)),
                ],
            );
            assert_eq!(fast, search);
            assert_eq!(fast["selected"], "qwen3:1.7b");
            assert_eq!(fast["selected_by"], "measured_speed");
            let reason = fast["reason"].as_str().unwrap();
            assert_eq!(reason.contains("than shown: qwen3:0.6b"), load != quiet);
        }
        // A model that does not fit needs no measurement.
        let two = [(small, saved(20.0, quiet)), (middle, saved(25.0, quiet))];
        let [fast, search] = both(4 << 30, &two);
        assert_eq!(fast, search);
        assert_eq!(fast["selected"], "qwen3:1.7b");

        // Otherwise the smallest one, with the reason of a choice by size. An
        // estimate fills no gap, even where the search has one for every model.
        for measured in [
            &two[..],
            &[(middle, saved(25.0, quiet))],
            &[(large, saved(18.0, Some(35.0)))],
            &[],
        ] {
            let [fast, search] = both(16 << 30, measured);
            assert_eq!(fast["selected"], "qwen3:0.6b");
            assert_eq!(fast["selected_by"], "smallest_fitting");
            assert_eq!(fast["reason"], SelectedBy::SmallestFitting.reason());
            assert_eq!(fast["candidates"][0]["model"], "qwen3:0.6b");
            for row in fast["candidates"].as_array().unwrap() {
                let is_measured = measured.iter().any(|(m, _)| row["model"] == m.alias());
                assert_eq!(row["measured_tokens_per_second"].is_number(), is_measured);
            }
            if measured.len() == 2 {
                assert_eq!(search["selected"], "qwen3:1.7b");
                assert!(
                    search["candidates"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|row| row["speed_source"] == "estimated")
                );
            }
        }
        // Nothing fits: measurements recommend nothing.
        let [fast, _] = both(1 << 30, &two);
        assert!(fast["selected"].is_null() && fast["selected_by"].is_null());
    }

    #[test]
    fn presets_are_deterministic_and_each_candidate_fits() {
        let hw = hw(Some(8 << 30), Some(10 << 30));
        let candidates: Vec<_> = MODELS
            .iter()
            .map(|m| candidate(m, &hw, &cpu(), 8192, false, Some(200 * MIB), false))
            .collect();
        for (mode, model, by) in [
            (Mode::Balanced, "qwen3:1.7b", SelectedBy::DefaultModel),
            (Mode::Best, "qwen3:4b", SelectedBy::LargestFitting),
            (Mode::Fast, "qwen3:0.6b", SelectedBy::SmallestFitting),
        ] {
            assert_eq!(pick(&candidates, mode), Some((model.into(), by)));
        }
        assert!(estimates(&MODELS[0], 32768).0 > estimates(&MODELS[0], 8192).0);
    }

    /// The same wish on the same machine gives the same model, order and reason,
    /// whichever command it is made with.
    #[test]
    fn every_way_to_ask_gives_the_same_choice_and_reason() {
        use crate::{EngineArgs, LmCommand, LocalSearchFilters, tests::parse};
        use serde_json::{Value, json};

        let root = cache::test_dir();
        let by_args = |hw: &Hardware, args: &[&str]| -> Value {
            let args = [args, &["--device", "cpu"]].concat();
            let recommended = |mode, engine: &EngineArgs| {
                let r = recommend(hw, &root.0, mode, engine, false);
                (serde_json::to_value(&r).unwrap(), r.why())
            };
            let (report, why) = match parse(&args).unwrap().command {
                LmCommand::Run(a) => recommended(crate::auto_mode(&a).unwrap().unwrap(), &a.engine),
                LmCommand::Recommend(a) => recommended(a.mode, &a.engine),
                LmCommand::Search(a) => {
                    let r = crate::search_report(
                        hw.clone(),
                        &root.0,
                        a.query.as_deref(),
                        &a.engine,
                        false,
                        &a.filters,
                    );
                    (
                        serde_json::to_value(&r.recommendation).unwrap(),
                        r.recommendation.why(),
                    )
                }
                _ => panic!("{args:?} chooses no model"),
            };
            assert_eq!(report["quality"], "not_evaluated");
            assert!(why.ends_with("Answer quality: not evaluated."));
            assert!(why.starts_with(report["reason"].as_str().unwrap()));
            report
        };
        // What the Dashboard sends.
        let by_dashboard = |hw: &Hardware, filters: Value| {
            let filters: LocalSearchFilters = serde_json::from_value(filters).unwrap();
            let engine = EngineArgs {
                ctx: crate::DEFAULT_CONTEXT_TOKENS,
                threads: None,
                device: Choice::Cpu,
                parallel: None,
                queue: None,
                queue_wait: None,
            };
            let r = crate::search_report(hw.clone(), &root.0, None, &engine, false, &filters);
            serde_json::to_value(&r.recommendation).unwrap()
        };
        let disk = Some(64 << 30);
        // Free RAM, then the model and basis of each group below.
        type Expected = Option<(&'static str, &'static str)>;
        let machines: [(Option<u64>, [Expected; 3]); 4] = [
            (
                Some(16 << 30),
                [
                    Some(("qwen3:4b", "largest_fitting")),
                    Some(("qwen3:0.6b", "smallest_fitting")),
                    Some(("qwen3:1.7b", "default_model")),
                ],
            ),
            (
                Some(4 << 30),
                [
                    Some(("qwen3:1.7b", "largest_fitting")),
                    Some(("qwen3:0.6b", "smallest_fitting")),
                    Some(("qwen3:1.7b", "default_model")),
                ],
            ),
            (
                Some(5 << 29),
                [
                    Some(("qwen3:0.6b", "largest_fitting")),
                    Some(("qwen3:0.6b", "smallest_fitting")),
                    Some(("qwen3:0.6b", "smallest_fitting")),
                ],
            ),
            (None, [None; 3]),
        ];
        let groups: [(&[&[&str]], Value); 3] = [
            (
                &[
                    &["search", "--best"],
                    &["search", "--task", "coding"],
                    &["recommend", "--mode", "best"],
                    &["run", "--best"],
                    &["run", "auto:quality"],
                    &["run", "auto:coding"],
                ],
                json!({"best": true}),
            ),
            (
                &[
                    &["search", "--fastest"],
                    &["recommend", "--mode", "fast"],
                    &["run", "--fast"],
                    &["run", "auto:fast"],
                ],
                json!({"fastest": true}),
            ),
            (
                &[
                    &["search"],
                    &["search", "--task", "japanese"],
                    &["recommend"],
                    &["run"],
                    &["run", "auto:japanese"],
                ],
                json!({}),
            ),
        ];
        for (ram, expected) in machines {
            let hw = hw(ram, disk);
            for ((commands, filters), expected) in groups.iter().zip(expected) {
                let first = by_dashboard(&hw, filters.clone());
                assert_eq!(first["selected"], json!(expected.map(|(model, _)| model)));
                assert_eq!(first["selected_by"], json!(expected.map(|(_, by)| by)));
                assert_eq!(first["no_selection"].is_null(), expected.is_some());
                for args in *commands {
                    let other = by_args(&hw, args);
                    assert_eq!(other, first, "{args:?} with {ram:?} bytes of RAM");
                }
            }
        }
        // A filter narrows the candidates, and the reason speaks only of those.
        let one = by_args(
            &hw(Some(16 << 30), disk),
            &["search", "qwen3:0.6b", "--best"],
        );
        assert_eq!(one["selected"], "qwen3:0.6b");
        assert!(
            one["reason"]
                .as_str()
                .unwrap()
                .contains("among the candidates")
        );
    }

    #[test]
    fn the_dashboard_words_every_basis_like_the_cli() {
        let page = include_str!("../../../src/web/assets/features/local-models.js");
        for by in [
            SelectedBy::LargestFitting,
            SelectedBy::SmallestFitting,
            SelectedBy::DefaultModel,
            SelectedBy::MeasuredSpeed,
            SelectedBy::EstimatedSpeed,
        ] {
            let code = serde_json::to_value(by).unwrap();
            let code = code.as_str().unwrap();
            assert!(
                page.contains(&format!("{code}:\"{}\"", by.reason())),
                "{code}"
            );
            assert_eq!(page.matches(&format!(" {code}:")).count(), 2, "{code}");
        }
    }

    #[test]
    fn insufficient_or_unknown_resources_and_offline_assets_do_not_trigger_downloads() {
        let model = &MODELS[0];
        let enough = hw(Some(8 << 30), Some(10 << 30));
        assert_eq!(
            candidate(
                model,
                &hw(None, Some(10 << 30)),
                &cpu(),
                8192,
                false,
                Some(0),
                false
            )
            .status,
            "ram_unknown"
        );
        assert_eq!(
            candidate(
                model,
                &hw(Some(8 << 30), Some(0)),
                &cpu(),
                8192,
                false,
                Some(200 * MIB),
                false
            )
            .status,
            "insufficient_cache_disk"
        );
        assert_eq!(
            candidate(model, &enough, &cpu(), 8192, false, Some(0), true).status,
            "not_cached"
        );
        assert_eq!(
            candidate(model, &enough, &cpu(), 8192, true, None, true).status,
            "engine_unavailable"
        );
        assert_eq!(
            candidate(model, &enough, &cpu(), 8192, true, Some(0), true)
                .additional_disk_estimate_bytes,
            0
        );

        // Offline, `auto` takes a cached model, and none if its fit is unknown.
        let offline = |hw: &Hardware, cached: &str| -> Vec<_> {
            MODELS
                .iter()
                .map(|m| candidate(m, hw, &cpu(), 8192, m.alias() == cached, Some(0), true))
                .collect()
        };
        for mode in [Mode::Balanced, Mode::Fast, Mode::Best] {
            for model in MODELS {
                let alias = model.alias();
                let chosen = pick(&offline(&enough, &alias), mode).map(|(name, _)| name);
                assert_eq!(chosen.as_deref(), Some(alias.as_str()));
                let unknown = offline(&hw(None, Some(10 << 30)), &alias);
                assert!(pick(&unknown, mode).is_none());
                assert!(unknown.iter().all(|c| {
                    c.status
                        == if c.model == alias {
                            "ram_unknown"
                        } else {
                            "not_cached"
                        }
                }));
            }
            assert!(pick(&offline(&enough, ""), mode).is_none());
        }
    }

    #[test]
    fn recommendation_does_not_create_a_cache() {
        let root = cache::test_dir();
        let path = root.0.join("not-created");
        let engine = crate::EngineArgs {
            ctx: 8192,
            threads: None,
            device: Choice::Cpu,
            parallel: None,
            queue: None,
            queue_wait: None,
        };
        for mode in [Mode::Balanced, Mode::Fast] {
            let report = recommend(&Hardware::probe(&path), &path, mode, &engine, true);
            assert!(report.selected.is_none());
        }
        assert!(!path.exists());
    }
}
