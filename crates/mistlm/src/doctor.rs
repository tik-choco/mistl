use crate::{
    DEFAULT_CONTEXT_TOKENS,
    cache::{self, Cache, Scratch},
    catalog::{MODELS, Model},
    download::Downloader,
    engine,
    gpu::{self, Adapter, Backend},
    hardware::Hardware,
    output, output_json, session,
};
use anyhow::{Result, bail};
use serde::Serialize;
use serde_json::json;
use std::{fs, path::Path};

#[derive(Serialize)]
struct Check {
    status: &'static str,
    check: String,
    detail: String,
}

struct Report {
    checks: Vec<Check>,
    machine: bool,
}

impl Report {
    fn add(&mut self, status: &'static str, check: impl Into<String>, detail: impl Into<String>) {
        self.checks.push(Check {
            status,
            check: check.into(),
            detail: detail.into(),
        });
    }

    fn error(
        &mut self,
        status: &'static str,
        check: impl Into<String>,
        detail: &str,
        error: &anyhow::Error,
    ) {
        self.add(status, check, format!("{detail} ({error:#})"));
    }

    fn print(self, path: &Path) -> Result<()> {
        if self.machine {
            output_json(&json!({"cache_dir": path.to_string_lossy(), "checks": self.checks}))?;
        } else {
            output(&format!("Cache  {}", path.display()))?;
            for check in &self.checks {
                output(&format!(
                    "[{}] {}  {}",
                    check.status, check.check, check.detail
                ))?;
            }
        }
        if self.checks.iter().any(|check| check.status == "fail") {
            bail!("One or more mistlm checks failed. Follow the steps above and run doctor again.");
        }
        Ok(())
    }
}

pub(crate) async fn run(path: &Path, downloads: &Downloader, machine: bool) -> Result<()> {
    let cache = Cache::open(path);
    let report = inspect(path, &cache, downloads, machine).await;
    report.print(cache.as_ref().map_or(path, |cache| cache.root.as_path()))
}

async fn inspect(
    path: &Path,
    cache: &Result<Cache>,
    downloads: &Downloader,
    machine: bool,
) -> Report {
    let mut report = Report {
        checks: Vec::new(),
        machine,
    };
    // The snapshot `search` and `hardware` use, taken before anything is hashed.
    let hw = Hardware::probe(path);
    match engine::pin(Backend::Cpu) {
        Ok(pin) => report.add("ok", "Platform", format!("{} has a pin for llama.cpp {}.", pin.platform, engine::BUILD)),
        Err(error) => report.error("fail", "Platform", "There is no pinned engine for this platform. See mistl releases for supported platforms.", &error),
    }
    check_ram(&hw, &mut report);
    match cache {
        Ok(cache) => check_cache(cache, &hw, &mut report, downloads.offline).await,
        Err(error) => report.error(
            "fail",
            "Cache",
            "Check permissions or use --cache-dir.",
            error,
        ),
    }
    match std::thread::available_parallelism() {
        Ok(threads) => report.add("ok", "CPU threads", threads.to_string()),
        Err(error) => report.error(
            "warn",
            "CPU threads",
            "Available threads are unknown. Set --threads if necessary.",
            &error.into(),
        ),
    }
    if downloads.offline {
        report.add(
            "ok",
            "Internet",
            "Reachability checks skipped in offline mode.",
        );
    } else {
        let (github, huggingface) = tokio::join!(
            downloads.reachable("https://github.com"),
            downloads.reachable("https://huggingface.co")
        );
        for (site, result) in [("github.com", github), ("huggingface.co", huggingface)] {
            match result {
                Ok(()) => report.add("ok", site, "Reachable."),
                Err(error) => report.error(
                    "fail",
                    site,
                    "Could not reach this download host. Check your network and proxy settings.",
                    &error,
                ),
            }
        }
    }
    report
}

fn check_ram(hw: &Hardware, report: &mut Report) {
    report.add(
        if hw.ram_known() { "ok" } else { "warn" },
        "RAM",
        format!("{}.", hw.ram_text()),
    );
}

/// The estimate of `search` at the default context, for an installed model.
fn check_model_ram(hw: &Hardware, model: &Model, report: &mut Report) {
    let ctx = DEFAULT_CONTEXT_TOKENS;
    let fit = hw.ram_fit(model, ctx);
    let need = format!(
        "Estimated need is {} with --ctx {ctx}",
        cache::mib(fit.need)
    );
    let available = fit.available.map(cache::mib).unwrap_or_default();
    let (status, detail) = match fit.fits() {
        None => (
            "warn",
            format!("Unknown. {need}, but available RAM is unknown."),
        ),
        Some(true) => ("ok", format!("{need}; {available} available now.")),
        Some(false) => (
            "warn",
            format!(
                "{need}, but only {available} are available now. {}",
                if fit.exceeds_total() {
                    "Try a smaller model or --ctx, or add RAM."
                } else {
                    "Close other programs, or try a smaller model or --ctx."
                }
            ),
        ),
    };
    report.add(status, format!("RAM for {}", model.alias()), detail);
}

