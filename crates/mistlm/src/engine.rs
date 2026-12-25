use crate::{
    Endpoint, EngineArgs,
    cache::{self, Cache, Scratch},
    clean,
    download::{Artifact, Downloader},
    gpu::{self, Adapter, Backend, Device, Offload},
    mlx,
    session::Record,
};
use anyhow::{Context, Result, bail, ensure};
use flate2::read::GzDecoder;
use reqwest::Client;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

pub(crate) const BUILD: &str = "b13358";
pub(crate) const COMMIT: &str = "08c00f2becc85024ef5cb4d705e402bf9a65b0a0";
pub(crate) const LICENSE: &str = "MIT";
pub(crate) const STARTUP_TIMEOUT: Duration = Duration::from_secs(300);
/// How often a start looks again whether the engine is ready. Starting takes
/// about half a second, so 250 ms steps added up to that much waiting; a
/// check costs one log read, or one local request once the port is known.
pub(crate) const READY_POLL: Duration = Duration::from_millis(20);
const MAX_UNPACKED: u64 = 200_000_000;
const SERVER: &str = if cfg!(windows) {
    "llama-server.exe"
} else {
    "llama-server"
};

#[derive(Serialize)]
pub(crate) struct Pin {
    pub platform: &'static str,
    pub backend: Backend,
    pub asset: &'static str,
    pub size: u64,
    pub sha256: &'static str,
    pub runtime: Option<Archive>,
    pub tree_sha256: &'static str,
    #[serde(skip)]
    max_unpacked: u64,
}

#[derive(Clone, Copy, Serialize)]
pub(crate) struct Archive {
    pub asset: &'static str,
    pub size: u64,
    pub sha256: &'static str,
}

const PINS: &[Pin] = &[
    Pin {
        platform: "linux-x86_64",
        backend: Backend::Cpu,
        asset: "llama-b13358-bin-ubuntu-x64.tar.gz",
        size: 24399188,
        sha256: "ac97406113e0873a4d74eca2281ec3915c3055c3de03502e292db72653173821",
        runtime: None,
        max_unpacked: MAX_UNPACKED,
        tree_sha256: "65ade797a99a1c83aca85b42c98369fbd94a69a226cc8060a9d0f59f800f6c1b",
    },
    Pin {
        platform: "linux-aarch64",
        backend: Backend::Cpu,
        asset: "llama-b13358-bin-ubuntu-arm64.tar.gz",
        size: 19857761,
        sha256: "0d8dc46615d34b7fbe45f9f7a328adcfc2d57d9aae74efd835b87e15520235e5",
        runtime: None,
        max_unpacked: MAX_UNPACKED,
        tree_sha256: "06d30f1662f67e27af6f8291578b4f08c48e60b131a7a3b28fe34ded6fd6fb8e",
    },
    Pin {
        platform: "macos-aarch64",
        backend: Backend::Cpu,
        asset: "llama-b13358-bin-macos-arm64.tar.gz",
        size: 17622588,
        sha256: "284cb96e84cfe0102c3d47f0f28fca7098fb5c35aa320a63e8f349e44d2a332f",
        runtime: None,
        max_unpacked: MAX_UNPACKED,
        tree_sha256: "5e6f7871c632abd12269d2b96552eeb42f11b0c9c0fbe6a3be5d55241be55827",
    },
    Pin {
        platform: "windows-x86_64",
        backend: Backend::Cpu,
        asset: "llama-b13358-bin-win-cpu-x64.zip",
        size: 27351433,
        sha256: "ac4bc027dd63c53e43baf0f9eedaeeedafc0e4abe71e482c0443bbc22fc500c6",
        runtime: None,
        max_unpacked: MAX_UNPACKED,
        tree_sha256: "ec371b9ae67b624de5bcc095b9b1e76c2ddc87c4c0cffe17434d842e02482a66",
    },
    Pin {
        platform: "windows-aarch64",
        backend: Backend::Cpu,
        asset: "llama-b13358-bin-win-cpu-arm64.zip",
        size: 15281225,
        sha256: "2ae89b88ed8dc5b41885d27dcbc32ee8b208f777073fa7f6022b0dadc4403088",
        runtime: None,
        max_unpacked: MAX_UNPACKED,
        tree_sha256: "dda21415fdfe9372dcc83de104e4c36526ff083ad3f2008a58274c0a7c300f12",
    },
    // This release's Apple Silicon binary embeds the Metal shaders; CPU and
    // Metal intentionally share the already-verified archive and install.
    Pin {
        platform: "macos-aarch64",
        backend: Backend::Metal,
        asset: "llama-b13358-bin-macos-arm64.tar.gz",
        size: 17622588,
        sha256: "284cb96e84cfe0102c3d47f0f28fca7098fb5c35aa320a63e8f349e44d2a332f",
        runtime: None,
        max_unpacked: MAX_UNPACKED,
        tree_sha256: "5e6f7871c632abd12269d2b96552eeb42f11b0c9c0fbe6a3be5d55241be55827",
    },
    Pin {
        platform: "linux-x86_64",
        backend: Backend::Vulkan,
        asset: "llama-b13358-bin-ubuntu-vulkan-x64.tar.gz",
        size: 28896804,
        sha256: "67ef18de98c8beb24753faa7fb3c1fc85b5023fff1d624ed745f7135c2855560",
        runtime: None,
        max_unpacked: MAX_UNPACKED,
        tree_sha256: "1dcdd2e395421ccf0a994a38b3fb04c8687580a0e4ee79733b6fafbb26b4c751",
    },
    Pin {
        platform: "linux-aarch64",
        backend: Backend::Vulkan,
        asset: "llama-b13358-bin-ubuntu-vulkan-arm64.tar.gz",
        size: 24344121,
        sha256: "5a50922249ba9a91e8e3a655391dc9d500c0a0e64a7bd9ba4954d209138afcdc",
        runtime: None,
        max_unpacked: MAX_UNPACKED,
        tree_sha256: "1dec6eead1456feedacd4b9557858e05c920e7274117442136d9b755d13d556f",
    },
    Pin {
        platform: "windows-x86_64",
        backend: Backend::Vulkan,
        asset: "llama-b13358-bin-win-vulkan-x64.zip",
        size: 30596960,
        sha256: "08af870f7cb0737cbf145788b9729a9685e4712ef1579928b710ee9ca75af2b8",
        runtime: None,
        max_unpacked: MAX_UNPACKED,
        tree_sha256: "708317bb55b97c2599ac3f3f5dd9e52ec5b52a3e176caa4c7b59084a318e306c",
    },
    Pin {
        platform: "linux-x86_64",
        backend: Backend::Cuda,
        asset: "llama-b13358-bin-ubuntu-cuda-12.8-x64.tar.gz",
        size: 241849970,
        sha256: "e684e5ddc310cb7da81bc4bd68cd322a4cd6c128274c7abeb0bb7dc74f087ab6",
        runtime: Some(Archive {
            asset: "cudart-llama-b13358-bin-ubuntu-cuda-12.8-x64.tar.gz",
            size: 594379728,
            sha256: "4d64ba9de248e59c191d42167a5caafcb3b5d1c0f4c771f653781f735990e9df",
        }),
        tree_sha256: "35f5a4165cc6755e2033c111fe2a21b9fdf9ccbc272c46eb2825be80bb227523",
        max_unpacked: 1_200_000_000,
    },
    Pin {
        platform: "linux-x86_64",
        backend: Backend::Rocm,
        asset: "llama-b13358-bin-ubuntu-rocm-10.0-x64.tar.gz",
        size: 446367653,
        sha256: "187bcb549fd885d7b302e52c1a9173f446416f601b84c8d4f5673504001673c4",
        runtime: None,
        tree_sha256: "8830fe578bb6df4db1695145cee2f58f4862d34db34481e8ec7741567c3c2a7e",
        max_unpacked: 2_300_000_000,
    },
    // CPython; the wheels of MLX-LM are in mlx.rs.
    Pin {
        platform: "macos-aarch64",
        backend: Backend::Mlx,
        asset: "cpython-3.13.18+20261215-aarch64-apple-darwin-install_only_stripped.tar.gz",
        size: 22986874,
        sha256: "d48c41b0e03bb060c3a87e18b00e4b1947671fb0286fa6c9066e1637f40c82c8",
        runtime: None,
        tree_sha256: "776a6182800814a6882cdb3431b28d4c8a9cefa6cfe0f3dfdf758724fe4396a8",
        max_unpacked: 450_000_000,
    },
];

