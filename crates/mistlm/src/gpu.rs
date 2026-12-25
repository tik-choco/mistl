//! Which GPU can run the engine, and why not.
//!
//! Two steps, so that nothing is downloaded for a GPU that cannot work: first
//! what the system says (`adapters`, `blocked`), then what the pinned engine
//! itself finds (`engine::devices`).
use crate::{cache, clean, engine, mlx};
#[cfg(target_os = "linux")]
use anyhow::{Context, ensure};
use anyhow::{Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::{collections::BTreeMap, fs, path::Path};

/// `--device`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum Choice {
    /// A usable GPU, otherwise the CPU.
    #[default]
    Auto,
    Cpu,
    Cuda,
    Rocm,
    Vulkan,
    Metal,
    /// MLX-LM instead of llama.cpp, on Apple Silicon.
    Mlx,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Backend {
    #[default]
    Cpu,
    Cuda,
    Rocm,
    Vulkan,
    Metal,
    Mlx,
}

impl Backend {
    /// What `auto` tries. MLX is another engine with its own model files, so it
    /// is used only when named.
    pub const GPU_ORDER: [Self; 4] = [Self::Metal, Self::Cuda, Self::Rocm, Self::Vulkan];

    pub fn matches_device(self, device: &Device) -> bool {
        match self {
            Self::Cpu | Self::Mlx => false,
            Self::Cuda => device.id.starts_with("CUDA"),
            Self::Rocm => device.id.starts_with("ROCm"),
            Self::Vulkan => device.id.starts_with("Vulkan"),
            Self::Metal => device.id.starts_with("MTL"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Cuda => "cuda",
            Self::Rocm => "rocm",
            Self::Vulkan => "vulkan",
            Self::Metal => "metal",
            Self::Mlx => "mlx",
        }
    }
}

impl std::fmt::Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.pad(self.name())
    }
}

impl Choice {
    /// The backend the user insists on, if any.
    pub fn fixed(self) -> Option<Backend> {
        match self {
            Self::Auto => None,
            Self::Cpu => Some(Backend::Cpu),
            Self::Cuda => Some(Backend::Cuda),
            Self::Rocm => Some(Backend::Rocm),
            Self::Vulkan => Some(Backend::Vulkan),
            Self::Metal => Some(Backend::Metal),
            Self::Mlx => Some(Backend::Mlx),
        }
    }

    pub fn name(self) -> &'static str {
        self.fixed().map_or("auto", Backend::name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Memory {
    Dedicated,
    /// Part of the system RAM.
    Shared,
    Unknown,
}

pub(crate) fn memory_text(total: Option<u64>, free: Option<u64>, kind: Memory) -> String {
    let kind = match kind {
        Memory::Dedicated => "dedicated VRAM",
        Memory::Shared => "memory shared with the system RAM",
        Memory::Unknown => "memory, dedicated or shared is unknown",
    };
    match (total, free) {
        (None, _) if kind.starts_with("memory,") => "VRAM size unavailable".into(),
        (None, _) => format!("{kind}, size unavailable"),
        (Some(total), None) => format!("{} {kind}", cache::mib(total)),
        (Some(total), Some(free)) => {
            format!("{} {kind}, {} free", cache::mib(total), cache::mib(free))
        }
    }
}

/// A GPU as the operating system describes it.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct Adapter {
    pub name: String,
    pub nvidia: bool,
    pub driver_version: Option<String>,
    pub gfx: Option<String>,
    pub total: Option<u64>,
    pub free: Option<u64>,
    pub memory: Memory,
    /// Why this user cannot open it.
    pub blocked: Option<String>,
}

impl Adapter {
    pub fn describe(&self) -> String {
        memory_text(self.total, self.free, self.memory)
    }
}

/// A GPU as the pinned engine lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Device {
    /// The engine's own name for it, such as `Vulkan0`.
    pub id: String,
    pub name: String,
    pub total: u64,
    pub free: u64,
    pub memory: Memory,
}

impl Device {
    pub fn describe(&self) -> String {
        memory_text(Some(self.total), Some(self.free), self.memory)
    }
}

/// What a running engine put on the GPU, from its own log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Offload {
    pub gpu: String,
    pub layers: u32,
    pub total_layers: u32,
    /// Model, context and compute buffers on that GPU.
    pub vram_mib: u64,
}

impl std::fmt::Display for Offload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}, {}/{} layers, {} MiB of its memory",
            self.gpu, self.layers, self.total_layers, self.vram_mib
        )
    }
}

/// Output of `llama-server -lv 5 --list-devices`.
pub(crate) fn parse_devices(text: &str) -> Vec<Device> {
    let mut devices = Vec::new();
    let mut list = false;
    for line in text.lines() {
        if line.trim_end() == "Available devices:" {
            list = true;
        } else if list && let Some(device) = parse_device(line) {
            devices.push(device);
        }
    }
    for device in &mut devices {
        // "ggml_vulkan: 0 = NAME (DRIVER) | uma: 1 | ...", at debug level.
        let Some(index) = device.id.strip_prefix("Vulkan") else {
            device.memory = if Backend::Metal.matches_device(device) {
                Memory::Shared
            } else if Backend::Cuda.matches_device(device) {
                Memory::Dedicated
            } else {
                Memory::Unknown
            };
            continue;
        };
        let start = format!("ggml_vulkan: {index} = ");
        let uma = text
            .lines()
            .filter_map(|line| line.split_once(&start))
            .find_map(|(_, rest)| rest.split_once("| uma: "))
            .map(|(_, rest)| rest.starts_with('1'));
        device.memory = match uma {
            Some(true) => Memory::Shared,
            Some(false) => Memory::Dedicated,
            None => Memory::Unknown,
        };
    }
    devices
}

