mod cache;
mod catalog;
mod chat;
mod doctor;
mod download;
mod engine;
mod gpu;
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
    time::Instant,
};

#[derive(Args)]
pub struct LmArgs {
    /// Use this cache directory instead of MISTLM_CACHE_DIR or the system default.
    #[arg(long, global = true, value_name = "DIR")]
    cache_dir: Option<PathBuf>,
    /// Use only cached assets and skip internet checks.
    #[arg(long, global = true)]
    offline: bool,
    /// Write machine-readable output for search, ls, ps, show, and doctor.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: LmCommand,
}

#[derive(Subcommand)]
enum LmCommand {
    /// Chat with a model.
    Run(RunArgs),
    /// Run a model in the background and register it as a local provider.
    Serve(ServeArgs),
    /// List active sessions.
    Ps,
    /// Stop active sessions, optionally for a single model.
    Stop { model: Option<String> },
    /// Search the pinned model catalog.
    Search { query: Option<String> },
    /// Download a model and the engine for the device it would run on.
    Pull {
        model: String,
        #[arg(long, value_enum, default_value_t, value_name = "DEVICE")]
        device: Choice,
    },
    /// List cached models.
    Ls,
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
    #[arg(long, default_value_t = 8192, value_parser = clap::value_parser!(u32).range(1..), value_name = "N")]
    ctx: u32,
    /// Set the number of CPU threads used by the engine (default: half of the CPU threads, at most 8).
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), value_name = "N")]
    threads: Option<u32>,
    /// Where to run. `auto` uses a GPU if one works and the CPU otherwise; the others never switch by themselves.
    #[arg(long, value_enum, default_value_t, value_name = "DEVICE")]
    device: Choice,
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
    }
}

#[derive(Args)]
struct RunArgs {
    model: String,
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
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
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
    if let LmCommand::Search { query } = command {
        return search(query.as_deref(), machine);
    }
    let path = Cache::path(cache_dir)?;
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
        LmCommand::Run(args) => {
            let model = resolve(&args.model)?;
            let downloads = Downloader::new(offline, Network::default())?;
            run_chat(args, model, &cache, &downloads).await
        }
        LmCommand::Serve(args) => {
            let model = resolve(&args.model)?;
            let downloads = Downloader::new(offline, Network::default())?;
            serve(args, model, &cache, &downloads, host).await
        }
        LmCommand::Supervise { serve, session_id } => {
            let model = resolve(&serve.model)?;
            let downloads = Downloader::new(offline, Network::default())?;
            supervise(serve, model, &cache, &downloads, host, session_id).await
        }
        LmCommand::Ps => ps(&cache, machine),
        LmCommand::Stop { model } => {
            let alias = model.as_deref().map(resolve).transpose()?.map(Model::alias);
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
            let model = resolve(&model)?;
            let downloads = Downloader::new(offline, Network::default())?;
            let _lock = cache.lock().await?;
            let (plan, _) = prepare(&cache, &downloads, model, device).await?;
            if let Some(note) = &plan.note {
                eprintln!("Prepared for the CPU. {note}");
            }
            output(&format!(
                "{} and llama.cpp {} ({}) are verified and ready.",
                model.alias(),
                engine::BUILD,
                plan.backend
            ))
        }
        LmCommand::Ls => ls(&cache, machine),
        LmCommand::Show { model } => show(&cache, resolve(&model)?, machine),
        LmCommand::Rm { model, engine } => {
            let model = model.as_deref().map(resolve).transpose()?;
            rm(&cache, model, engine).await
        }
        LmCommand::Update => {
            let downloads = Downloader::new(offline, Network::default())?;
            update(&cache, &downloads).await
        }
        LmCommand::Search { .. } | LmCommand::Doctor => unreachable!(),
    }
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
    let plan = plan(cache, downloads, &model.alias(), choice).await?;
    let new = model.state(cache)? == State::Missing;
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
        result => result?,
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
    command
        .stdin(Stdio::null())
        .stdout(output_file.try_clone()?)
        .stderr(output_file);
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
    }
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
            _ = tokio::time::sleep(session::POLL) => {},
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
    let client = engine::local_client()?;
    let stop = owner.wait_for_stop();
    let (mut process, endpoint) = tokio::select! {
        result = start(plan, &file, &mut owner, cache, downloads, &args.engine, &client) => result?,
        _ = signals.next() => bail!("Interrupted."),
        _ = stop => return Ok(()),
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
        }
    }
    .await;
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

fn search(query: Option<&str>, machine: bool) -> Result<()> {
    let filter = query.unwrap_or_default().to_ascii_lowercase();
    let matches: Vec<_> = MODELS
        .iter()
        .filter(|model| {
            [
                model.alias(),
                model.repo.to_ascii_lowercase(),
                model.file.to_ascii_lowercase(),
                model.license.to_ascii_lowercase(),
            ]
            .iter()
            .any(|text| text.contains(&filter))
        })
        .collect();
    if machine {
        return output_json(&matches);
    }
    if matches.is_empty() {
        return output("No matching pinned models.");
    }
    for model in matches {
        output(&format!(
            "{}  {}  {}  {}  {}",
            model.alias(),
            cache::mib(model.size),
            model.publisher,
            model.license,
            model.note
        ))?;
    }
    Ok(())
}

#[derive(Serialize)]
struct Installed {
    model: String,
    file: PathBuf,
    size: u64,
    state: State,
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
            "{}  {}  {}",
            item.model,
            cache::mib(item.size),
            item.state
        ))?;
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
    let file = model.relative_path(cache);
    if machine {
        return output_json(&json!({
            "alias": model.alias(), "model": model, "cache_dir": cache.root.to_string_lossy(),
            "installed_path": file, "state": state,
            "engine": {"build": engine::BUILD, "commit": engine::COMMIT, "license": engine::LICENSE, "pin": pinned, "cuda_pin": cuda, "rocm_pin": rocm, "vulkan_pin": vulkan, "metal_pin": metal}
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
    for pin in [pinned, cuda, rocm, vulkan, metal].into_iter().flatten() {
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
        })
        .collect();
    if machine {
        return output_json(&list);
    }
    if list.is_empty() {
        return output("No active mistlm sessions.");
    }
    for item in records {
        output(&format!(
            "{}  {}  {}  127.0.0.1:{}  {}",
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
mod tests {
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

    fn parse(args: &[&str]) -> Result<LmArgs, clap::Error> {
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

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    #[test]
    fn explicit_metal_never_prepares_cpu_or_downloads_a_model() {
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

        let root = cache::test_dir();
        let args = parse(&[
            "--offline",
            "--cache-dir",
            root.0.to_str().unwrap(),
            "run",
            "qwen3:4b",
            "--device",
            "metal",
        ])
        .unwrap();
        let error = run(args, &UnusedHost).unwrap_err().to_string();
        assert!(error.contains("--device metal cannot be used"), "{error}");
        assert!(
            error.contains("Nothing was run on the CPU instead."),
            "{error}"
        );
        let cache = Cache::open(&root.0).unwrap();
        assert_eq!(std::fs::read_dir(cache.engines).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(cache.models).unwrap().count(), 0);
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
