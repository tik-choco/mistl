use crate::{
    cache::{self, Cache, Scratch},
    catalog::MODELS,
    download::Downloader,
    engine,
    gpu::{self, Backend},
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
    let mut report = Report {
        checks: Vec::new(),
        machine,
    };
    match engine::pin(Backend::Cpu) {
        Ok(pin) => report.add("ok", "Platform", format!("{} has a pin for llama.cpp {}.", pin.platform, engine::BUILD)),
        Err(error) => report.error("fail", "Platform", "There is no pinned engine for this platform. See mistl releases for supported platforms.", &error),
    }
    let cache = Cache::open(path);
    match &cache {
        Ok(cache) => check_cache(cache, &mut report, downloads.offline).await,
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
    report.print(cache.as_ref().map_or(path, |cache| cache.root.as_path()))
}

async fn check_cache(cache: &Cache, report: &mut Report, offline: bool) {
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

    check_gpus(cache, report, offline).await;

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

    let ram = total_ram();
    if let Some(ram) = ram {
        report.add("ok", "RAM", format!("{} total.", cache::mib(ram)));
    } else {
        report.add("warn", "RAM", "Total RAM is unknown on this machine.");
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
                if ram.is_some_and(|ram| ram <= model.size) {
                    report.add(
                        "warn",
                        format!("RAM for {alias}"),
                        format!(
                            "The model alone needs {}. Try a smaller model or add RAM.",
                            cache::mib(model.size)
                        ),
                    );
                }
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

/// A machine without a usable GPU is fine, so nothing here is a failure.
async fn check_gpus(cache: &Cache, report: &mut Report, offline: bool) {
    let adapters = gpu::adapters();
    if adapters.is_empty() {
        report.add(
            "ok",
            "GPU",
            if cfg!(target_os = "linux") {
                "None found."
            } else {
                "No NVIDIA GPU found. mistl does not look for others on this system."
            },
        );
    }
    for adapter in &adapters {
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
        let runtime = match gpu::blocked(backend, &adapters) {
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
            Ok(()) => engine::devices(&pin.dir(cache), cache, backend, &adapters).await,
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

fn total_ram() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
        let amount = meminfo
            .lines()
            .find_map(|line| line.strip_prefix("MemTotal:"))?;
        amount
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    }
    #[cfg(not(target_os = "linux"))]
    None
}