/// "  Vulkan0: NAME (32624 MiB, 512 MiB free)"
fn parse_device(line: &str) -> Option<Device> {
    let (id, rest) = line.strip_prefix("  ")?.split_once(": ")?;
    let index = id
        .strip_prefix("Vulkan")
        .or_else(|| id.strip_prefix("CUDA"))
        .or_else(|| id.strip_prefix("ROCm"))
        .or_else(|| id.strip_prefix("MTL"))?;
    if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (name, memory) = rest.trim_end().rsplit_once(" (")?;
    let (total, free) = memory.strip_suffix(" MiB free)")?.split_once(" MiB, ")?;
    let bytes = |text: &str| text.parse::<u64>().ok()?.checked_mul(1 << 20);
    Some(Device {
        id: id.into(),
        name: clean(name),
        total: bytes(total)?,
        free: bytes(free)?,
        memory: Memory::Unknown,
    })
}

pub(crate) fn resolve_rocm_memory(text: &str, devices: &mut [Device], adapters: &[Adapter]) {
    for device in devices {
        let Some(index) = device.id.strip_prefix("ROCm") else {
            continue;
        };
        device.memory = Memory::Unknown;
        let prefix = format!("Device {index}: ");
        let gfx = text.lines().find_map(|line| {
            let (_, description) = line.split_once(&prefix)?;
            let (name, _) = description.split_once(" (0x")?;
            let (_, gfx) = name.rsplit_once(", ")?;
            gfx.starts_with("gfx").then_some(gfx)
        });
        if let Some(gfx) = gfx {
            let mut memory = adapters
                .iter()
                .filter(|adapter| adapter.gfx.as_deref() == Some(gfx))
                .map(|adapter| adapter.memory);
            if let Some(first) = memory.next()
                && memory.all(|kind| kind == first)
            {
                device.memory = first;
            }
        }
    }
}

/// Memory of its own first, then the most free memory.
pub(crate) fn best(devices: Vec<Device>) -> Option<Device> {
    devices.into_iter().max_by_key(|device| {
        let rank = match device.memory {
            Memory::Dedicated => 2,
            Memory::Unknown => 1,
            Memory::Shared => 0,
        };
        (rank, device.free, std::cmp::Reverse(device.id.clone()))
    })
}

/// What the log of an engine started with `--device ID -lv 4` says about it.
pub(crate) fn parse_offload(log: &str, device: &Device) -> Option<Offload> {
    let mut found: Option<(u32, u32, f64)> = None;
    for line in log.lines() {
        if let Some(rest) = line.split_once("offloaded ").map(|(_, rest)| rest)
            && let Some(counts) = rest.split_once(" layers to GPU").map(|(n, _)| n)
            && let Some((n, total)) = counts.split_once('/')
            && let (Ok(n), Ok(total)) = (n.parse(), total.parse())
        {
            // The engine may load once to measure; only the last load counts.
            found = Some((n, total, 0.0));
        } else if let Some((_, _, mib)) = &mut found
            && let Some((before, size)) = line.split_once("buffer size =")
            && before.split_whitespace().any(|word| {
                word == device.id.as_str()
                    || (Backend::Metal.matches_device(device)
                        && word.strip_prefix(&device.id) == Some("_Private"))
            })
            && let Some(size) = size.split_whitespace().next()
            && let Ok(size) = size.parse::<f64>()
        {
            *mib += size;
        }
    }
    found.map(|(layers, total_layers, mib)| Offload {
        gpu: device.name.clone(),
        layers,
        total_layers,
        vram_mib: mib.round() as u64,
    })
}

#[derive(Debug)]
pub(crate) struct RocmRuntime {
    pub dir: PathBuf,
    pub version: String,
}

/// Architectures the pinned ROCm engine was built for.
const ROCM_GFX: &[&str] = &[
    "gfx908", "gfx90a", "gfx942", "gfx950", "gfx1010", "gfx1011", "gfx1012", "gfx1030", "gfx1031",
    "gfx1032", "gfx1033", "gfx1034", "gfx1035", "gfx1036", "gfx1100", "gfx1101", "gfx1102",
    "gfx1103", "gfx1150", "gfx1151", "gfx1152", "gfx1200", "gfx1201",
];

