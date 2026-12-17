use crate::{
    cache::{self, Cache},
    catalog::{MODELS, Model, State},
    engine, gpu,
    gpu::{Adapter, Backend, Choice, Memory},
};
use clap::ValueEnum;
use serde::Serialize;
use std::path::Path;

const MIB: u64 = 1 << 20;
const RAM_RESERVE: u64 = 512 * MIB;
const DISK_RESERVE: u64 = 128 * MIB;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    #[default]
    Balanced,
    Best,
    Fast,
}

#[derive(Serialize)]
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

    pub(crate) fn human(&self) -> String {
        let amount = |bytes: Option<u64>| bytes.map_or_else(|| "unknown".into(), cache::mib);
        let mut s = format!(
            "{} · {} · {} logical CPUs\nRAM: {} total / {} available ({})\nFree cache disk: {}",
            self.platform,
            self.cpu_model.as_deref().unwrap_or("CPU model unknown"),
            self.logical_cpus
                .map_or_else(|| "unknown number of".into(), |n| n.to_string()),
            amount(self.ram_total_bytes),
            amount(self.ram_available_bytes),
            self.ram_source,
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

#[derive(Serialize)]
pub(crate) struct Candidate {
    pub(crate) model: String,
    pub(crate) parameters: &'static str,
    publisher: &'static str,
    repository: &'static str,
    estimated_tokens_per_second: Option<f64>,
    measured_tokens_per_second: Option<f64>,
    speed_source: &'static str,
    latest: Option<bool>,
    recommended: bool,
    quantization: &'static str,
    license: &'static str,
    model_bytes: u64,
    ram_estimate_bytes: u64,
    gpu_memory_estimate_bytes: u64,
    additional_disk_estimate_bytes: u64,
    // `null` means the device did not report enough information.
    dedicated_gpu_fit_estimate: Option<bool>,
    // Advisory metadata check, not a replacement for normal verification at run.
    pub(crate) cached_hint: bool,
    pub(crate) status: &'static str,
}

#[derive(Serialize)]
pub(crate) struct Report {
    mode: Mode,
    context_tokens: u32,
    pub(crate) selected: Option<String>,
    pub(crate) reason: &'static str,
    pub(crate) candidates: Vec<Candidate>,
    estimate_note: &'static str,
}

impl Report {
    pub(crate) fn human(&self) -> String {
        let mut s = match &self.selected {
            Some(name) => format!("Recommended: {name}. {}", self.reason),
            None => format!("No automatic recommendation. {}", self.reason),
        };
        s.push_str(&format!(" Context: {} tokens.", self.context_tokens));
        for c in &self.candidates {
            let installed = if c.cached_hint { " · Installed" } else { "" };
            let recommended = if c.recommended { " · Recommended" } else { "" };
            let gpu = match c.dedicated_gpu_fit_estimate {
                Some(true) => "; dedicated GPU estimate: fits",
                Some(false) => "; dedicated GPU estimate: insufficient for full offload",
                None => "; dedicated GPU fit: unknown",
            };
            let speed = c.measured_tokens_per_second.map_or_else(
                || "Unknown".into(),
                |rate| format!("{rate:.2} tok/s (measured local CPU)"),
            );
            s.push_str(&format!(
                "\n{} ({} parameters, {}, {}){installed}{recommended} — speed: {speed}; fit: {} ({} estimated RAM, {} additional cache disk){gpu}",
                c.model, c.parameters, c.quantization, cache::mib(c.model_bytes),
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
    let runtime = model.size + buffers + u64::from(ctx) * kv_allowance_per_token;
    // Previous Linux CPU readings at the default context (docs/lm.md). Never
    // use a low estimate in preference to measured peak usage. At a shorter
    // context, retain this floor rather than guessing how much peak RAM fell.
    let measured_floor = match model.tag {
        "0.6b" => 1_600_000_000,
        "1.7b" => 2_800_000_000,
        "4b" => 5_400_000_000,
        _ => 0,
    } + u64::from(ctx.saturating_sub(8192)) * kv_allowance_per_token;
    (runtime.max(measured_floor) + RAM_RESERVE, runtime)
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
    ctx: u32,
    cached: bool,
    engine_bytes: Option<u64>,
    offline: bool,
) -> Candidate {
    let (ram, gpu) = estimates(model, ctx);
    let dedicated_gpu_free = hw
        .gpus
        .iter()
        .filter(|a| a.memory == Memory::Dedicated && a.blocked.is_none())
        .filter_map(|a| a.free)
        .max();
    let disk = (if cached { 0 } else { model.size }) + engine_bytes.unwrap_or_default();
    let disk = disk + if disk == 0 { 0 } else { DISK_RESERVE };
    let status = match (
        engine_bytes,
        hw.ram_available_bytes,
        hw.free_cache_disk_bytes,
    ) {
        (None, _, _) => "engine_unavailable",
        (_, _, _) if offline && !cached => "not_cached",
        (_, None, _) => "ram_unknown",
        (_, Some(available), _) if available < ram => "insufficient_ram_estimate",
        (_, _, None) if disk > 0 => "cache_disk_unknown",
        (_, _, Some(free)) if free < disk => "insufficient_cache_disk",
        _ => "fits_estimate",
    };
    Candidate {
        model: model.alias(),
        parameters: model.tag,
        publisher: model.publisher,
        repository: model.repo,
        estimated_tokens_per_second: None,
        measured_tokens_per_second: None,
        speed_source: "unknown",
        latest: None,
        recommended: false,
        quantization: match model.tag {
            "4b" => "Q4_K_M",
            _ => "Q8_0",
        },
        license: model.license,
        model_bytes: model.size,
        ram_estimate_bytes: ram,
        gpu_memory_estimate_bytes: gpu,
        additional_disk_estimate_bytes: disk,
        dedicated_gpu_fit_estimate: dedicated_gpu_free.map(|free| free >= gpu),
        cached_hint: cached,
        status,
    }
}

fn pick(candidates: &[Candidate], mode: Mode) -> Option<&Candidate> {
    let fitting = || candidates.iter().filter(|c| c.status == "fits_estimate");
    match mode {
        Mode::Fast => fitting().min_by_key(|c| c.model_bytes),
        Mode::Best => fitting().max_by_key(|c| c.model_bytes),
        Mode::Balanced => fitting()
            .find(|c| c.model == "qwen3:1.7b")
            .or_else(|| fitting().min_by_key(|c| c.model_bytes)),
    }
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
    path: &Path,
    ctx: u32,
    threads: u32,
    fastest: bool,
) {
    let cache = inspector(path);
    for c in &mut report.candidates {
        if let Ok(model) = crate::resolve(&c.model)
            && let Some(rate) = crate::benchmark_record::measured(&cache, model, ctx, threads)
        {
            c.measured_tokens_per_second = Some(rate);
            c.speed_source = "measured_local_cpu";
        }
    }
    if fastest {
        // Stable sort preserves the existing size ordering for unmeasured ties.
        report.candidates.sort_by(|a, b| {
            (b.status == "fits_estimate")
                .cmp(&(a.status == "fits_estimate"))
                .then_with(|| {
                    b.measured_tokens_per_second
                        .unwrap_or(0.0)
                        .total_cmp(&a.measured_tokens_per_second.unwrap_or(0.0))
                })
        });
        if let Some(c) = report
            .candidates
            .first()
            .filter(|c| c.status == "fits_estimate" && c.measured_tokens_per_second.is_some())
        {
            report.selected = Some(c.model.clone());
            report.reason = "Fastest measured local CPU result among fitting models with comparable evidence; unmeasured models may be faster.";
            for c in &mut report.candidates {
                c.recommended = Some(c.model.as_str()) == report.selected.as_deref();
            }
        }
    }
}

pub(crate) fn filter(report: &mut Report, query: Option<&str>, flags: &crate::LocalSearchFilters) {
    let query = query.unwrap_or_default().to_ascii_lowercase();
    report.candidates.retain(|c| {
        !flags.uncensored
            && [
                c.model.as_str(),
                c.repository,
                c.publisher,
                c.license,
                c.quantization,
            ]
            .iter()
            .any(|text| text.to_ascii_lowercase().contains(&query))
            && (!flags.fit || c.status == "fits_estimate")
            && (!flags.installed || c.cached_hint)
    });
    report.selected = pick(&report.candidates, report.mode).map(|c| c.model.clone());
    rank(
        &mut report.candidates,
        report.mode,
        report.selected.as_deref(),
    );
    if report.selected.is_none() {
        report.reason = "No displayed model passed the fit checks.";
    }
}

pub(crate) fn recommend(
    path: &Path,
    mode: Mode,
    ctx: u32,
    choice: Choice,
    offline: bool,
) -> Report {
    recommend_for(&Hardware::probe(path), path, mode, ctx, choice, offline)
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
    let required = choice.fixed().unwrap_or(Backend::Cpu);
    let engine_bytes = engine::pin(required).ok().and_then(|pin| {
        if required != Backend::Cpu && gpu::blocked(required, &hw.gpus).is_err() {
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
            let cached = matches!(model.state(&cache), Ok(State::Verified))
                || (offline && matches!(model.verify(&cache), Ok(true)));
            candidate(model, hw, ctx, cached, engine_bytes, offline)
        })
        .collect();
    let selected = pick(&candidates, mode).map(|c| c.model.clone());
    rank(&mut candidates, mode, selected.as_deref());
    let reason = match (selected.as_ref(), mode) {
        (None, _) => {
            "No pinned model passed the local RAM, disk and offline checks. Check the listed limits. If RAM is tight, try --ctx 4096, or choose an explicit model."
        }
        (Some(_), Mode::Best) => {
            "Largest fitting model in the pinned catalog; not a measured quality ranking."
        }
        (Some(_), Mode::Fast) => {
            "Smallest fitting model in the pinned catalog; not measured speed."
        }
        (Some(_), Mode::Balanced) => {
            "Prefers the mid-size model when it fits; otherwise uses the smallest fitting model."
        }
    };
    Report {
        mode,
        context_tokens: ctx,
        selected,
        reason,
        candidates,
        estimate_note: "Estimates only; full CPU fallback must fit RAM. Reported GPU memory does not guarantee runtime offload. Models are limited to the built-in curated catalog.",
    }
}

fn cpu_model() -> Option<String> {
    #[cfg(target_arch = "x86_64")]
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
                if let Some((key, value)) = line.split_once(':') {
                    if matches!(key.trim(), "model name" | "Hardware") && !value.trim().is_empty() {
                        return Some(crate::clean(value.trim()));
                    }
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
fn memory() -> (Option<u64>, Option<u64>, &'static str) {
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
fn memory() -> (Option<u64>, Option<u64>, &'static str) {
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
fn memory() -> (Option<u64>, Option<u64>, &'static str) {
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
fn memory() -> (Option<u64>, Option<u64>, &'static str) {
    (None, None, "not supported on this platform")
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn presets_are_deterministic_and_each_candidate_fits() {
        let hw = hw(Some(8 << 30), Some(10 << 30));
        let candidates: Vec<_> = MODELS
            .iter()
            .map(|m| candidate(m, &hw, 8192, false, Some(200 * MIB), false))
            .collect();
        assert_eq!(
            pick(&candidates, Mode::Balanced).unwrap().model,
            "qwen3:1.7b"
        );
        assert_eq!(pick(&candidates, Mode::Best).unwrap().model, "qwen3:4b");
        assert_eq!(pick(&candidates, Mode::Fast).unwrap().model, "qwen3:0.6b");
        assert!(estimates(&MODELS[0], 32768).0 > estimates(&MODELS[0], 8192).0);
    }

    #[test]
    fn insufficient_or_unknown_resources_and_offline_assets_do_not_trigger_downloads() {
        let model = &MODELS[0];
        let enough = hw(Some(8 << 30), Some(10 << 30));
        assert_eq!(
            candidate(
                model,
                &hw(None, Some(10 << 30)),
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
                8192,
                false,
                Some(200 * MIB),
                false
            )
            .status,
            "insufficient_cache_disk"
        );
        assert_eq!(
            candidate(model, &enough, 8192, false, Some(0), true).status,
            "not_cached"
        );
        assert_eq!(
            candidate(model, &enough, 8192, true, None, true).status,
            "engine_unavailable"
        );
        assert_eq!(
            candidate(model, &enough, 8192, true, Some(0), true).additional_disk_estimate_bytes,
            0
        );
    }

    #[test]
    fn recommendation_does_not_create_a_cache() {
        let root = cache::test_dir();
        let path = root.0.join("not-created");
        let report = recommend(&path, Mode::Balanced, 8192, Choice::Cpu, true);
        assert!(report.selected.is_none());
        assert!(!path.exists());
    }
}