pub(crate) fn pin(backend: Backend) -> Result<&'static Pin> {
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let mut pins = PINS
        .iter()
        .filter(|pin| pin.platform == platform)
        .peekable();
    ensure!(
        pins.peek().is_some(),
        "There is no pinned engine for this platform ({platform}). See mistl releases for supported platforms."
    );
    pins.find(|pin| pin.backend == backend).with_context(|| {
        format!("This mistl version has no pinned {backend} engine for {platform}.")
    })
}

impl Archive {
    fn artifact(self, url: &str) -> Artifact<'_> {
        Artifact {
            name: self.asset,
            url,
            size: self.size,
            sha256: self.sha256,
        }
    }
}

impl Pin {
    fn archives(&self) -> impl Iterator<Item = Archive> {
        std::iter::once(Archive {
            asset: self.asset,
            size: self.size,
            sha256: self.sha256,
        })
        .chain(self.runtime)
        .chain(self.is_mlx().then(mlx::wheels).into_iter().flatten())
    }

    fn is_mlx(&self) -> bool {
        self.backend == Backend::Mlx
    }

    /// Name and version of the engine.
    pub fn product(&self) -> String {
        if self.is_mlx() {
            format!("MLX-LM {}", mlx::VERSION)
        } else {
            format!("llama.cpp {BUILD}")
        }
    }

    fn url(&self, asset: &str, downloads: &Downloader) -> String {
        if self.is_mlx() {
            mlx::url(asset)
        } else {
            format!("{}/{BUILD}/{asset}", downloads.network.engine_base)
        }
    }

    pub fn download_size(&self) -> u64 {
        self.archives().map(|archive| archive.size).sum()
    }

    pub fn install_space_estimate(&self) -> u64 {
        self.download_size().saturating_add(self.max_unpacked)
    }

    pub fn requires_explicit_install(&self) -> bool {
        matches!(self.backend, Backend::Cuda | Backend::Rocm | Backend::Mlx)
    }

    pub fn auto_allowed(&self, cache: &Cache, offline: bool) -> bool {
        self.installed(cache) || !(offline || self.requires_explicit_install())
    }

    pub fn download_note(&self, offline: bool) -> String {
        let online = if offline { " online" } else { "" };
        format!(
            "`--device {}`{online} would download {} and use it if the engine finds the GPU.",
            self.backend,
            cache::mib(self.download_size())
        )
    }

    pub fn dir(&self, cache: &Cache) -> PathBuf {
        if self.is_mlx() {
            return cache.engines.join(mlx::DIR);
        }
        let cpu = format!("{BUILD}-{}", self.platform);
        cache.engines.join(match self.backend {
            Backend::Cpu | Backend::Metal => cpu,
            gpu => format!("{cpu}-{gpu}"),
        })
    }

    pub fn installed(&self, cache: &Cache) -> bool {
        cache::metadata(&self.dir(cache)).is_ok_and(|info| info.is_some())
    }

