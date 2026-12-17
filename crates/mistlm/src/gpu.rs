//! Which GPU can run the engine, and why not.
//!
//! Two steps, so that nothing is downloaded for a GPU that cannot work: first
//! what the system says (`adapters`, `blocked`), then what the pinned engine
//! itself finds (`engine::devices`).
use crate::{cache, clean};
use anyhow::{Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::{fs, path::Path};

/// `--device`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum Choice {
    /// A usable GPU, otherwise the CPU.
    #[default]
    Auto,
    Cpu,
    Cuda,
    Vulkan,
    Metal,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Backend {
    #[default]
    Cpu,
    Cuda,
    Vulkan,
    Metal,
}

impl Backend {
    pub const GPU_ORDER: [Self; 3] = [Self::Metal, Self::Cuda, Self::Vulkan];

    pub fn matches_device(self, device: &Device) -> bool {
        match self {
            Self::Cpu => false,
            Self::Cuda => device.id.starts_with("CUDA"),
            Self::Vulkan => device.id.starts_with("Vulkan"),
            Self::Metal => device.id.starts_with("MTL"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Cuda => "cuda",
            Self::Vulkan => "vulkan",
            Self::Metal => "metal",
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
            Self::Vulkan => Some(Backend::Vulkan),
            Self::Metal => Some(Backend::Metal),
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
            } else {
                Memory::Dedicated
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

/// Why the system cannot run `backend`, checked without downloading anything.
pub(crate) fn blocked(backend: Backend, adapters: &[Adapter]) -> Result<()> {
    match backend {
        Backend::Cpu => Ok(()),
        Backend::Cuda if !adapters.iter().any(|adapter| adapter.nvidia) => {
            bail!("No NVIDIA GPU with a working driver was found.")
        }
        Backend::Cuda => Ok(()),
        Backend::Vulkan => vulkan_blocked(adapters),
        Backend::Metal if cfg!(all(target_os = "macos", target_arch = "aarch64")) => Ok(()),
        Backend::Metal => {
            bail!("Metal is available only on Apple Silicon macOS with this engine build.")
        }
    }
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
    let loader = unsafe { libc::dlopen(c"libvulkan.so.1".as_ptr(), libc::RTLD_LAZY) };
    if loader.is_null() {
        bail!(
            "The Vulkan loader libvulkan.so.1 is missing. Install it with `sudo apt install libvulkan1 mesa-vulkan-drivers` or your distribution's packages."
        );
    }
    unsafe { libc::dlclose(loader) };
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
        let mut list = linux_adapters(Path::new("/sys/class/drm"), Path::new("/dev/dri"));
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
            "--query-gpu=name,memory.total,memory.free",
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
            let mut fields = line.rsplitn(3, ',').map(str::trim);
            let (free, total, name) = (fields.next()?, fields.next()?, fields.next()?);
            // "[N/A]" where the GPU uses the system memory.
            let bytes = |text: &str| text.parse::<u64>().ok()?.checked_mul(1 << 20);
            Some(Adapter {
                name: clean(name),
                nvidia: true,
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
fn linux_adapters(drm: &Path, dev: &Path) -> Vec<Adapter> {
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
                "8086" if read("uevent").is_some_and(|s| s.contains("PCI_SLOT_NAME=0000:00:02.0")) => Memory::Shared,
                _ => Memory::Unknown,
            };
            let path = dev.join(node);
            let blocked = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .err()
                .map(|error| match error.kind() {
                    std::io::ErrorKind::PermissionDenied => format!(
                        "this user may not open {}. Join the group that owns it (usually `render`) and sign in again",
                        path.display()
                    ),
                    _ => format!("{} cannot be opened ({error})", path.display()),
                });
            let name = if vendor.is_empty() || model.is_empty() {
                format!("GPU ({node})")
            } else {
                pci_name(&vendor, &model).unwrap_or_else(|| format!("GPU {vendor}:{model}"))
            };
            Adapter {
                name,
                nvidia: vendor == "10de",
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
        let devices = linux_adapters(&drm, &dev);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, "GPU (renderD128)");
        assert!(devices[0].blocked.is_none());
        assert_eq!(devices[0].memory, Memory::Unknown);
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
        let list = parse_nvidia_smi("Example RTX, 24564, 20000\nExample SoC, [N/A], [N/A]\n");
        assert_eq!(list[0].total, Some(24564 << 20));
        assert_eq!(list[0].memory, Memory::Dedicated);
        assert_eq!(list[1].describe(), "VRAM size unavailable");
        assert!(blocked(Backend::Cuda, &list).is_ok());
        assert!(blocked(Backend::Cuda, &[]).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn describes_linux_gpus_and_why_they_are_closed() {
        let root = cache::test_dir();
        let (drm, dev) = (root.0.join("drm"), root.0.join("dev"));
        fs::create_dir(&dev).unwrap();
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
        let list = linux_adapters(&drm, &dev);
        assert_eq!(list.len(), 2);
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
}