async fn check_cache(cache: &Cache, hw: &Hardware, report: &mut Report, offline: bool) {
    let writable = [
        &cache.root,
        &cache.engines,
        &cache.models,
        &cache.downloads,
        &cache.run,
        &cache.logs,
    ]
    .into_iter()
    .try_for_each(|dir| Scratch::new(dir).map(drop));
    match writable {
        Ok(()) => report.add("ok", "Cache access", "Writable."),
        Err(error) => report.error(
            "fail",
            "Cache access",
            "Check cache permissions or use --cache-dir.",
            &error,
        ),
    }

    match cache::free_space(&cache.root) {
        Ok(free) if free < MODELS[0].size => report.add(
            "warn",
            "Free disk",
            format!(
                "{} available. Free space before pulling uncached models.",
                cache::mib(free)
            ),
        ),
        Ok(free) => report.add(
            "ok",
            "Free disk",
            format!("{} available.", cache::mib(free)),
        ),
        Err(error) => report.error(
            "fail",
            "Free disk",
            "Check that the cache filesystem is accessible.",
            &error,
        ),
    }

    let lock = cache.lock().await;
    if let Err(error) = &lock {
        report.error(
            "fail",
            "Cache lock",
            "Check cache permissions and retry.",
            error,
        );
        return;
    }

    check_gpus(cache, hw.gpus(), report, offline).await;

    if let Ok(pin) = engine::pin(Backend::Cpu) {
        let dir = pin.dir(cache);
        match cache::metadata(&dir) {
            Ok(None) => report.add(
                "ok",
                "Engine",
                "Not installed yet. Run `mistl lm pull qwen3` to install it.",
            ),
            result => {
                let check = result.and_then(|_| pin.verify(cache));
                match check {
                    Ok(()) => {
                        report.add("ok", "Engine tree", "Matches the pin.");
                        match engine::version(&dir, cache).await {
                            Ok(()) => report.add("ok", "llama-server --version", "Ran successfully."),
                            Err(error) => report.error("fail", "llama-server --version", "The verified engine could not run. Check the engine dependencies and run doctor again.", &error),
                        }
                    }
                    Err(error) => report.error("fail", "Engine tree", "Engine verification failed. Run `mistl lm pull qwen3` online to reinstall it.", &error),
                }
            }
        }
    }

    for model in MODELS {
        let alias = model.alias();
        match model.has_cached_files(cache) {
            Ok(false) => report.add("ok", &alias, "Not installed yet."),
            cached => {
                match cached.and_then(|_| model.verify(cache)) {
                    Ok(true) => report.add("ok", &alias, "Size and SHA-256 match the pin."),
                    Ok(false) => report.add("fail", &alias, format!("Model verification failed. Run `mistl lm pull {alias}` online.")),
                    Err(error) => report.error("fail", &alias, &format!("Could not verify the model. Check the cache and run `mistl lm pull {alias}` online."), &error),
                }
                check_model_ram(hw, model, report);
            }
        }
        if let Some(weights) = model.mlx
            && !matches!(weights.cached(cache), Ok(false))
        {
            let label = format!("{alias} for MLX");
            let repair = format!("Run `mistl lm pull {alias} --device mlx` online.");
            match weights.verify(cache) {
                Ok(true) => report.add("ok", label, "Sizes and SHA-256 match the pins."),
                Ok(false) => report.add(
                    "fail",
                    label,
                    format!("Model verification failed. {repair}"),
                ),
                Err(error) => report.error("fail", label, &repair, &error),
            }
        }
    }

    let partials = (|| -> Result<usize> {
        let mut count = 0;
        for entry in fs::read_dir(&cache.downloads)? {
            if entry?
                .path()
                .extension()
                .is_some_and(|ext| ext == "partial")
            {
                count += 1;
            }
        }
        Ok(count)
    })();
    match partials {
        Ok(0) => report.add("ok", "Partial downloads", "None."),
        Ok(count) => report.add(
            "warn",
            "Partial downloads",
            format!("{count} found. Run the original pull online to resume."),
        ),
        Err(error) => report.error(
            "fail",
            "Partial downloads",
            "Check permissions on the cache download directory.",
            &error,
        ),
    }
    match session::scan(cache) {
        Ok((_, 0)) => report.add("ok", "Stale session records", "None."),
        Ok((_, count)) => report.add(
            "warn",
            "Stale session records",
            format!("Removed {count} stale records."),
        ),
        Err(error) => report.error(
            "fail",
            "Session records",
            "Check permissions on the cache run directory and retry.",
            &error,
        ),
    }
}