    pub fn verify(&self, cache: &Cache) -> Result<()> {
        let dir = self.dir(cache);
        if self.is_mlx() {
            return mlx::verify_tree(&dir, self.tree_sha256, self.max_unpacked);
        }
        verify_tree(&dir, self.tree_sha256, self.max_unpacked)?;
        let server = cache::regular(&dir.join(SERVER))?.context("llama-server is missing")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                server.permissions().mode() & 0o100 != 0,
                "llama-server is not executable"
            );
        }
        #[cfg(not(unix))]
        let _ = server;
        Ok(())
    }

    pub async fn ensure(
        &self,
        cache: &Cache,
        downloads: &Downloader,
        alias: &str,
    ) -> Result<PathBuf> {
        let dir = self.dir(cache);
        if let Err(error) = self.verify(cache) {
            if downloads.offline {
                bail!(
                    "The pinned {} engine for {} is missing or failed verification ({error:#}). Run `mistl lm pull {alias} --device {}` online.",
                    self.product(),
                    self.backend,
                    self.backend
                );
            }
            if self.requires_explicit_install() {
                gpu::blocked(self.backend, &gpu::adapters())?;
            }
            // Left by a killed install; the caller holds the cache lock.
            for entry in fs::read_dir(&cache.engines)? {
                let entry = entry?;
                if entry.file_name().to_string_lossy().starts_with(".tmp-") {
                    cache::remove(&entry.path())?;
                }
            }
            let scratch = Scratch::new(&cache.engines)?;
            let extracted = scratch.0.join("tree");
            cache::make_dir(&extracted, false)?;
            if self.requires_explicit_install() {
                let mut required = self.max_unpacked;
                for archive in self.archives() {
                    required += archive.artifact("").remaining(cache)?;
                }
                let free = cache::free_space(&cache.engines)?;
                ensure!(
                    free >= required,
                    "Installing the {} engine needs {} of free cache space for the remaining downloads and unpacked engine, but only {} is available. Free space or use --cache-dir.",
                    self.backend,
                    cache::mib(required),
                    cache::mib(free)
                );
            }
            for archive in self.archives() {
                let url = self.url(archive.asset, downloads);
                downloads
                    .fetch(
                        cache,
                        &archive.artifact(&url),
                        &scratch.0.join(archive.asset),
                    )
                    .await?;
            }
            self.extract(&scratch.0, &extracted).with_context(|| {
                format!(
                    "Installing the pinned {} engine. Retry the pull if installation failed",
                    self.product()
                )
            })?;
            let previous = scratch.0.join("previous");
            if cache::metadata(&dir)?.is_some() {
                fs::rename(&dir, &previous)
                    .context("Moving aside the invalid engine. Stop mistlm sessions and retry")?;
            }
            if let Err(error) = fs::rename(&extracted, &dir) {
                if previous.exists() {
                    let _ = fs::rename(&previous, &dir);
                }
                return Err(error)
                    .context("Installing the verified engine. Check cache permissions and retry");
            }
        }
        Ok(dir)
    }

    fn extract(&self, archives: &Path, dir: &Path) -> Result<()> {
        for archive in self.archives() {
            ensure!(
                archive.artifact("").verify(&archives.join(archive.asset))?,
                "{} size or SHA-256 does not match the pin",
                archive.asset
            );
        }
        if self.is_mlx() {
            mlx::unpack(archives, self.asset, dir, self.max_unpacked)?;
            return mlx::verify_tree(dir, self.tree_sha256, self.max_unpacked);
        }
        let engine_root = format!("llama-{BUILD}");
        let mut total = 0;
        for archive in self.archives() {
            let file =
                cache::open_file(&archives.join(archive.asset), OpenOptions::new().read(true))?;
            if archive.asset.ends_with(".zip") {
                unpack_zip(file, dir, self.max_unpacked)?;
            } else {
                let runtime = archive.asset != self.asset;
                let root = if runtime {
                    archive
                        .asset
                        .strip_suffix(".tar.gz")
                        .context("Invalid runtime asset")?
                } else {
                    &engine_root
                };
                unpack_tar(file, dir, root, runtime, self.max_unpacked, &mut total)?;
            }
        }
        verify_tree(dir, self.tree_sha256, self.max_unpacked)
    }
}

pub(crate) fn remove_installs(cache: &Cache, keep_current: bool) -> Result<()> {
    for entry in fs::read_dir(&cache.engines)? {
        let entry = entry?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| name.starts_with("mlx-") && !(keep_current && name == mlx::DIR))
        {
            cache::remove(&entry.path())
                .with_context(|| format!("Removing engine {}", name.to_string_lossy()))?;
            continue;
        }
        let Some((build, platform)) = name.to_str().and_then(|name| name.split_once('-')) else {
            continue;
        };
        if build
            .strip_prefix('b')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            && platform.split_once('-').is_some_and(|(os, arch)| {
                matches!(os, "linux" | "macos" | "windows")
                    && !arch.is_empty()
                    && arch
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            })
            && (!keep_current || build != BUILD)
        {
            cache::remove(&entry.path())
                .with_context(|| format!("Removing engine {}", name.to_string_lossy()))?;
        }
    }
    Ok(())
}

fn allowed(name: &str) -> bool {
    !name.ends_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && (name.starts_with("LICENSE")
            || matches!(name, "llama-server" | "llama-server.exe")
            || name.ends_with(".dll") && !windows_device(name)
            || name.starts_with("lib") && (name.contains(".so") || name.ends_with(".dylib")))
}

fn windows_device(name: &str) -> bool {
    matches!(
        name.split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase()
            .as_bytes(),
        b"CON"
            | b"PRN"
            | b"AUX"
            | b"NUL"
            | [b'C', b'O', b'M', b'0'..=b'9']
            | [b'L', b'P', b'T', b'0'..=b'9']
    )
}

fn archive_name<'a>(raw: &'a [u8], root: Option<&str>) -> Option<&'a str> {
    let name = std::str::from_utf8(raw).ok()?;
    let name = match root {
        Some(root) => name.strip_prefix(root)?.strip_prefix('/')?,
        None => name,
    };
    allowed(name).then_some(name)
}

fn checked_size(total: &mut u64, size: u64, limit: u64) -> Result<()> {
    ensure!(
        size <= limit - *total,
        "Engine exceeds the {} MB unpacking limit",
        limit as f64 / 1_000_000.0
    );
    *total += size;
    Ok(())
}

fn unpack_tar(
    file: impl Read,
    dir: &Path,
    root: &str,
    runtime: bool,
    limit: u64,
    total: &mut u64,
) -> Result<()> {
    let mut input = GzDecoder::new(file).take(limit + 1);
    let result = (|| {
        let mut tar = tar::Archive::new(&mut input);
        for entry in tar.entries()? {
            let mut entry = entry?;
            let size = entry.size();
            checked_size(total, size, limit)?;
            let raw = entry.path_bytes();
            let Some(name) = archive_name(&raw, Some(root))
                .filter(|name| !runtime || name.starts_with("lib") && name.contains(".so"))
                .map(str::to_owned)
            else {
                continue;
            };
            let kind = entry.header().entry_type();
            if kind.is_symlink() {
                let target = entry
                    .link_name_bytes()
                    .context("Engine symlink has no target")?;
                add_link(dir, &name, &target)?;
            } else if kind.is_file() {
                add_file(dir, &name, size, &mut entry)?;
            } else {
                bail!("Unsupported archive entry {name}");
            }
        }
        Ok(())
    })();
    checked_size(&mut 0, limit + 1 - input.limit(), limit)?;
    result
}

fn unpack_zip(file: impl Read + Seek, dir: &Path, limit: u64) -> Result<()> {
    let mut zip = zip::ZipArchive::new(file)?;
    let mut total = 0;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index)?;
        let size = entry.size();
        checked_size(&mut total, size, limit)?;
        let Some(name) = archive_name(entry.name_raw(), None).map(str::to_owned) else {
            continue;
        };
        if entry.is_symlink() {
            ensure!(size <= 255, "Engine symlink target is too long");
            let mut target = Vec::new();
            entry.take(256).read_to_end(&mut target)?;
            ensure!(target.len() as u64 == size, "Invalid symlink target size");
            add_link(dir, &name, &target)?;
        } else if entry.is_file()
            && entry
                .unix_mode()
                .is_none_or(|mode| matches!(mode & 0o170000, 0 | 0o100000))
        {
            add_file(dir, &name, size, &mut entry)?;
        } else {
            bail!("Unsupported archive entry {name}");
        }
    }
    Ok(())
}