/// Whether `need` bytes fit the dedicated memory of one GPU that `backend` can
/// use. Another vendor's card never counts, and neither does the sum of two.
/// `None` if the system does not say enough.
pub(crate) fn vram_fit(backend: Backend, adapters: &[Adapter], need: u64) -> Option<bool> {
    let usable: Vec<_> = adapters
        .iter()
        .filter(|a| a.blocked.is_none())
        .filter(|a| match backend {
            Backend::Cpu | Backend::Metal | Backend::Mlx => false,
            Backend::Cuda => a.nvidia,
            Backend::Rocm => a.gfx.as_deref().is_some_and(|gfx| ROCM_GFX.contains(&gfx)),
            Backend::Vulkan => true,
        })
        .collect();
    let mut dedicated = usable.iter().filter(|a| a.memory == Memory::Dedicated);
    // The engine takes the dedicated GPU with the most free memory (`best`).
    if dedicated.any(|a| a.free.is_some_and(|free| free >= need)) {
        return Some(true);
    }
    // Windows lists only NVIDIA cards here, while Vulkan may find others.
    let incomplete = backend == Backend::Vulkan && !cfg!(target_os = "linux");
    let unsure = incomplete
        || usable.iter().any(|a| {
            a.memory == Memory::Unknown || (a.memory == Memory::Dedicated && a.free.is_none())
        });
    let known = usable.iter().any(|a| a.memory == Memory::Dedicated);
    (known && !unsure).then_some(false)
}

/// Why the system cannot run `backend`, checked without downloading anything.
pub(crate) fn blocked(backend: Backend, adapters: &[Adapter]) -> Result<Option<RocmRuntime>> {
    engine::pin(backend)?;
    match backend {
        Backend::Cpu | Backend::Metal => Ok(None),
        Backend::Mlx => mlx::supported().map(|()| None),
        Backend::Cuda | Backend::Rocm => {
            #[cfg(target_os = "linux")]
            {
                require_glibc(glibc_version())?;
                if backend == Backend::Cuda {
                    cuda_driver(adapters)?;
                    ensure!(
                        can_load(c"libcuda.so.1"),
                        "The NVIDIA driver library libcuda.so.1 could not be loaded. Install or update the NVIDIA driver."
                    );
                    Ok(None)
                } else {
                    rocm_adapter(adapters)?;
                    if let Some(reason) =
                        device_blocked(Path::new("/dev/kfd"), "`render` or `video`")
                    {
                        bail!("{reason}.");
                    }
                    rocm_runtime().map(Some)
                }
            }
            #[cfg(not(target_os = "linux"))]
            bail!("{backend} is available only on Linux.")
        }
        Backend::Vulkan => vulkan_blocked(adapters).map(|()| None),
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn glibc_version() -> &'static str {
    unsafe { std::ffi::CStr::from_ptr(libc::gnu_get_libc_version()) }
        .to_str()
        .unwrap_or("unknown")
}

#[cfg(all(target_os = "linux", not(target_env = "gnu")))]
fn glibc_version() -> &'static str {
    "unavailable (non-glibc target)"
}