/// What an empty `gpu::adapters` means. Outside Linux it covers only NVIDIA,
/// while a Vulkan engine lists the GPUs of every vendor itself.
fn no_adapter_detail(all_vendors: bool, vulkan: bool) -> &'static str {
    match (all_vendors, vulkan) {
        (true, _) => "None found.",
        (false, true) => {
            "The system check found no NVIDIA GPU. It does not cover other vendors; the Vulkan engine looks for those itself, see Backend vulkan."
        }
        (false, false) => "The system check found no NVIDIA GPU. It does not cover other vendors.",
    }
}

/// A machine without a usable GPU is fine, so nothing here is a failure.
async fn check_gpus(cache: &Cache, adapters: &[Adapter], report: &mut Report, offline: bool) {
    if adapters.is_empty() {
        report.add(
            "ok",
            "GPU",
            no_adapter_detail(
                cfg!(target_os = "linux"),
                engine::pin(Backend::Vulkan).is_ok(),
            ),
        );
    }
    for adapter in adapters {
        match &adapter.blocked {
            None => report.add(
                "ok",
                "GPU",
                format!("{}: {}.", adapter.name, adapter.describe()),
            ),
            Some(reason) => report.add(
                "warn",
                "GPU",
                format!(
                    "{}: {}. Not usable: {reason}.",
                    adapter.name,
                    adapter.describe()
                ),
            ),
        }
    }
    let mut auto = None;
    let mut deferred = Vec::new();
    for backend in Backend::GPU_ORDER {
        let label = format!("Backend {backend}");
        let status = if adapters.is_empty() { "ok" } else { "warn" };
        let pin = match engine::pin(backend) {
            Ok(pin) => pin,
            Err(error) => {
                report.add(status, label, format!("Not used. {error:#}"));
                continue;
            }
        };
        let size = cache::mib(pin.download_size());
        let runtime = match gpu::blocked(backend, adapters) {
            Ok(runtime) => runtime,
            Err(error) => {
                report.add(
                    status,
                    label,
                    format!("Pinned download is {size}. Not used. {error:#}"),
                );
                continue;
            }
        };
        if let Some(runtime) = runtime {
            report.add(
                "ok",
                "ROCm runtime",
                format!("{} ({})", runtime.dir.display(), runtime.version),
            );
        }
        let allowed = pin.auto_allowed(cache, offline);
        if !pin.installed(cache) {
            let detail = if pin.requires_explicit_install() {
                let note = pin.download_note(offline);
                deferred.push(note.clone());
                format!("Not downloaded yet. {note}")
            } else if offline {
                format!("Not downloaded yet ({size}). Run online to install it.")
            } else {
                format!(
                    "Not downloaded yet ({size}). The first run fetches it and then checks the GPU."
                )
            };
            report.add("ok", label, detail);
            if allowed {
                auto.get_or_insert(format!("{backend}, if its engine finds the GPU; else cpu."));
            }
            continue;
        }
        report.add(
            "ok",
            &label,
            format!("Installed. Pinned download is {size}."),
        );
        let devices = match pin.verify(cache) {
            Ok(()) => engine::devices(&pin.dir(cache), cache, backend, adapters).await,
            Err(error) => Err(error),
        };
        match devices {
            Ok(devices) if devices.is_empty() => {
                report.add(
                    "warn",
                    label,
                    "Not used. Its engine found no GPU it can use.",
                );
            }
            Ok(devices) => {
                for device in &devices {
                    report.add(
                        "ok",
                        &label,
                        format!("{} = {}: {}.", device.id, device.name, device.describe()),
                    );
                }
                if let Some(device) = gpu::best(devices) {
                    auto.get_or_insert(format!("{backend} on {} ({}).", device.name, device.id));
                }
            }
            Err(error) => report.error("warn", label, "Not used. Its engine failed.", &error),
        }
    }
    check_mlx(cache, report, offline);
    report.add(
        "ok",
        "--device auto",
        auto.unwrap_or_else(|| {
            if deferred.is_empty() {
                "cpu, for the reasons above.".into()
            } else {
                format!("cpu. {}", deferred.join(" "))
            }
        }),
    );
}