fn add_file(dir: &Path, name: &str, size: u64, reader: &mut impl Read) -> Result<()> {
    let mut file = cache::new_file(&dir.join(name))?;
    let written = io::copy(&mut reader.take(size + 1), &mut file)?;
    ensure!(
        written == size,
        "Archive entry {name} did not match its declared size"
    );
    #[cfg(unix)]
    if name == "llama-server" {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn add_link(dir: &Path, name: &str, target: &[u8]) -> Result<()> {
    let target =
        std::str::from_utf8(target).context("Engine symlink target must be a flat name")?;
    ensure!(
        allowed(target),
        "Engine symlink {name} has an invalid target"
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, dir.join(name))?;
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(target, dir.join(name))?;
    #[cfg(not(any(unix, windows)))]
    bail!("Engine symlinks are unsupported on this platform");
    Ok(())
}

fn verify_tree(dir: &Path, expected: &str, limit: u64) -> Result<()> {
    let actual = tree_digest(dir, limit)?;
    ensure!(
        actual == expected,
        "Engine directory failed its pinned tree digest (found {actual})"
    );
    Ok(())
}

fn tree_digest(dir: &Path, limit: u64) -> Result<String> {
    ensure!(
        cache::metadata(dir)?.is_some_and(|info| info.is_dir() && !cache::is_link(&info)),
        "Engine directory is missing or is a link"
    );
    let mut entries = BTreeMap::new();
    let mut size = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("Invalid engine filename"))?;
        ensure!(allowed(&name), "Unexpected engine entry {name:?}");
        let info = fs::symlink_metadata(entry.path())?;
        let value = if info.file_type().is_symlink() {
            let target = fs::read_link(entry.path())?;
            let target = target
                .to_str()
                .filter(|name| allowed(name))
                .context("Engine symlink must target a flat name in the engine directory")?;
            format!("->{target}")
        } else {
            ensure!(
                info.is_file() && !cache::is_link(&info),
                "Unexpected engine entry {name}"
            );
            checked_size(&mut size, info.len(), limit)?;
            cache::digest(&entry.path())?
        };
        entries.insert(name, value);
    }

    let mut hash = Sha256::new();
    for (name, value) in &entries {
        let mut next = value.as_str();
        for _ in 0..entries.len() {
            let Some(target) = next.strip_prefix("->") else {
                break;
            };
            next = entries
                .get(target)
                .with_context(|| format!("Engine symlink {name} points to a missing entry"))?;
        }
        ensure!(
            !next.starts_with("->"),
            "Engine symlinks contain a cycle at {name}"
        );
        hash.update(name.as_bytes());
        hash.update(b"\0");
        hash.update(value.as_bytes());
        hash.update(b"\n");
    }
    Ok(hex::encode(hash.finalize()))
}

fn command(
    dir: &Path,
    key: Option<&str>,
    rocm: bool,
    runtime: impl FnOnce() -> Result<gpu::RocmRuntime>,
) -> Result<Command> {
    let mut command = isolated(&dir.join(SERVER), dir)?;
    if rocm {
        command.env("LD_LIBRARY_PATH", runtime()?.dir);
    }
    if let Some(key) = key {
        command.env("LLAMA_API_KEY", key);
    }
    Ok(command)
}

/// An engine process with an empty environment that ends with its parent
/// where the system can do that.
pub(crate) fn isolated(program: &Path, dir: &Path) -> Result<Command> {
    let mut command = Command::new(program);
    command.current_dir(dir).env_clear().stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW);
        for name in ["SystemRoot", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
        #[cfg(target_os = "linux")]
        {
            let parent = std::process::id() as libc::pid_t;
            // Check the parent again after prctl to cover exit during fork.
            unsafe {
                command.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::getppid() != parent {
                        return Err(io::Error::from_raw_os_error(libc::ESRCH));
                    }
                    Ok(())
                });
            }
        }
    }
    Ok(command)
}

fn server_command(
    dir: &Path,
    model: &Path,
    alias: &str,
    key: &str,
    options: &EngineArgs,
    gpu: Option<&Device>,
) -> Result<Command> {
    let rocm = gpu.is_some_and(|device| Backend::Rocm.matches_device(device));
    let mut command = command(dir, Some(key), rocm, gpu::rocm_runtime)?;
    command.arg("-m").arg(model).args([
        "--host",
        "127.0.0.1",
        "--port",
        "0",
        "--offline",
        "--no-ui",
        "--no-slots",
        "--cors-origins",
        "localhost",
        "-np",
        &options.parallel.unwrap_or(1).to_string(),
        "-c",
        &options.total_context()?.to_string(),
        "-a",
        alias,
        "--log-colors",
        "off",
        // The default for API clients too: thinking costs minutes on a CPU.
        // A request can still turn it on with the same field.
        "--chat-template-kwargs",
        r#"{"enable_thinking":false}"#,
    ]);
    command.args(["-t", &options.threads().to_string()]);
    match gpu {
        None => command.args(["--device", "none", "-ngl", "0"]),
        // As many layers as fit (the engine's default). Level 4 adds where the
        // layers went, but no text from prompts or answers.
        Some(device) => command.args(["--device", &device.id, "-lv", "4"]),
    };
    Ok(command)
}

pub(crate) fn local_client() -> Result<Client> {
    Ok(Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .build()?)
}

pub(crate) struct Process {
    child: Child,
    log: PathBuf,
    key: Option<String>,
    name: &'static str,
    #[cfg(windows)]
    job: windows_sys::Win32::Foundation::HANDLE,
}

impl Process {
    fn spawn(mut command: Command, log: PathBuf, key: Option<&str>) -> Result<Self> {
        let output = cache::new_file(&log)?;
        command.stdout(output.try_clone()?).stderr(output);
        let name = if command.get_program().to_string_lossy().contains("python") {
            "The MLX-LM server"
        } else {
            "llama-server"
        };
        let child = command.spawn().with_context(|| {
            format!("{name} could not be started. Run `mistl lm doctor` to check its dependencies")
        })?;
        #[cfg(windows)]
        let (child, job) = attach_job(child)?;
        Ok(Self {
            child,
            log,
            key: key.map(str::to_owned),
            name,
            #[cfg(windows)]
            job,
        })
    }