#[cfg(target_os = "linux")]
fn version_pair(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

#[cfg(target_os = "linux")]
fn require_glibc(found: &str) -> Result<()> {
    ensure!(
        version_pair(found).is_some_and(|version| version >= (2, 38)),
        "The pinned CUDA and ROCm engines require glibc 2.38 or newer (found {found})."
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn cuda_driver(adapters: &[Adapter]) -> Result<()> {
    let mut nvidia = adapters.iter().filter(|adapter| adapter.nvidia).peekable();
    let Some(first) = nvidia.peek().copied() else {
        bail!("No NVIDIA GPU was found.");
    };
    ensure!(
        nvidia.any(|adapter| {
            adapter
                .driver_version
                .as_deref()
                .and_then(version_pair)
                .is_none_or(|version| version >= (570, 26))
        }),
        "CUDA 12.8 requires NVIDIA driver 570.26 or newer (found {}).",
        first.driver_version.as_deref().unwrap_or_default()
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn rocm_adapter(adapters: &[Adapter]) -> Result<()> {
    let mut kfd = adapters
        .iter()
        .filter_map(|adapter| Some((adapter, adapter.gfx.as_deref()?)));
    let Some(first) = kfd.next() else {
        bail!("No GPU with a KFD topology entry was found.");
    };
    let mut reason = None;
    for (adapter, _) in std::iter::once(first)
        .chain(kfd)
        .filter(|(_, gfx)| ROCM_GFX.contains(gfx))
    {
        match &adapter.blocked {
            None => return Ok(()),
            Some(blocked) => {
                reason.get_or_insert_with(|| format!("{}: {blocked}", adapter.name));
            }
        }
    }
    bail!(
        "{}",
        reason.unwrap_or_else(|| format!(
            "The pinned ROCm engine does not support {} ({}).",
            first.0.name, first.1
        ))
    )
}

#[cfg(target_os = "linux")]
fn can_load(name: &std::ffi::CStr) -> bool {
    let loader = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LAZY) };
    if loader.is_null() {
        return false;
    }
    unsafe { libc::dlclose(loader) };
    true
}

pub(crate) fn rocm_runtime() -> Result<RocmRuntime> {
    #[cfg(target_os = "linux")]
    return rocm_runtime_at(Path::new("/opt/rocm"), 0);
    #[cfg(not(target_os = "linux"))]
    bail!("The ROCm 10.0 runtime is supported only on Linux.")
}

#[cfg(target_os = "linux")]
fn rocm_runtime_at(root: &Path, uid: u32) -> Result<RocmRuntime> {
    let primary = validate_rocm_lib(&root.join("core-10.0/lib"), uid);
    primary.or_else(|first| {
        validate_rocm_lib(&root.join("lib"), uid).with_context(|| {
            format!("The pinned ROCm engine requires the system ROCm 10.0 runtime. {first:#}")
        })
    })
}

#[cfg(target_os = "linux")]
fn validate_rocm_lib(candidate: &Path, uid: u32) -> Result<RocmRuntime> {
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};

    let canonical = |path: &Path| {
        path.canonicalize()
            .with_context(|| format!("Resolving {}", path.display()))
    };
    let trusted = |path: &Path, directory: bool| -> Result<()> {
        let info = fs::metadata(path).with_context(|| format!("Reading {}", path.display()))?;
        ensure!(
            if directory {
                info.is_dir()
            } else {
                info.is_file()
            },
            "{} must be a {}",
            path.display(),
            if directory {
                "directory"
            } else {
                "regular file"
            }
        );
        ensure!(
            info.uid() == uid,
            "{} must be owned by UID {uid}",
            path.display()
        );
        ensure!(
            info.mode() & 0o022 == 0,
            "{} is group- or other-writable",
            path.display()
        );
        Ok(())
    };
    let dir = canonical(candidate)?;
    ensure!(
        !dir.as_os_str()
            .as_bytes()
            .iter()
            .any(|b| matches!(b, b':' | b';')),
        "{} contains an LD_LIBRARY_PATH separator",
        dir.display()
    );
    let parent = dir
        .parent()
        .context("ROCm library directory has no parent")?;
    trusted(&dir, true)?;
    trusted(parent, true)?;
    let version_file = parent.join(".info/version");
    let version = fs::read_to_string(&version_file)
        .with_context(|| format!("Reading {}", version_file.display()))?;
    let version = version.trim();
    ensure!(
        version.starts_with("10.0."),
        "{} must report ROCm 10.0.x (found {version})",
        version_file.display()
    );
    for name in ["libhipblas.so.3", "librocblas.so.5", "libamdhip64.so.7"] {
        trusted(&canonical(&dir.join(name))?, false)?;
    }
    Ok(RocmRuntime {
        dir,
        version: version.to_owned(),
    })
}

#[cfg(target_os = "linux")]
fn vulkan_blocked(adapters: &[Adapter]) -> Result<()> {
    if adapters.is_empty() {
        bail!("No GPU was found.");
    }
    if !adapters.iter().any(|adapter| adapter.blocked.is_none()) {
        bail!(
            "{}: {}",
            adapters[0].name,
            adapters[0].blocked.as_deref().unwrap_or_default()
        );
    }
    if !can_load(c"libvulkan.so.1") {
        bail!(
            "The Vulkan loader libvulkan.so.1 is missing. Install it with `sudo apt install libvulkan1 mesa-vulkan-drivers` or your distribution's packages."
        );
    }
    Ok(())
}

#[cfg(windows)]
fn vulkan_blocked(_: &[Adapter]) -> Result<()> {
    use windows_sys::Win32::{
        Foundation::FreeLibrary,
        System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
    };
    // Probe only the Windows System32 loader, never a DLL from the working
    // directory or the user's PATH. The pinned engine still has to enumerate
    // a Vulkan adapter before a model is downloaded or loaded.
    let name: Vec<u16> = "vulkan-1.dll"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let loader = unsafe {
        LoadLibraryExW(
            name.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if loader.is_null() {
        bail!(
            "The Windows Vulkan loader is unavailable. Install or update your GPU vendor's Vulkan-capable driver."
        );
    }
    unsafe { FreeLibrary(loader) };
    Ok(())
}

#[cfg(not(any(target_os = "linux", windows)))]
fn vulkan_blocked(_: &[Adapter]) -> Result<()> {
    Ok(())
}

pub(crate) fn adapters() -> Vec<Adapter> {
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    let nvidia = nvidia_smi();
    #[cfg(target_os = "linux")]
    {
        let mut list = linux_adapters(
            Path::new("/sys/class/drm"),
            Path::new("/dev/dri"),
            Path::new("/sys/class/kfd/kfd/topology/nodes"),
        );
        if !nvidia.is_empty() {
            // The driver's tool knows the name and the memory.
            list.retain(|adapter| !adapter.nvidia);
        }
        list.extend(nvidia);
        list
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        vec![Adapter {
            name: "Apple Silicon GPU".into(),
            nvidia: false,
            driver_version: None,
            gfx: None,
            total: None,
            free: None,
            memory: Memory::Shared,
            blocked: None,
        }]
    }
    #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
    nvidia
}

/// Asks the NVIDIA driver's own tool, from its fixed location.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn nvidia_smi() -> Vec<Adapter> {
    #[cfg(windows)]
    let paths = [std::env::var_os("SystemRoot")
        .map(|root| std::path::PathBuf::from(root).join(r"System32\nvidia-smi.exe"))
        .unwrap_or_default()];
    #[cfg(not(windows))]
    let paths =
        ["/usr/bin/nvidia-smi", "/usr/lib/wsl/lib/nvidia-smi"].map(std::path::PathBuf::from);
    let Some(path) = paths.iter().find(|path| path.is_file()) else {
        return Vec::new();
    };
    let mut command = std::process::Command::new(path);
    command
        .args([
            "--query-gpu=name,memory.total,memory.free,driver_version",
            "--format=csv,noheader,nounits",
        ])
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    match command.output() {
        Ok(output) if output.status.success() => {
            parse_nvidia_smi(&String::from_utf8_lossy(&output.stdout))
        }
        _ => Vec::new(),
    }
}

#[cfg(any(test, not(all(target_os = "macos", target_arch = "aarch64"))))]
fn parse_nvidia_smi(text: &str) -> Vec<Adapter> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.rsplitn(4, ',').map(str::trim);
            let (version, free, total, name) = (
                fields.next()?,
                fields.next()?,
                fields.next()?,
                fields.next()?,
            );
            // "[N/A]" where the GPU uses the system memory.
            let bytes = |text: &str| text.parse::<u64>().ok()?.checked_mul(1 << 20);
            Some(Adapter {
                name: clean(name),
                nvidia: true,
                driver_version: (!version.is_empty() && version != "[N/A]").then(|| clean(version)),
                gfx: None,
                total: bytes(total),
                free: bytes(free),
                memory: if bytes(total).is_some() {
                    Memory::Dedicated
                } else {
                    Memory::Unknown
                },
                blocked: None,
            })
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn linux_adapters(drm: &Path, dev: &Path, topology: &Path) -> Vec<Adapter> {
    let gfx = kfd_archs(topology);
    let mut nodes: Vec<_> = fs::read_dir(drm)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("renderD"))
        .collect();
    nodes.sort();
    nodes
        .iter()
        .map(|node| {
            let device = drm.join(node).join("device");
            let read = |name: &str| fs::read_to_string(device.join(name)).ok();
            let hex = |name: &str| {
                Some(read(name)?.trim().strip_prefix("0x")?.to_owned()).filter(|id| id.len() == 4)
            };
            // ARM SoC GPUs are often platform devices without PCI vendor/device
            // attributes. The usable DRM node is sufficient for the preflight;
            // llama.cpp still verifies that it can enumerate a Vulkan device.
            let vendor = hex("vendor").unwrap_or_default();
            let model = hex("device").unwrap_or_default();
            let number = |name: &str| read(name)?.trim().parse::<u64>().ok();
            let total = number("mem_info_vram_total");
            let used = number("mem_info_vram_used");
            let memory = match vendor.as_str() {
                // amdgpu names the maker of the memory chips only if the card
                // has some.
                "1002" if read("mem_info_vram_vendor").is_some() => Memory::Dedicated,
                "1002" if total.is_some() => Memory::Shared,
                // Intel's integrated GPU always sits at 00:02.0.
                "8086"
                    if read("uevent").is_some_and(|s| s.contains("PCI_SLOT_NAME=0000:00:02.0")) =>
                {
                    Memory::Shared
                }
                _ => Memory::Unknown,
            };
            let blocked = device_blocked(&dev.join(node), "`render`");
            let name = if vendor.is_empty() || model.is_empty() {
                format!("GPU ({node})")
            } else {
                pci_name(&vendor, &model).unwrap_or_else(|| format!("GPU {vendor}:{model}"))
            };
            Adapter {
                name,
                nvidia: vendor == "10de",
                driver_version: None,
                gfx: node
                    .strip_prefix("renderD")
                    .and_then(|minor| minor.parse::<u32>().ok())
                    .and_then(|minor| gfx.get(&minor).cloned()),
                // The carve-out of an integrated GPU says little about what it
                // can use.
                total: total.filter(|_| memory != Memory::Shared),
                free: total
                    .zip(used)
                    .filter(|_| memory != Memory::Shared)
                    .map(|(total, used)| total.saturating_sub(used)),
                memory,
                blocked,
            }
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn device_blocked(path: &Path, group: &str) -> Option<String> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .err()
        .map(|error| match error.kind() {
            std::io::ErrorKind::PermissionDenied => format!(
                "this user may not open {}. Join the group that owns it (usually {group}) and sign in again",
                path.display()
            ),
            _ => format!("{} cannot be opened ({error})", path.display()),
        })
}

#[cfg(target_os = "linux")]
fn gfx_name(version: u32) -> String {
    format!(
        "gfx{}{:x}{:x}",
        version / 10_000,
        version / 100 % 100,
        version % 100
    )
}

#[cfg(target_os = "linux")]
fn kfd_archs(topology: &Path) -> BTreeMap<u32, String> {
    fs::read_dir(topology)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|node| {
            let properties = fs::read_to_string(node.path().join("properties")).ok()?;
            let property = |name: &str| {
                properties.lines().find_map(|line| {
                    line.strip_prefix(name)?
                        .strip_prefix(' ')?
                        .trim()
                        .parse::<u32>()
                        .ok()
                })
            };
            let version = property("gfx_target_version")?;
            (version != 0).then_some((property("drm_render_minor")?, gfx_name(version)))
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn pci_name(vendor: &str, model: &str) -> Option<String> {
    ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids"]
        .iter()
        .find_map(|path| fs::read(path).ok())
        .and_then(|bytes| parse_pci_ids(&String::from_utf8_lossy(&bytes), vendor, model))
}

#[cfg(target_os = "linux")]
fn parse_pci_ids(text: &str, vendor: &str, model: &str) -> Option<String> {
    let mut lines = text.lines().skip_while(|line| {
        !line
            .strip_prefix(vendor)
            .is_some_and(|s| s.starts_with("  "))
    });
    let maker = lines.next()?.get(6..)?;
    let maker = match vendor {
        "1002" => "AMD",
        "10de" => "NVIDIA",
        "8086" => "Intel",
        _ => maker,
    };
    let name = lines
        .take_while(|line| line.starts_with(['\t', '#']))
        .find_map(|line| {
            line.strip_prefix('\t')?
                .strip_prefix(model)?
                .strip_prefix("  ")
        })?;
    Some(clean(&format!("{maker} {name}")))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // Formats as printed by the pinned llama.cpp commit (common/arg.cpp,
    // ggml-vulkan.cpp, llama-model.cpp); the values are made up.
    pub const LIST: &str = "\
0.00.100.000 D ggml_vulkan: Found 3 Vulkan devices:
0.00.100.001 D ggml_vulkan: 0 = Example iGPU (RADV TEST) (radv) | uma: 1 | rebar: 0 | fp16: 1
0.00.100.002 D ggml_vulkan: 1 = Example Card (RADV TEST) (radv) | uma: 0 | rebar: 0 | fp16: 1
0.00.100.003 D ggml_vulkan: 2 = Example Card (RADV TEST) (radv) | uma: 0 | rebar: 0 | fp16: 1
Available devices:
  Vulkan0: Example iGPU (RADV TEST) (64000 MiB, 60000 MiB free)
  Vulkan1: Example Card (RADV TEST) (32624 MiB, 600 MiB free)
  Vulkan2: Example Card (RADV TEST) (32624 MiB, 30000 MiB free)
";

    #[test]
    fn reads_the_engine_device_list_and_prefers_free_dedicated_memory() {
        let devices = parse_devices(LIST);
        assert_eq!(devices.len(), 3);
        assert_eq!(devices[0].memory, Memory::Shared);
        assert_eq!(devices[1].name, "Example Card (RADV TEST)");
        assert_eq!(devices[1].free, 600 << 20);
        assert_eq!(best(devices).unwrap().id, "Vulkan2");
        assert!(parse_devices("Available devices:\n  (none)\n").is_empty());
        // Without the debug line the kind of memory is not guessed.
        let device = parse_devices("Available devices:\n  Vulkan0: X (10 MiB, 5 MiB free)\n");
        assert_eq!(device[0].memory, Memory::Unknown);
        assert!(device[0].describe().contains("unknown"));
        assert!(parse_devices("Available devices:\n  RPC0: X (10 MiB, 5 MiB free)\n").is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_drm_accepts_platform_gpus_without_pci_identifiers() {
        let root = cache::test_dir();
        let drm = root.0.join("drm");
        let dev = root.0.join("dev");
        let node = "renderD128";
        fs::create_dir_all(drm.join(node).join("device")).unwrap();
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join(node), []).unwrap();
        let devices = linux_adapters(&drm, &dev, &root.0.join("nodes"));
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, "GPU (renderD128)");
        assert!(devices[0].blocked.is_none());
        assert_eq!(devices[0].memory, Memory::Unknown);
    }

    #[test]
    fn vram_of_another_gpu_never_counts_for_the_selected_backend() {
        let gpu = |nvidia, gfx: Option<&str>, memory, free: Option<u64>| Adapter {
            name: "Example".into(),
            nvidia,
            driver_version: None,
            gfx: gfx.map(Into::into),
            total: free,
            free,
            memory,
            blocked: None,
        };
        let nvidia = gpu(true, None, Memory::Dedicated, Some(100));
        let amd = gpu(false, Some("gfx1201"), Memory::Dedicated, Some(10));
        let mixed = [nvidia.clone(), amd.clone()];
        assert_eq!(vram_fit(Backend::Cuda, &mixed, 50), Some(true));
        assert_eq!(vram_fit(Backend::Rocm, &mixed, 50), Some(false));
        assert_eq!(vram_fit(Backend::Vulkan, &mixed, 50), Some(true));
        assert_eq!(vram_fit(Backend::Cpu, &mixed, 5), None);
        assert_eq!(vram_fit(Backend::Metal, &mixed, 5), None);
        assert_eq!(vram_fit(Backend::Cuda, std::slice::from_ref(&amd), 5), None);
        // Not the sum of two cards.
        let two = [nvidia.clone(), nvidia.clone()];
        assert_eq!(vram_fit(Backend::Cuda, &two, 150), Some(false));
        // An unsupported or closed card is not a candidate.
        let old = gpu(false, Some("gfx906"), Memory::Dedicated, Some(100));
        assert_eq!(vram_fit(Backend::Rocm, &[old], 5), None);
        let mut closed = nvidia.clone();
        closed.blocked = Some("closed".into());
        assert_eq!(vram_fit(Backend::Cuda, &[closed], 5), None);
        // Unknown and shared memory are not turned into a verdict.
        let unknown = gpu(true, None, Memory::Unknown, None);
        assert_eq!(vram_fit(Backend::Cuda, &[unknown], 5), None);
        let no_free = gpu(true, None, Memory::Dedicated, None);
        assert_eq!(vram_fit(Backend::Cuda, &[no_free], 5), None);
        let shared = gpu(false, Some("gfx1036"), Memory::Shared, None);
        assert_eq!(vram_fit(Backend::Rocm, &[shared], 5), None);
    }

    #[test]
    fn metal_devices_report_shared_memory_and_private_buffers() {
        let mut devices = parse_devices(
            "Available devices:\n  MTL0: Apple M4 (16384 MiB, 8192 MiB free)\n  Vulkan0: Other (32768 MiB, 32768 MiB free)\n",
        );
        devices.retain(|device| Backend::Metal.matches_device(device));
        assert_eq!(devices.len(), 1);
        let device = &devices[0];
        assert_eq!(device.id, "MTL0");
        assert_eq!(device.memory, Memory::Shared);
        assert!(device.describe().contains("shared with the system RAM"));
        let result = parse_offload(
            "load_tensors: offloaded 35/37 layers to GPU\nload_tensors: MTL0 model buffer size = 1600.00 MiB\nllama_kv_cache: MTL0_Private KV buffer size = 180.00 MiB\nload_tensors: CPU_Mapped model buffer size = 100.00 MiB\n",
            device,
        ).unwrap();
        assert_eq!(
            (result.layers, result.total_layers, result.vram_mib),
            (35, 37, 1780)
        );
    }

    #[test]
    fn counts_layers_and_memory_of_the_last_load_on_the_chosen_gpu() {
        let device = best(parse_devices(LIST)).unwrap();
        let log = "\
load_tensors: offloaded 37/37 layers to GPU
load_tensors:      Vulkan2 model buffer size =  9999.00 MiB
load_tensors: offloaded 20/37 layers to GPU
load_tensors:   CPU_Mapped model buffer size =   500.00 MiB
load_tensors:      Vulkan2 model buffer size =  1200.50 MiB
llama_kv_cache:    Vulkan2 KV buffer size =   300.25 MiB
sched_reserve:     Vulkan2 compute buffer size =   100.25 MiB
";
        let offload = parse_offload(log, &device).unwrap();
        assert_eq!((offload.layers, offload.total_layers), (20, 37));
        assert_eq!(offload.vram_mib, 1601);
        assert_eq!(parse_offload("nothing here", &device), None);
    }

    #[test]
    fn reads_nvidia_smi_and_marks_missing_memory() {
        let list = parse_nvidia_smi(
            "Example RTX, 24564, 20000, 570.26\nExample SoC, [N/A], [N/A], [N/A]\n",
        );
        assert_eq!(list[0].total, Some(24564 << 20));
        assert_eq!(list[0].memory, Memory::Dedicated);
        assert_eq!(list[1].describe(), "VRAM size unavailable");
        assert_eq!(list[0].driver_version.as_deref(), Some("570.26"));
        assert_eq!(list[1].driver_version, None);
        #[cfg(target_os = "linux")]
        {
            for (driver, works) in [
                ("569.99", false),
                ("570.25", false),
                ("570.26", true),
                ("580.1", true),
                ("[N/A]", true),
            ] {
                let list = parse_nvidia_smi(&format!("RTX, 24564, 20000, {driver}"));
                let result = cuda_driver(&list);
                assert_eq!(result.is_ok(), works, "{driver}");
                if let Err(error) = result {
                    let error = error.to_string();
                    assert!(
                        error.contains("570.26") && error.contains(driver),
                        "{error}"
                    );
                }
            }
            assert!(
                cuda_driver(&[])
                    .unwrap_err()
                    .to_string()
                    .contains("No NVIDIA GPU")
            );
            assert!(require_glibc("2.38").is_ok());
            assert!(
                require_glibc("2.37")
                    .unwrap_err()
                    .to_string()
                    .contains("2.38 or newer (found 2.37)")
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn describes_linux_gpus_and_why_they_are_closed() {
        let root = cache::test_dir();
        let (drm, dev) = (root.0.join("drm"), root.0.join("dev"));
        fs::create_dir(&dev).unwrap();
        let topology = root.0.join("nodes");
        for (index, minor, version) in [(0, 0, 0), (1, 129, 100306), (2, 128, 120001)] {
            let node = topology.join(index.to_string());
            fs::create_dir_all(&node).unwrap();
            fs::write(
                node.join("properties"),
                format!("gfx_target_version {version}\ndrm_render_minor {minor}\n"),
            )
            .unwrap();
        }
        assert_eq!(gfx_name(90010), "gfx90a");
        assert!(!kfd_archs(&topology).contains_key(&0));
        for (node, vram_vendor) in [("renderD128", true), ("renderD129", false)] {
            let device = drm.join(node).join("device");
            fs::create_dir_all(&device).unwrap();
            fs::write(device.join("vendor"), "0x1002\n").unwrap();
            fs::write(device.join("device"), "0xfffe\n").unwrap();
            fs::write(device.join("mem_info_vram_total"), "1000\n").unwrap();
            fs::write(device.join("mem_info_vram_used"), "400\n").unwrap();
            if vram_vendor {
                fs::write(device.join("mem_info_vram_vendor"), "test\n").unwrap();
            }
        }
        let list = linux_adapters(&drm, &dev, &topology);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].gfx.as_deref(), Some("gfx1201"));
        assert_eq!(list[1].gfx.as_deref(), Some("gfx1036"));
        assert!(
            rocm_adapter(&[])
                .unwrap_err()
                .to_string()
                .contains("KFD topology")
        );
        assert!(
            rocm_adapter(&list)
                .unwrap_err()
                .to_string()
                .contains("renderD128")
        );
        let mut unsupported = list[0].clone();
        unsupported.gfx = Some("gfx906".into());
        assert!(
            rocm_adapter(&[unsupported])
                .unwrap_err()
                .to_string()
                .contains("gfx906")
        );
        fs::write(dev.join("renderD128"), []).unwrap();
        assert!(rocm_adapter(&linux_adapters(&drm, &dev, &topology)).is_ok());
        assert!(
            device_blocked(&root.0.join("kfd"), "render")
                .unwrap()
                .contains("kfd")
        );

        let text = "\
0.00.100.001 I   Device 0: Example APU, gfx1036 (0x1036), VMM: no, Wave Size: 32, VRAM: 64000 MiB
0.00.100.002 I   Device 1: Example Card, gfx1201 (0x1201), VMM: no, Wave Size: 32, VRAM: 32624 MiB
Available devices:
  ROCm0: Example APU (64000 MiB, 60000 MiB free)
  ROCm1: Example Card (32624 MiB, 30000 MiB free)
";
        let mut devices = parse_devices(text);
        assert_eq!(devices.len(), 2);
        assert!(
            devices
                .iter()
                .all(|device| device.memory == Memory::Unknown)
        );
        resolve_rocm_memory(text, &mut devices, &list);
        assert_eq!(devices[0].memory, Memory::Shared);
        assert_eq!(devices[1].memory, Memory::Dedicated);
        let card = best(devices).unwrap();
        assert_eq!(card.id, "ROCm1");
        let offload = parse_offload(
            "offloaded 20/37 layers to GPU\nROCm1 model buffer size = 200 MiB\nROCm0 model buffer size = 400 MiB",
            &card,
        ).unwrap();
        assert_eq!(
            (offload.layers, offload.total_layers, offload.vram_mib),
            (20, 37, 200)
        );
        let mut ambiguous = list.clone();
        ambiguous[1].gfx.clone_from(&list[0].gfx);
        let mut devices = parse_devices(text);
        resolve_rocm_memory(text, &mut devices, &ambiguous);
        assert!(
            devices
                .iter()
                .all(|device| device.memory == Memory::Unknown)
        );

        assert_eq!((list[0].total, list[0].free), (Some(1000), Some(600)));
        assert_eq!(list[0].memory, Memory::Dedicated);
        assert_eq!((list[1].total, list[1].memory), (None, Memory::Shared));
        let reason = blocked(Backend::Vulkan, &list).unwrap_err().to_string();
        assert!(reason.contains("renderD128"), "{reason}");
        assert!(blocked(Backend::Vulkan, &[]).is_err());
        assert_eq!(
            parse_pci_ids(
                "1001  A\n\tfffe  no\n1002  B\n# c\n\tfffe  Card [X]\n",
                "1002",
                "fffe"
            )
            .as_deref(),
            Some("AMD Card [X]")
        );
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn checks_canonical_rocm_runtime_and_reports_installation_problems() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        let root = cache::test_dir();
        let prefix = root.0.join("other/rocm-10.0");
        let lib = prefix.join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::create_dir(prefix.join(".info")).unwrap();
        for path in [&prefix, &lib] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        symlink(&lib, root.0.join("lib")).unwrap();
        let version = prefix.join(".info/version");
        let uid = fs::metadata(&prefix).unwrap().uid();
        for name in ["libhipblas.so.3", "librocblas.so.5", "libamdhip64.so.7"] {
            let file = lib.join(name);
            fs::write(&file, []).unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let runtime = || rocm_runtime_at(&root.0, uid);
        let error = || format!("{:#}", runtime().err().unwrap());
        fs::write(&version, "10.1.0\n").unwrap();
        let wrong_version = error();
        assert!(wrong_version.contains("found 10.1.0"), "{wrong_version}");
        fs::write(&version, "10.0.0\n").unwrap();
        fs::set_permissions(&lib, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(error().contains("group- or other-writable"));
        fs::set_permissions(&lib, fs::Permissions::from_mode(0o755)).unwrap();
        let path = lib.join("libhipblas.so.3");
        fs::rename(&path, lib.join("libhipblas.so.3.0")).unwrap();
        assert!(error().contains("libhipblas.so.3"));
        symlink("libhipblas.so.3.0", &path).unwrap();
        let found = runtime().unwrap();
        assert_eq!(found.dir, lib.canonicalize().unwrap());
        assert_eq!(found.version, "10.0.0");
        fs::set_permissions(
            lib.join("libhipblas.so.3.0"),
            fs::Permissions::from_mode(0o666),
        )
        .unwrap();
        assert!(error().contains("libhipblas.so.3.0 is group- or other-writable"));
    }
}