/// MLX-LM is an addition for Apple Silicon that only runs when it is named.
fn check_mlx(cache: &Cache, report: &mut Report, offline: bool) {
    let Ok(pin) = engine::pin(Backend::Mlx) else {
        return;
    };
    let label = "Backend mlx";
    if let Err(error) = gpu::blocked(Backend::Mlx, &[]) {
        report.add("ok", label, format!("Not usable. {error:#}"));
    } else if !pin.installed(cache) {
        let online = if offline { " online" } else { "" };
        report.add(
            "ok",
            label,
            format!(
                "Not downloaded yet. `--device mlx`{online} would download {}. `auto` does not use it.",
                cache::mib(pin.download_size())
            ),
        );
    } else {
        match pin.verify(cache) {
            Ok(()) => report.add(
                "ok",
                label,
                format!(
                    "{} matches the pin. Used only with `--device mlx`.",
                    pin.product()
                ),
            ),
            Err(error) => report.error(
                "fail",
                label,
                "Engine verification failed. Run `mistl lm pull qwen3 --device mlx` online to reinstall it.",
                &error,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        download::Network,
        hardware::tests::{hw_with_ram, search_status},
    };

    #[test]
    fn ram_and_model_fit_agree_with_search() {
        const GIB: u64 = 1 << 30;
        for (total, available) in [
            (Some(64 * GIB), Some(32 * GIB)),
            (Some(64 * GIB), Some(3 * GIB)),
            (Some(2 * GIB), Some(GIB)),
            (Some(64 * GIB), None),
            (None, Some(32 * GIB)),
            (None, None),
        ] {
            let hw = hw_with_ram(total, available);
            let mut report = Report {
                checks: Vec::new(),
                machine: false,
            };
            check_ram(&hw, &mut report);
            let ram = report.checks.pop().unwrap();
            let known = total.is_some() && available.is_some();
            assert_eq!(ram.status, if known { "ok" } else { "warn" });
            assert!(
                hw.human()
                    .contains(&format!("RAM: {}\n", ram.detail.trim_end_matches('.')))
            );
            for model in MODELS {
                check_model_ram(&hw, model, &mut report);
                let check = report.checks.pop().unwrap();
                let search = search_status(&hw, model, DEFAULT_CONTEXT_TOKENS);
                let expected = match search {
                    "fits_estimate" => "ok",
                    "insufficient_ram_estimate" | "ram_unknown" => "warn",
                    other => panic!("{other}"),
                };
                assert_eq!(check.status, expected, "{}", check.detail);
                assert_eq!(
                    check.detail.starts_with("Unknown."),
                    search == "ram_unknown"
                );
                assert!(check.detail.contains("Estimated need is "));
                if search == "insufficient_ram_estimate" {
                    let add = total == Some(2 * GIB);
                    assert_eq!(check.detail.contains("add RAM"), add, "{}", check.detail);
                }
            }
        }
    }

    #[tokio::test]
    async fn an_empty_system_list_does_not_rule_out_what_the_engine_may_find() {
        assert_eq!(no_adapter_detail(true, true), "None found.");
        let partial = no_adapter_detail(false, true);
        assert!(partial.contains("no NVIDIA GPU") && partial.contains("Backend vulkan"));
        // Nothing to point to where no Vulkan engine is pinned.
        assert!(!no_adapter_detail(false, false).contains("Vulkan"));

        let dir = cache::test_dir();
        let cache = Cache::open(&dir.0).unwrap();
        let mut report = Report {
            checks: Vec::new(),
            machine: false,
        };
        check_gpus(&cache, &[], &mut report, true).await;
        let find = |name: &str| report.checks.iter().find(|check| check.check == name);
        let gpu = find("GPU").unwrap();
        assert_eq!(gpu.status, "ok");
        assert_eq!(gpu.detail == "None found.", cfg!(target_os = "linux"));
        // The check that the text names.
        assert!(find("Backend vulkan").is_some());
    }

    #[tokio::test]
    async fn offline_doctor_diagnoses_without_reachability_checks() {
        let dir = cache::test_dir();
        let cache = Cache::open(&dir.0);
        let downloads = Downloader::new(true, Network::default()).unwrap();
        let report = inspect(&dir.0, &cache, &downloads, true).await;
        let find = |name: &str| report.checks.iter().find(|check| check.check == name);
        assert!(find("Internet").unwrap().detail.contains("skipped"));
        assert!(find("github.com").is_none() && find("huggingface.co").is_none());
        for name in ["RAM", "Free disk", "Engine", "qwen3:0.6b", "--device auto"] {
            assert!(find(name).is_some(), "{name}");
        }
    }
}