    pub fn check(&mut self) -> Result<()> {
        if let Some(status) = self.child.try_wait()? {
            return Err(exit_error(
                self.name,
                status,
                &self.log,
                self.key.as_deref(),
            ));
        }
        Ok(())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.job);
        }
        if matches!(self.child.try_wait(), Ok(None)) {
            #[cfg(unix)]
            unsafe {
                libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL);
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(windows)]
fn attach_job(mut child: Child) -> Result<(Child, windows_sys::Win32::Foundation::HANDLE)> {
    use std::{os::windows::io::AsRawHandle, ptr::null};
    use windows_sys::Win32::{Foundation::CloseHandle, System::JobObjects::*};
    // Keep the only job handle in Process so exit also kills the child.
    unsafe {
        let job = CreateJobObjectW(null(), null());
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if !job.is_null()
            && SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as _,
                std::mem::size_of_val(&limits) as u32,
            ) != 0
            && AssignProcessToJobObject(job, child.as_raw_handle() as _) != 0
        {
            return Ok((child, job));
        }
        let error = io::Error::last_os_error();
        if !job.is_null() {
            CloseHandle(job);
        }
        let _ = child.kill();
        let _ = child.wait();
        Err(error).context("Attaching llama-server to its Windows job")
    }
}

/// With a GPU, succeeds only if the engine reports layers on it.
pub(crate) async fn start(
    dir: &Path,
    model: &Path,
    record: &Record,
    cache: &Cache,
    options: &EngineArgs,
    gpu: Option<&Device>,
    client: &Client,
) -> Result<(Process, Endpoint, Option<Offload>)> {
    let log = cache.logs.join(format!(
        "{}.{}engine.log",
        record.id,
        if gpu.is_some() { "gpu-" } else { "" }
    ));
    let command = server_command(dir, model, &record.model, &record.api_key, options, gpu)?;
    let (process, endpoint) = launch(command, &log, record, client).await?;
    let offload = gpu.map(|device| offloaded(&log, device)).transpose()?;
    Ok((process, endpoint, offload))
}

/// Runs a server and waits until it lists the model of the session.
pub(crate) async fn launch(
    command: Command,
    log: &Path,
    record: &Record,
    client: &Client,
) -> Result<(Process, Endpoint)> {
    let mut process = Process::spawn(command, log.to_owned(), Some(&record.api_key))?;
    let mut reader = BufReader::new(cache::open_file(log, OpenOptions::new().read(true))?);
    let mut line = Vec::new();
    let mut port = None;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while Instant::now() < deadline {
        process.check()?;
        if port.is_none() {
            while reader.read_until(b'\n', &mut line)? != 0 {
                if line.last() != Some(&b'\n') {
                    if line.len() > 65536 {
                        line.clear();
                    }
                    break;
                }
                port = listening_port(&String::from_utf8_lossy(&line));
                line.clear();
                if port.is_some() {
                    break;
                }
            }
        }
        if let Some(port) = port {
            let endpoint = Endpoint {
                base_url: format!("http://127.0.0.1:{port}/v1"),
                api_key: record.api_key.clone(),
                model: record.model.clone(),
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if ready(client, &endpoint, remaining).await {
                process.check()?;
                return Ok((process, endpoint));
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        tokio::time::sleep(remaining.min(READY_POLL)).await;
    }
    bail!(
        "{} did not become ready within 300 seconds. Run `mistl lm doctor` or try a smaller --ctx.\nRecent engine log\n{}",
        process.name,
        redacted_tail(log, Some(&record.api_key))
    );
}

fn offloaded(log: &Path, device: &Device) -> Result<Offload> {
    let offload = gpu::parse_offload(&head(log)?, device)
        .context("The engine did not report whether it uses the GPU")?;
    ensure!(
        offload.layers > 0,
        "No layer of the model fits on {} ({}).",
        device.name,
        device.describe()
    );
    Ok(offload)
}

pub(crate) fn head(log: &Path) -> Result<String> {
    let mut bytes = Vec::new();
    cache::open_file(log, OpenOptions::new().read(true))?
        .take(4 << 20)
        .read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn listening_port(line: &str) -> Option<u16> {
    let (_, port) = line.split_once("listening on http://127.0.0.1:")?;
    port.trim_end().parse().ok().filter(|port| *port != 0)
}

async fn ready(client: &Client, endpoint: &Endpoint, remaining: Duration) -> bool {
    let request = async {
        client
            .get(format!("{}/models", endpoint.base_url))
            .bearer_auth(&endpoint.api_key)
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await
    };
    matches!(tokio::time::timeout(remaining.min(Duration::from_secs(2)), request).await,
    Ok(Ok(value)) if value["data"].as_array().is_some_and(|models| {
        models.iter().any(|model| model["id"].as_str() == Some(endpoint.model.as_str()))
    }))
}

pub(crate) async fn version(dir: &Path, cache: &Cache) -> Result<()> {
    probe(dir, cache, false, &["--version"]).await.map(drop)
}

/// The GPUs the installed engine can use.
pub(crate) async fn devices(
    dir: &Path,
    cache: &Cache,
    backend: Backend,
    adapters: &[Adapter],
) -> Result<Vec<Device>> {
    let rocm = backend == Backend::Rocm;
    let text = probe(dir, cache, rocm, &["-lv", "5", "--list-devices"]).await?;
    let mut devices = gpu::parse_devices(&text);
    devices.retain(|device| backend.matches_device(device));
    if rocm {
        gpu::resolve_rocm_memory(&text, &mut devices, adapters);
    }
    Ok(devices)
}

/// Runs the engine for its output only.
async fn probe(dir: &Path, cache: &Cache, rocm: bool, args: &[&str]) -> Result<String> {
    let scratch = Scratch::new(&cache.logs)?;
    let log = scratch.0.join("probe.log");
    let mut command = command(dir, None, rocm, gpu::rocm_runtime)?;
    command.args(args);
    let mut process = Process::spawn(command, log.clone(), None)?;
    for _ in 0..80 {
        if let Some(status) = process.child.try_wait()? {
            return if status.success() {
                head(&log)
            } else {
                Err(exit_error(process.name, status, &log, None))
            };
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    bail!(
        "llama-server {} timed out. Run `mistl lm doctor` to check the installation.",
        args.join(" ")
    );
}

pub(crate) fn tail(path: &Path) -> String {
    let read = || -> Result<String> {
        let mut file = cache::open_file(path, OpenOptions::new().read(true))?;
        file.seek(SeekFrom::Start(file.metadata()?.len().saturating_sub(8192)))?;
        let mut bytes = Vec::new();
        file.take(8192).read_to_end(&mut bytes)?;
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<_> = text.lines().collect();
        Ok(clean(&lines[lines.len().saturating_sub(12)..].join("\n")))
    };
    read().unwrap_or_else(|_| "Engine log is unavailable.".into())
}

fn redacted_tail(log: &Path, key: Option<&str>) -> String {
    let lines = tail(log);
    match key {
        Some(key) => lines.replace(key, "[redacted]"),
        None => lines,
    }
}

fn exit_error(name: &str, status: ExitStatus, log: &Path, key: Option<&str>) -> anyhow::Error {
    let lines = redacted_tail(log, key);
    let glibc = lines
        .match_indices("GLIBC_")
        .filter_map(|(offset, tag)| {
            let version = lines[offset + tag.len()..]
                .split(|c: char| !c.is_ascii_digit() && c != '.')
                .next()?;
            let parts = version
                .split('.')
                .map(str::parse::<u32>)
                .collect::<std::result::Result<Vec<_>, _>>()
                .ok()?;
            (parts.len() >= 2).then_some((parts, version))
        })
        .max();
    let hint = if let Some((_, version)) = glibc {
        format!(
            "This engine needs glibc {version} or newer (GLIBC_{version}). Upgrade your Linux distribution."
        )
    } else if let Some((_, details)) = lines.split_once("error while loading shared libraries: ") {
        let lib = details.split(':').next().unwrap_or(details).trim();
        match lib {
            "libgomp.so.1" => "Install libgomp.so.1 with `sudo apt install libgomp1` or `sudo dnf install libgomp`.".into(),
            "libssl.so.3" => "Install libssl.so.3 with `sudo apt install libssl3` or `sudo dnf install openssl-libs`.".into(),
            "libstdc++.so.6" => "Install libstdc++.so.6 with `sudo apt install libstdc++6` or `sudo dnf install libstdc++`.".into(),
            _ => format!("Install the package that provides {lib}, then retry."),
        }
    } else if cfg!(windows) && status.code() == Some(0xc000_0135_u32 as i32) {
        "Install the Microsoft Visual C++ Redistributable 2015–2022, then retry.".into()
    } else {
        "Run `mistl lm doctor` to check this installation.".into()
    };
    anyhow::anyhow!("{name} exited ({status}). {hint}\n{lines}")
}

#[cfg(test)]
pub(crate) fn extract_mlx_for_test(archives: &Path) {
    let pin = PINS.iter().find(|pin| pin.is_mlx()).unwrap();
    let dir = cache::test_dir();
    pin.extract(archives, &dir.0).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAR_ROOT: &str = "llama-b13358";

    #[test]
    fn tree_rejects_changed_missing_and_extra_entries() {
        let dir = cache::test_dir();
        let license = dir.0.join("LICENSE");
        let library = dir.0.join("libggml.so.1");
        fs::write(&license, "license").unwrap();
        fs::write(&library, "library").unwrap();
        let expected = tree_digest(&dir.0, MAX_UNPACKED).unwrap();
        verify_tree(&dir.0, &expected, MAX_UNPACKED).unwrap();
        fs::write(&license, "tampered").unwrap();
        assert!(verify_tree(&dir.0, &expected, MAX_UNPACKED).is_err());
        fs::remove_file(&license).unwrap();
        assert!(verify_tree(&dir.0, &expected, MAX_UNPACKED).is_err());
        fs::write(&license, "license").unwrap();
        fs::write(dir.0.join("libggml-extra.so"), "extra").unwrap();
        assert!(verify_tree(&dir.0, &expected, MAX_UNPACKED).is_err());
        fs::write(dir.0.join("anything"), "not allowed").unwrap();
        assert!(tree_digest(&dir.0, MAX_UNPACKED).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn tree_rejects_bad_links() {
        use std::os::unix::fs::symlink;
        let dir = cache::test_dir();
        let name = dir.0.join("libggml.so");
        fs::write(dir.0.join("libggml.so.1"), "library").unwrap();
        symlink("libggml.so.1", &name).unwrap();
        let digest = tree_digest(&dir.0, MAX_UNPACKED).unwrap();
        verify_tree(&dir.0, &digest, MAX_UNPACKED).unwrap();
        for target in [
            "../libggml.so.1",
            "/tmp/libggml.so.1",
            "libggml.so.2",
            "libggml.so",
        ] {
            fs::remove_file(&name).unwrap();
            symlink(target, &name).unwrap();
            assert!(tree_digest(&dir.0, MAX_UNPACKED).is_err(), "{target}");
        }
    }

    #[test]
    fn archive_filters_hostile_names() {
        for name in [
            "../libwild.so",
            "/llama-server",
            "lib/../libbad.so",
            "lib\\bad.so",
            "C:foo.dll",
            "NUL.dll",
            "LICENSE/secret",
            "foo.dll.",
            "llama-b13358/llama-server",
        ] {
            assert_eq!(archive_name(name.as_bytes(), None), None, "{name}");
            assert_eq!(
                archive_name(format!("llama-b13358/{name}").as_bytes(), Some(TAR_ROOT)),
                None,
                "{name}"
            );
        }
        assert_eq!(
            archive_name(b"llama-b13358/libgood.so.1", Some(TAR_ROOT)),
            Some("libgood.so.1")
        );
        assert_eq!(
            archive_name(b"llama-server.exe", None),
            Some("llama-server.exe")
        );
        assert_eq!(
            archive_name(b"some-other-root/llama-server", Some(TAR_ROOT)),
            None
        );
        let dir = cache::test_dir();
        assert!(add_link(&dir.0, "libfoo.so", b"../libfoo.so").is_err());
    }

    #[test]
    fn command_uses_only_allowed_environment_and_cpu_flags() {
        let dir = cache::test_dir();
        let command = server_command(
            &dir.0,
            Path::new("test.gguf"),
            "qwen3:0.6b",
            "key",
            &EngineArgs {
                ctx: 8192,
                threads: Some(4),
                device: gpu::Choice::Cpu,
                parallel: None,
                queue: None,
                queue_wait: None,
            },
            None,
        )
        .unwrap();
        for rocm in [false, true] {
            let cmd = super::command(&dir.0, None, rocm, || {
                assert!(rocm);
                Ok(gpu::RocmRuntime {
                    dir: dir.0.clone(),
                    version: "10.0.0".into(),
                })
            })
            .unwrap();
            assert_eq!(
                cmd.get_envs()
                    .find(|(name, _)| *name == "LD_LIBRARY_PATH")
                    .and_then(|(_, value)| value),
                rocm.then_some(dir.0.as_os_str())
            );
        }
        assert_eq!(command.get_current_dir(), Some(dir.0.as_path()));
        let env: BTreeMap<_, _> = command.get_envs().collect();
        assert_eq!(
            env[std::ffi::OsStr::new("LLAMA_API_KEY")],
            Some(std::ffi::OsStr::new("key"))
        );
        assert!(env.keys().all(|key| {
            *key == "LLAMA_API_KEY"
                || cfg!(windows)
                    && ["SystemRoot", "TEMP", "TMP"]
                        .iter()
                        .any(|allowed| *key == *allowed)
        }));
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .collect();
        for pair in [
            ["--port", "0"],
            ["--device", "none"],
            ["-ngl", "0"],
            ["-t", "4"],
        ] {
            assert!(args.windows(2).any(|args| args == pair));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let server = dir.0.join(SERVER);
            fs::write(&server, "#!/bin/sh\ntest -z \"${HOME+x}\" && test -z \"${LD_PRELOAD+x}\" && test \"$LLAMA_API_KEY\" = key\n").unwrap();
            fs::set_permissions(server, fs::Permissions::from_mode(0o700)).unwrap();
            let mut command = command;
            assert!(command.status().unwrap().success());
        }
    }

    #[test]
    fn parallel_slots_keep_the_requested_context_per_slot() {
        let dir = cache::test_dir();
        let mut options = EngineArgs {
            ctx: 4096,
            threads: Some(4),
            device: gpu::Choice::Cpu,
            parallel: None,
            queue: None,
            queue_wait: None,
        };
        let args = |options: &EngineArgs| {
            server_command(
                &dir.0,
                Path::new("test.gguf"),
                "qwen3:0.6b",
                "key",
                options,
                None,
            )
            .unwrap()
            .get_args()
            .map(|arg| arg.to_str().unwrap().to_owned())
            .collect::<Vec<_>>()
        };
        assert_eq!(
            args(&options),
            [
                "-m",
                "test.gguf",
                "--host",
                "127.0.0.1",
                "--port",
                "0",
                "--offline",
                "--no-ui",
                "--no-slots",
                "--cors-origins",
                "localhost",
                "-np",
                "1",
                "-c",
                "4096",
                "-a",
                "qwen3:0.6b",
                "--log-colors",
                "off",
                "--chat-template-kwargs",
                r#"{"enable_thinking":false}"#,
                "-t",
                "4",
                "--device",
                "none",
                "-ngl",
                "0",
            ]
        );
        options.parallel = Some(4);
        assert!(
            args(&options)
                .windows(4)
                .any(|args| args == ["-np", "4", "-c", "16384"])
        );
    }

    #[test]
    fn listens_only_on_reported_loopback_port() {
        assert_eq!(
            listening_port("srv: listening on http://127.0.0.1:44629\n"),
            Some(44629)
        );
        assert_eq!(listening_port("http://127.0.0.1:44629"), None);
        assert_eq!(listening_port("listening on http://0.0.0.0:44629"), None);
        assert_eq!(listening_port("listening on http://127.0.0.1:0"), None);
    }

    #[test]
    fn apple_silicon_cpu_and_metal_share_the_verified_install() {
        let root = cache::test_dir();
        let cache = Cache::open(&root.0).unwrap();
        let lookup = |backend| {
            PINS.iter()
                .find(|p| p.platform == "macos-aarch64" && p.backend == backend)
                .unwrap()
        };
        let (cpu, metal) = (lookup(Backend::Cpu), lookup(Backend::Metal));
        assert_eq!(cpu.dir(&cache), metal.dir(&cache));
        assert_eq!(
            (cpu.asset, cpu.size, cpu.sha256, cpu.tree_sha256),
            (metal.asset, metal.size, metal.sha256, metal.tree_sha256)
        );
    }

    #[test]
    #[ignore = "requires the pinned archives in MISTLM_TEST_ARCHIVES"]
    fn pinned_archives_match_tree_digests() {
        let base = PathBuf::from(
            std::env::var_os("MISTLM_TEST_ARCHIVES").expect("Set MISTLM_TEST_ARCHIVES"),
        );
        for pin in PINS {
            let dir = cache::test_dir();
            pin.extract(&base, &dir.0)
                .unwrap_or_else(|error| panic!("{}: {error:#}", pin.asset));
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires the added archives in MISTLM_TEST_VULKAN_ARCHIVES"]
    fn additional_vulkan_archives_match_tree_digests() {
        let base = PathBuf::from(
            std::env::var_os("MISTLM_TEST_VULKAN_ARCHIVES")
                .expect("Set MISTLM_TEST_VULKAN_ARCHIVES"),
        );
        for platform in ["linux-aarch64", "windows-x86_64"] {
            let pin = PINS
                .iter()
                .find(|p| p.platform == platform && p.backend == Backend::Vulkan)
                .unwrap();
            let dir = cache::test_dir();
            pin.extract(&base, &dir.0)
                .unwrap_or_else(|error| panic!("{}: {error:#}", pin.asset));
            let backend_lib = match platform {
                "linux-aarch64" => "libggml-vulkan.so",
                _ => "ggml-vulkan.dll",
            };
            assert!(dir.0.join(backend_lib).is_file());
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires the CUDA and ROCm archives in MISTLM_TEST_GPU_ARCHIVES"]
    fn additional_gpu_archives_match_tree_digests() {
        let base = PathBuf::from(
            std::env::var_os("MISTLM_TEST_GPU_ARCHIVES").expect("Set MISTLM_TEST_GPU_ARCHIVES"),
        );
        for (backend, libs) in [
            (Backend::Cuda, &["libggml-cuda.so", "libcublasLt.so.12"][..]),
            (Backend::Rocm, &["libggml-hip.so"][..]),
        ] {
            let pin = PINS.iter().find(|pin| pin.backend == backend).unwrap();
            let dir = cache::test_dir();
            pin.extract(&base, &dir.0)
                .unwrap_or_else(|error| panic!("{}: {error:#}", pin.asset));
            for lib in libs {
                assert!(dir.0.join(lib).is_file(), "{lib}");
            }
        }
    }

    #[test]
    fn merges_runtime_libraries_without_overwriting_engine_files() {
        let dir = cache::test_dir();
        let tar = |root: &str, names: &[&str]| {
            let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
                Vec::new(),
                flate2::Compression::fast(),
            ));
            for name in names {
                let mut header = tar::Header::new_gnu();
                header.set_size(root.len() as u64);
                tar.append_data(&mut header, format!("{root}/{name}"), root.as_bytes())
                    .unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap()
        };
        let mut size = 0;
        let mut unpack = |root, names, runtime| {
            unpack_tar(
                &tar(root, names)[..],
                &dir.0,
                root,
                runtime,
                MAX_UNPACKED,
                &mut size,
            )
        };
        unpack(TAR_ROOT, &["libggml-cuda.so", "llama-server"], false).unwrap();
        unpack(
            "runtime",
            &["libcublasLt.so.12", "llama-server", "LICENSE"],
            true,
        )
        .unwrap();
        assert!(dir.0.join("libcublasLt.so.12").is_file());
        assert!(!dir.0.join("LICENSE").exists());
        assert!(unpack("runtime", &["libggml-cuda.so"], true).is_err());
        for name in ["libggml-cuda.so", "llama-server"] {
            assert_eq!(fs::read_to_string(dir.0.join(name)).unwrap(), TAR_ROOT);
        }
        assert!(
            tree_digest(&dir.0, 3)
                .unwrap_err()
                .to_string()
                .contains("0.000003 MB")
        );
    }

    #[test]
    fn auto_only_uses_cuda_and_rocm_when_already_installed() {
        let root = cache::test_dir();
        let cache = Cache::open(&root.0).unwrap();
        for pin in PINS.iter().filter(|pin| pin.platform == "linux-x86_64") {
            assert!(!pin.auto_allowed(&cache, true));
            assert_eq!(
                pin.auto_allowed(&cache, false),
                !matches!(pin.backend, Backend::Cuda | Backend::Rocm)
            );
            cache::make_dir(&pin.dir(&cache), false).unwrap();
            assert!(pin.auto_allowed(&cache, false));
            assert!(pin.auto_allowed(&cache, true));
        }
    }

    /// The shorter readiness checks must still notice an engine that dies
    /// while starting, and still require the port and the model to be there.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cpu_start_reports_an_early_exit_and_waits_for_the_model() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let root = cache::test_dir();
        let cache = Cache::open(&root.0).unwrap();
        let dir = cache.engines.join("fake-cpu");
        cache::make_dir(&dir, false).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // Answers without the model first, as an engine that is still loading.
        let loaded = std::sync::Arc::new(AtomicBool::new(false));
        let answered = loaded.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = socket.read(&mut [0; 4096]).await;
                let body = if answered.load(Ordering::SeqCst) {
                    r#"{"data":[{"id":"qwen3:0.6b"}]}"#
                } else {
                    r#"{"data":[]}"#
                };
                let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}", body.len()).as_bytes()).await;
            }
        });
        let script = |body: &str| {
            let path = dir.join(SERVER);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        };
        let options = EngineArgs {
            ctx: 4096,
            threads: Some(2),
            device: gpu::Choice::Cpu,
            parallel: None,
            queue: None,
            queue_wait: None,
        };
        let record = Record {
            id: cache::random_id(),
            model: "qwen3:0.6b".into(),
            kind: crate::session::Kind::Chat,
            port: 0,
            api_key: cache::random_id(),
            started: 0,
            device: Backend::Cpu,
            offload: None,
            note: None,
            parallel: None,
        };
        let client = local_client().unwrap();
        let file = Path::new("test.gguf");

        script("echo 'load_model: failed to load model' >&2\nsleep 0.2\nexit 3");
        let error = start(&dir, file, &record, &cache, &options, None, &client)
            .await
            .err()
            .unwrap();
        assert!(
            format!("{error:#}").contains("failed to load model"),
            "{error:#}"
        );

        script(&format!(
            "echo 'srv: listening on http://127.0.0.1:{port}'\nexec /bin/sleep 60"
        ));
        // Each start writes a new log, named after the session.
        let record = Record {
            id: cache::random_id(),
            ..record
        };
        let started = Instant::now();
        let mut starting = Box::pin(start(&dir, file, &record, &cache, &options, None, &client));
        let early = tokio::time::timeout(Duration::from_millis(300), &mut starting).await;
        assert!(
            early.is_err(),
            "ready although the model was not listed: {:?}",
            early.map(|r| r.map(|(_, e, _)| e.base_url))
        );
        loaded.store(true, Ordering::SeqCst);
        let (_process, endpoint, offload) = starting.await.unwrap();
        assert_eq!(endpoint.base_url, format!("http://127.0.0.1:{port}/v1"));
        assert!(offload.is_none());
        assert!(started.elapsed() < STARTUP_TIMEOUT);
    }

    /// Stands in for a GPU machine: a script that prints what the pinned
    /// llama-server prints, and a listener that answers its readiness check.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn starts_on_a_gpu_only_if_layers_are_there() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let root = cache::test_dir();
        let cache = Cache::open(&root.0).unwrap();
        let dir = cache.engines.join("fake");
        cache::make_dir(&dir, false).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = socket.read(&mut [0; 4096]).await;
                let body = r#"{"data":[{"id":"qwen3:0.6b"}]}"#;
                let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}", body.len()).as_bytes()).await;
            }
        });
        let script = |layers: &str| {
            let list = gpu::tests::LIST;
            let text = format!(
                "#!/bin/sh\ncase \"$*\" in *--list-devices*) cat <<'END'\n{list}END\nexit;; *'--device Vulkan2 -lv 4'*) ;; *) exit 3;; esac\necho 'load_tensors: offloaded {layers}/37 layers to GPU'\necho 'load_tensors: Vulkan2 model buffer size = 2000.00 MiB'\necho 'srv: listening on http://127.0.0.1:{port}'\nexec /bin/sleep 60\n"
            );
            let path = dir.join(SERVER);
            fs::write(&path, text).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        };
        let options = EngineArgs {
            ctx: 8192,
            threads: None,
            device: gpu::Choice::Vulkan,
            parallel: None,
            queue: None,
            queue_wait: None,
        };
        let client = local_client().unwrap();
        for (layers, works) in [("37", true), ("0", false)] {
            script(layers);
            let device =
                gpu::best(devices(&dir, &cache, Backend::Vulkan, &[]).await.unwrap()).unwrap();
            let record = Record {
                id: cache::random_id(),
                model: "qwen3:0.6b".into(),
                kind: crate::session::Kind::Chat,
                port: 0,
                api_key: cache::random_id(),
                started: 0,
                device: Backend::Vulkan,
                offload: None,
                note: None,
                parallel: None,
            };
            let file = Path::new("test.gguf");
            let result = start(
                &dir,
                file,
                &record,
                &cache,
                &options,
                Some(&device),
                &client,
            )
            .await;
            if works {
                let offload = result.unwrap().2.unwrap();
                assert_eq!((offload.layers, offload.vram_mib), (37, 2000));
            } else {
                let error = result.err().unwrap().to_string();
                assert!(error.contains("No layer"), "{error}");
            }
        }
    }
}
