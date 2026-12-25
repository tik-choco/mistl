//! MLX-LM as a second engine on Apple Silicon (`--device mlx`).
//!
//! There is no official MLX server binary, so the engine is a relocatable
//! CPython plus the official wheels, each pinned by size and SHA-256 like the
//! llama.cpp archives. Nothing is installed into the system and no Python of
//! the user is used. `mlx_server.py` wraps the server of MLX-LM.
use crate::{
    Endpoint, EngineArgs,
    cache::{self, Cache},
    catalog::{Stamp, State},
    download::{Artifact, Downloader},
    engine::{self, Archive, Process},
    gpu::Offload,
    session::Record,
};
use anyhow::{Context, Result, bail, ensure};
use flate2::read::GzDecoder;
use reqwest::Client;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
};

/// Version of MLX-LM; the wheels below are its complete dependencies.
pub(crate) const VERSION: &str = "0.32.2";
/// Directory of the install. Change the last number with any other pin.
pub(crate) const DIR: &str = "mlx-0.32.2-1-macos-aarch64";
const PYTHON_BASE: &str =
    "https://github.com/astral-sh/python-build-standalone/releases/download/20261215";
const WHEEL_BASE: &str = "https://files.pythonhosted.org/packages";
const PYTHON: &str = "python/bin/python3.13";
const SCRIPT: &str = include_str!("mlx_server.py");
/// The wheels are built for macOS 15.
#[cfg(any(test, target_os = "macos"))]
const MACOS: u32 = 15;

struct Wheel {
    path: &'static str,
    size: u64,
    sha256: &'static str,
}

impl Wheel {
    fn asset(&self) -> &'static str {
        self.path.rsplit('/').next().unwrap_or(self.path)
    }
}

pub(crate) fn wheels() -> impl Iterator<Item = Archive> {
    WHEELS.iter().map(|wheel| Archive {
        asset: wheel.asset(),
        size: wheel.size,
        sha256: wheel.sha256,
    })
}

pub(crate) fn url(asset: &str) -> String {
    match WHEELS.iter().find(|wheel| wheel.asset() == asset) {
        Some(wheel) => format!("{WHEEL_BASE}/{}", wheel.path),
        None => format!("{PYTHON_BASE}/{}", asset.replace('+', "%2B")),
    }
}

/// Checked before anything is downloaded.
pub(crate) fn supported() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let version = Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.osproductversion"])
            .output()
            .context("Reading the macOS version")?;
        require_macos(String::from_utf8_lossy(&version.stdout).trim())?;
    }
    Ok(())
}

#[cfg(any(test, target_os = "macos"))]
fn require_macos(found: &str) -> Result<()> {
    ensure!(
        found
            .split('.')
            .next()
            .and_then(|major| major.parse::<u32>().ok())
            .is_some_and(|major| major >= MACOS),
        "The pinned MLX engine requires macOS {MACOS} or newer (found {found})."
    );
    Ok(())
}

/// Parts of CPython that the server never uses.
fn unused(path: &str) -> bool {
    let Some(library) = path.strip_prefix("lib/python3.13/") else {
        return !matches!(path, "bin/python3.13" | "lib/libpython3.13.dylib");
    };
    [
        "config-",
        "ensurepip/",
        "idlelib/",
        "lib-dynload/_tkinter",
        "pydoc_data/",
        "site-packages/",
        "test/",
        "tkinter/",
        "turtledemo/",
    ]
    .iter()
    .any(|prefix| library.starts_with(prefix))
}

/// A plain relative path that means the same on every system.
fn plain(path: &str) -> bool {
    path.split('/').all(|part| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|b| (b == b' ' || b.is_ascii_graphic()) && !matches!(b, b'\\' | b':'))
    })
}

fn add(dir: &Path, name: &str, size: u64, input: impl Read, left: &mut u64) -> Result<()> {
    ensure!(plain(name), "Unsupported archive entry {name:?}");
    *left = left
        .checked_sub(size)
        .context("The MLX engine exceeds its unpacking limit")?;
    let path = dir.join(name);
    let parent = path.parent().context("Archive entry has no directory")?;
    cache::make_dir(parent, true)?;
    let mut file = cache::new_file(&path)?;
    ensure!(
        io::copy(&mut input.take(size + 1), &mut file)? == size,
        "Archive entry {name} did not match its declared size"
    );
    #[cfg(unix)]
    if name == PYTHON {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Unpacks verified archives. The tree has only directories and regular files.
pub(crate) fn unpack(archives: &Path, python: &str, dir: &Path, limit: u64) -> Result<()> {
    let open = |name: &str| cache::open_file(&archives.join(name), OpenOptions::new().read(true));
    let mut left = limit;
    // Bounds what a skipped entry may expand to as well.
    let mut tar = tar::Archive::new(GzDecoder::new(open(python)?).take(limit));
    for entry in tar.entries()? {
        let mut entry = entry?;
        let raw = entry.path_bytes().into_owned();
        let name = std::str::from_utf8(&raw).context("Invalid name in the Python archive")?;
        let Some(path) = name.strip_prefix("python/") else {
            bail!("Unexpected entry {name:?} in the Python archive");
        };
        if entry.header().entry_type().is_dir() || unused(path) {
            continue;
        }
        ensure!(
            entry.header().entry_type().is_file(),
            "Unsupported archive entry {name:?}"
        );
        let size = entry.size();
        add(dir, name, size, &mut entry, &mut left)?;
    }
    for wheel in WHEELS {
        let mut zip = zip::ZipArchive::new(open(wheel.asset())?)?;
        for index in 0..zip.len() {
            let mut entry = zip.by_index(index)?;
            if entry.is_dir() {
                continue;
            }
            let name = entry.name().to_owned();
            ensure!(!entry.is_symlink(), "Unsupported archive entry {name:?}");
            let size = entry.size();
            add(dir, &format!("site/{name}"), size, &mut entry, &mut left)
                .with_context(|| format!("Unpacking {}", wheel.asset()))?;
        }
    }
    Ok(())
}

pub(crate) fn verify_tree(dir: &Path, expected: &str, limit: u64) -> Result<()> {
    let actual = tree_digest(dir, limit)?;
    ensure!(
        actual == expected,
        "Engine directory failed its pinned tree digest (found {actual})"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let python = cache::regular(&dir.join(PYTHON))?.context("Python is missing")?;
        ensure!(
            python.permissions().mode() & 0o100 != 0,
            "Python is not executable"
        );
    }
    Ok(())
}

/// Covers the path and content of every file, so an added, changed or missing
/// one is noticed before Python could import it.
fn tree_digest(dir: &Path, limit: u64) -> Result<String> {
    ensure!(
        cache::metadata(dir)?.is_some_and(|info| info.is_dir() && !cache::is_link(&info)),
        "Engine directory is missing or is a link"
    );
    let mut files = BTreeMap::new();
    let mut left = limit;
    let mut pending = vec![(dir.to_owned(), String::new())];
    while let Some((path, prefix)) = pending.pop() {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("Invalid engine filename"))?;
            let name = format!("{prefix}{name}");
            let info = fs::symlink_metadata(entry.path())?;
            ensure!(!cache::is_link(&info), "Unexpected engine link {name:?}");
            if info.is_dir() {
                pending.push((entry.path(), format!("{name}/")));
                continue;
            }
            left = left
                .checked_sub(info.len())
                .context("The MLX engine exceeds its size limit")?;
            files.insert(name, cache::digest(&entry.path())?);
        }
    }
    let mut hash = Sha256::new();
    for (name, value) in files {
        hash.update(format!("{name}\0{value}\n"));
    }
    Ok(hex::encode(hash.finalize()))
}

/// The MLX edition of a catalog model: a directory instead of one GGUF file.
#[derive(Clone, Copy, Serialize)]
pub(crate) struct Weights {
    pub repo: &'static str,
    pub revision: &'static str,
    pub quantization: &'static str,
    #[serde(skip)]
    pub dir: &'static str,
    pub files: &'static [WeightFile],
}

#[derive(Clone, Copy, Serialize)]
pub(crate) struct WeightFile {
    pub name: &'static str,
    pub size: u64,
    pub sha256: &'static str,
}

impl Weights {
    pub fn size(&self) -> u64 {
        self.files.iter().map(|file| file.size).sum()
    }

    pub fn dir(&self, cache: &Cache) -> PathBuf {
        cache.models.join(self.dir)
    }

    fn stamps(&self, cache: &Cache) -> Result<Option<Vec<Stamp>>> {
        let dir = self.dir(cache);
        match cache::metadata(&dir)? {
            None => return Ok(None),
            Some(info) => ensure!(
                info.is_dir() && !cache::is_link(&info),
                "{} must be a real directory. Move it aside and retry.",
                dir.display()
            ),
        }
        self.files
            .iter()
            .map(|file| {
                cache::regular(&dir.join(file.name))?
                    .filter(|info| info.len() == file.size)
                    .map(|info| Stamp::new(file.sha256, &info))
                    .transpose()
            })
            .collect()
    }

    pub fn state(&self, cache: &Cache) -> Result<State> {
        let Some(now) = self.stamps(cache)? else {
            return Ok(if self.cached(cache)? {
                State::Unverified
            } else {
                State::Missing
            });
        };
        let path = self.dir(cache).join("verified.json");
        let known = cache::regular(&path)?.is_some_and(|info| info.len() <= 4096)
            && fs::read(path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Vec<Stamp>>(&bytes).ok())
                .is_some_and(|stored| stored == now);
        Ok(if known {
            State::Verified
        } else {
            State::Unverified
        })
    }

    pub fn cached(&self, cache: &Cache) -> Result<bool> {
        Ok(cache::metadata(&self.dir(cache))?.is_some())
    }

    pub fn verify(&self, cache: &Cache) -> Result<bool> {
        for file in self.files {
            if !self
                .artifact(file, "", "")
                .verify(&self.dir(cache).join(file.name))?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn artifact<'a>(&self, file: &WeightFile, name: &'a str, url: &'a str) -> Artifact<'a> {
        Artifact {
            name,
            url,
            size: file.size,
            sha256: file.sha256,
        }
    }

    pub async fn ensure(
        &self,
        alias: &str,
        cache: &Cache,
        downloads: &Downloader,
        force: bool,
    ) -> Result<PathBuf> {
        let dir = self.dir(cache);
        if !force && self.state(cache)? == State::Verified {
            return Ok(dir);
        }
        for file in self.files {
            let name = format!("{alias} for MLX ({})", file.name);
            let url = format!(
                "{}/{}/resolve/{}/{}",
                downloads.network.model_base, self.repo, self.revision, file.name
            );
            let artifact = self.artifact(file, &name, &url);
            let path = dir.join(file.name);
            if artifact.verify(&path)? {
                continue;
            }
            ensure!(
                !downloads.offline,
                "{name} is missing or failed verification. Run `mistl lm pull {alias} --device mlx` online."
            );
            cache::make_dir(&dir, false)?;
            downloads.fetch(cache, &artifact, &path).await?;
        }
        let stamps = self
            .stamps(cache)?
            .context("Model disappeared. Run mistl lm pull again.")?;
        cache::atomic_write(&dir.join("verified.json"), &serde_json::to_vec(&stamps)?)?;
        Ok(dir)
    }

    pub fn remove(&self, cache: &Cache) -> Result<()> {
        cache::remove(&self.dir(cache))?;
        for file in self.files {
            cache::remove(&cache.downloads.join(format!("{}.partial", file.sha256)))?;
        }
        Ok(())
    }
}

fn command(
    dir: &Path,
    model: &Path,
    record: &Record,
    options: &EngineArgs,
    device: &str,
) -> Result<Command> {
    options.total_context()?;
    let mut command = engine::isolated(&dir.join(PYTHON), dir)?;
    // Isolated, without site (no .pth files) and without writing bytecode into
    // the verified tree.
    command
        .args(["-I", "-S", "-B", "-c", SCRIPT])
        .arg(dir.join("site"))
        .arg(model)
        .args([
            &record.model,
            &options.ctx.to_string(),
            &options.parallel.unwrap_or(1).to_string(),
            device,
        ])
        .env("MISTLM_API_KEY", &record.api_key);
    Ok(command)
}

/// Succeeds only once the model is on the GPU and the server answers.
pub(crate) async fn start(
    dir: &Path,
    model: &Path,
    record: &Record,
    cache: &Cache,
    options: &EngineArgs,
    client: &Client,
) -> Result<(Process, Endpoint, Option<Offload>)> {
    start_on("gpu", dir, model, record, cache, options, client).await
}

async fn start_on(
    device: &str,
    dir: &Path,
    model: &Path,
    record: &Record,
    cache: &Cache,
    options: &EngineArgs,
    client: &Client,
) -> Result<(Process, Endpoint, Option<Offload>)> {
    let command = command(dir, model, record, options, device)?;
    let log = cache.logs.join(format!("{}.mlx-engine.log", record.id));
    let (process, endpoint) = engine::launch(command, &log, record, client).await?;
    let offload = parse_state(&engine::head(&log)?)
        .context("The MLX engine did not report what it runs on")?;
    Ok((process, endpoint, Some(offload)))
}

fn parse_state(log: &str) -> Option<Offload> {
    #[derive(serde::Deserialize)]
    struct Loaded {
        gpu: String,
        layers: u32,
        bytes: u64,
    }
    let line = log.lines().find_map(|l| l.strip_prefix("mistl-mlx: "))?;
    let state: Loaded = serde_json::from_str(line).ok()?;
    Some(Offload {
        gpu: crate::clean(&state.gpu),
        layers: state.layers,
        // MLX has one memory for the CPU and the GPU and never splits a model.
        total_layers: state.layers,
        vram_mib: state.bytes >> 20,
    })
}

/// `uv pip compile` of mlx-lm for CPython 3.13 on macOS 15 arm64.
const WHEELS: &[Wheel] = &[
    Wheel {
        path: "5e/b1/9530d6bee606979d54501adcc767d958a38929827f11a524b0d93429d2ad/annotated_doc-0.0.7-py3-none-any.whl",
        size: 5286,
        sha256: "6bc31bbbec6dfaaedc1676dbc11dbda96fe22a2b5c400e9ebad113fec44a9dc6",
    },
    Wheel {
        path: "99/91/8acff4f5e50511b911bbccb72b8628a49c68ce14148cd9f6431094859a90/annotated_types-0.8.0-py3-none-any.whl",
        size: 13427,
        sha256: "f072f4d804ea359e4eaf198b1af7a8b0943881a87f31bb764f8bf219bb9419e0",
    },
    Wheel {
        path: "a9/16/7757fb84c819accc7d7e9af5291b261e4abb8627ee040f99e7d35ef2457a/anyio-4.16.0-py3-none-any.whl",
        size: 134521,
        sha256: "c66ae634e0b8228396b801741beb3294326d4b6102f7bba4041c0dfb58c29026",
    },
    Wheel {
        path: "31/7d/164b7ffc8624fe9efb4221bf9af485d5c1e41b9ae118045d2b6dc5457d8b/click-8.5.1-py3-none-any.whl",
        size: 126163,
        sha256: "8bb5376d2006950386f8c6427613334a2acadc5f559cb80e638d00b4df957e37",
    },
    Wheel {
        path: "98/67/9a25620cfe8714d1cbc824dfa137726f51c3f96907d03481d59dc4b9a826/filelock-4.7.0-py3-none-any.whl",
        size: 250968,
        sha256: "4683ff145006a0a568ae9ebcacedab5b7c36974ff1852beb8d24eb543b68769b",
    },
    Wheel {
        path: "6c/c0/a98505f18594f1bce828bb159cec0fcf9860562f1a2c85913409fc8f3d9e/fsspec-2026.9.0-py3-none-any.whl",
        size: 221738,
        sha256: "8dd6e646e99ea382bd85f97a45e6b526a442d79423a7dc673f1e2756d05fcb5f",
    },
    Wheel {
        path: "04/4b/29cac41a4d98d144bf5f6d33995617b185d14b22401f75ca86f384e87ff1/h11-0.16.0-py3-none-any.whl",
        size: 37515,
        sha256: "63cf8bbe7522de3bf65932fda1d9c2772064ffb3dae62d55932da54b31cb6c86",
    },
    Wheel {
        path: "9a/81/e58d9a7790b05d6a8cbcc542780ebef1683595b67a7be077454693d609e8/hf_xet-1.8.2-cp38-abi3-macosx_11_0_arm64.whl",
        size: 3721200,
        sha256: "64917f32e5e92494afec745d5cdaddf0cd9a3dbb7939eeb1b223c5a5e108457e",
    },
    Wheel {
        path: "3a/99/f09b0debe5548a1c72bda118309d664b281d463670d7afc54094e21784ab/httpcore2-2.18.1-py3-none-any.whl",
        size: 87299,
        sha256: "7efa2a2bb6ee1c499859276252e65083b7ac434f9781a96c9a6d7178b9eec252",
    },
    Wheel {
        path: "ec/bc/be583006efe6a5bd50d64d3bbbea90d2bd42a5541868eda4d13359e17d18/httpx2-2.18.1-py3-none-any.whl",
        size: 99428,
        sha256: "72412b3d2491b60287ed0d261b197e3b1b884212a2054925cc486a8f3d878372",
    },
    Wheel {
        path: "3f/46/7eaf352186f0255785a32016ea418f1f8a835b660a91c2cf14af70474ed5/huggingface_hub-2.8.0-py3-none-any.whl",
        size: 874943,
        sha256: "e70940e7dda7b2c49d5bfe521d380501322ba9b96c33745318ffd902793c5ad6",
    },
    Wheel {
        path: "30/a7/caf58945e4b58d65a2e1600a58874c054186ed409c4ea39de423a0862dcb/idna-3.22-py3-none-any.whl",
        size: 70668,
        sha256: "31a31af1332d71003834bba75d6ace36b5c68932a27e803d745d3fb0e78988e4",
    },
    Wheel {
        path: "62/a1/3d680cbfd5f4b8f15abc1d571870c5fc3e594bb582bc3b64ea099db13e56/jinja2-3.1.6-py3-none-any.whl",
        size: 134899,
        sha256: "85ece4451f492d0c13c5dd7c13a64681a86afae63a5f347908daf103ce6d2f67",
    },
    Wheel {
        path: "28/7c/0dde179082c3e9ebb5b6fb12bdf2542686477859c0fb8614c40edbe97cd6/kernels-0.19.3-cp310-abi3-macosx_11_0_arm64.whl",
        size: 2283067,
        sha256: "8f2bcbc0bae608f8b768fbccf95c5ecdb083c13fc5146a83d3df6f2a08048b38",
    },
    Wheel {
        path: "18/9e/fe8e0e95757f448e97099819bdfcd0efeea28b85abb4944c13fa9165fe16/markdown_it_py-4.4.0-py3-none-any.whl",
        size: 100181,
        sha256: "54aabf22be5c222fb6267aa11bed4c616658c7cee1ba0dc9bd87a1e3258395ad",
    },
    Wheel {
        path: "ca/e0/4030bea613677e333c8a2c901fd405055f657f9d06acba5b7357984b6ef7/markupsafe-3.0.4-cp313-cp313-macosx_11_0_arm64.whl",
        size: 12061,
        sha256: "73e77980c7207854f00fc4e71fb1626868d5740ab4012623d55c7a99ad122a72",
    },
    Wheel {
        path: "b3/38/89ba8ad64ae25be8de66a6d463314cf1eb366222074cfda9ee839c56a4b4/mdurl-0.1.2-py3-none-any.whl",
        size: 9979,
        sha256: "84008a41e51615a49fc9966191ff91509e3c40b939176e643fd50a5c2196b8f8",
    },
    Wheel {
        path: "2d/96/d333b83d04c31046d49d9e1f915c9da76eb264b8e4205bd36d428d09421f/mlx-0.32.2-cp313-cp313-macosx_15_0_arm64.whl",
        size: 619418,
        sha256: "daebf84dfb857d70e87b1b98189a057e691e99a4a2b9f6f64cadebad917f8964",
    },
    Wheel {
        path: "d1/4f/000eefdeb41388782b47e7f39904cf2d9e7e49a60df5e172097c358dba8e/mlx_lm-0.32.2-py3-none-any.whl",
        size: 546040,
        sha256: "5c0991248cfff5872503d74f466d2532dd8cb7fb3670cb9be7a06d7305dadc04",
    },
    Wheel {
        path: "79/ec/34f37376e26d537fadffb99af3a760d6545e37f5e1a30a552baadf237fc5/mlx_metal-0.32.2-py3-none-macosx_15_0_arm64.whl",
        size: 42512323,
        sha256: "55a369250d220b2cf10213a87a2ac1b1a420608c5b35b1df4e7147ac8e32f121",
    },
    Wheel {
        path: "03/bd/a1a721ab8da5632c811caf56b7735646a440eddbbf6e57817ae1a900c9c9/numpy-2.5.5-cp313-cp313-macosx_14_0_arm64.whl",
        size: 5508218,
        sha256: "e0cf407a83118faf0463ade48a4533982f1737c7c58aac29e08855f7d9ad2977",
    },
    Wheel {
        path: "ba/7b/5504f91c9c2733f693d7759e50ede5d27119d4da7e5836c46d3b5ff81d56/packaging-26.4-py3-none-any.whl",
        size: 140049,
        sha256: "81383611a09c1bc0b08b76e0fd5829d7c6824c65b27a6aee339da133f4233ea2",
    },
    Wheel {
        path: "ec/5e/92e4f253cdc5a3c5ff1ddddef8342294480e75d7fd36cf3b0329ee21fa67/protobuf-7.37.1-cp310-abi3-macosx_10_9_universal2.whl",
        size: 486514,
        sha256: "e68478a816f168492354ee05fea56fd114ecf3d19014a9e8bd2afb15ecb82713",
    },
    Wheel {
        path: "8a/8c/824a686c4ba815ddb0722f9e66272088bccd4e1ae1d2f7015375e4a4fc7f/pydantic-2.14.4-py3-none-any.whl",
        size: 494865,
        sha256: "653a2ad9f6d8858529c77c72717d0ea991d6c6837fe683246b2f4b2bbfc3fadc",
    },
    Wheel {
        path: "6f/8a/53d7448d3e0c3fd8fb30621ef493e5340d6779f80cba2d515fc81915f96e/pydantic_core-2.50.5-cp313-cp313-macosx_11_0_arm64.whl",
        size: 2110593,
        sha256: "639a51931869c0594d8723b2f529c547db1aa33dc9571d001dc205d896170c08",
    },
    Wheel {
        path: "71/46/17f022dd3e953bf20a04a028a21ec746d942f8d2af30fa0f124fa0e6a684/pygments-2.21.0-py3-none-any.whl",
        size: 1250147,
        sha256: "2363c69b61c4a97c838da3b130dcd6468f4848992b21a82f2a63ec34377137d9",
    },
    Wheel {
        path: "8b/87/1a880870af3b20046734a240d26cef63c8233c4decbed3cdcc8d04314004/pyyaml-6.0.5-cp313-cp313-macosx_11_0_arm64.whl",
        size: 180512,
        sha256: "a4b16f83777eef76db37cc56ff6a00db7a9fd140e3b3eac8e3c10ba8bde7fe9b",
    },
    Wheel {
        path: "bc/f9/f535dddfb2b57a6cc7ec83b702e14256d8f7b2609a0e47d094a057ac1e34/regex-2026.12.19-cp313-cp313-macosx_11_0_arm64.whl",
        size: 300999,
        sha256: "46967511ce88502a10748162b8802afe8a2910ebf0b013079a173e71c3c5c4f8",
    },
    Wheel {
        path: "82/3b/64d4899d73f91ba49a8c18a8ff3f0ea8f1c1d75481760df8c68ef5235bf5/rich-15.0.0-py3-none-any.whl",
        size: 310654,
        sha256: "33bd4ef74232fb73fe9279a257718407f169c09b78a87ad3d296f548e27de0bb",
    },
    Wheel {
        path: "f5/b1/fa7c600e7dceae12e9606c7578cbc9ff1e1ed55844883ee5c92205e86226/safetensors-0.8.0-cp310-abi3-macosx_11_0_arm64.whl",
        size: 484562,
        sha256: "c80201d22cbf405b80647a60ada77bba06c8fba2da2743ba1e89cdcc39a81f25",
    },
    Wheel {
        path: "4e/86/7ccc32fa2059e6d9217e31fe6d502dcb24a5760013f850292f59b85dc115/sentencepiece-0.2.3-cp313-cp313-macosx_11_0_arm64.whl",
        size: 1426935,
        sha256: "80fe42d6ecd3860ee43327de31687f222af8e93f7d66e248d241cf9a0466eb73",
    },
    Wheel {
        path: "e0/f9/0595336914c5619e5f28a1fb793285925a8cd4b432c9da0a987836c7f822/shellingham-1.5.4-py2.py3-none-any.whl",
        size: 9755,
        sha256: "7ecfff8f2fd72616f7481040475a65b2bf8af90a56c89140852d1120324e8686",
    },
    Wheel {
        path: "b2/72/01e49f032bb346e5aaf06c10c74fe8aeec847173adbadd66eb7c53054bf2/tokenizers-0.23.3-cp310-abi3-macosx_11_0_arm64.whl",
        size: 3101381,
        sha256: "68649e97d5b43c44c031d8d848874a6eecae8f8fe40ea989aa777a5a83aca716",
    },
    Wheel {
        path: "c3/49/6b0a22e69c844c0b18cb66c206bdd791693d0cf845badc5f84e6448f2192/tomlkit-0.15.3-py3-none-any.whl",
        size: 55467,
        sha256: "a83ce6de3b648e68dd9b50aabadad749ba823eb58b1d026f3c0a283c4767a9c1",
    },
    Wheel {
        path: "62/3b/1be88874b4a3ba59026e1eb28bf3a1e9b56641162e86cbfd38baeb3282d9/tqdm-4.70.2-py3-none-any.whl",
        size: 80326,
        sha256: "5420da0446299e28e4ffacbf567e78f76c304202c830ce2d8333284137ec592e",
    },
    Wheel {
        path: "07/b3/ddfec4c96dec0665e71b5d3df9137959e934888d392fa491532b90e8ba12/transformers-5.27.1-py3-none-any.whl",
        size: 14024846,
        sha256: "fa82934c056b7cbec8f5db14b2a9ed6ea80ca9e61594f35e434ce208ed5f3ca8",
    },
    Wheel {
        path: "51/e9/3a7820be2bb0fe53b6bc9c3be26d3d1158004e4c3ab953aa6840b955b1e9/truststore-0.10.5-py3-none-any.whl",
        size: 19017,
        sha256: "9aaaedaefaf06d8b206278cf8b5012bc897f485a874503501e12d776df78951c",
    },
    Wheel {
        path: "0b/83/931bcfca2b987c78713060d24dcd017f39584588d0a6e0caafff037a4089/typer-0.29.5-py3-none-any.whl",
        size: 124255,
        sha256: "4faa8363dddaf3637e17aa3c172ae6d8e036da07cf8956d405e9acaff78d737b",
    },
    Wheel {
        path: "49/d3/b8441a820a491ddfc024b0b0cf0393375b75ea13866d9c66727e54c2fc80/typing_extensions-4.16.0-py3-none-any.whl",
        size: 45571,
        sha256: "481caa481374e813c1b176ada14e97f1f67a4539ce9cfeb3f350d78d6370c2e8",
    },
    Wheel {
        path: "de/0c/ea2544850a7c135e15033a5c7a8e7211136184b7ae63e2239d557c2b3019/typing_inspection-0.4.5-py3-none-any.whl",
        size: 14874,
        sha256: "bc210535442b39e1bf2805e0c7a17dfd6a4ace760c84c7f7d16245d23a6b1c39",
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        catalog::MODELS,
        download,
        gpu::{Backend, Choice},
        session::Kind,
    };
    use serde_json::{Value, json};
    use std::collections::BTreeSet;

    fn options(ctx: u32, parallel: Option<u32>) -> EngineArgs {
        EngineArgs {
            ctx,
            threads: None,
            device: Choice::Mlx,
            parallel,
            queue: None,
            queue_wait: None,
        }
    }

    fn record() -> Record {
        Record {
            id: cache::random_id(),
            model: "qwen3:0.6b".into(),
            kind: Kind::Chat,
            port: 0,
            api_key: cache::random_id(),
            started: 0,
            device: Backend::Mlx,
            offload: None,
            note: None,
            parallel: None,
        }
    }

    #[test]
    fn pins_are_complete_and_distinct() {
        let names: BTreeSet<_> = wheels().map(|wheel| wheel.asset).collect();
        assert_eq!(names.len(), WHEELS.len());
        for part in ["mlx-", "mlx_metal-", "mlx_lm-"] {
            assert!(names.iter().any(|name| name.starts_with(part)), "{part}");
        }
        for wheel in WHEELS {
            assert!(wheel.asset().ends_with("-any.whl") || wheel.asset().contains("-macosx_"));
            assert!(plain(wheel.path) && wheel.size > 0 && wheel.sha256.len() == 64);
            assert_eq!(url(wheel.asset()), format!("{WHEEL_BASE}/{}", wheel.path));
        }
        assert!(url("cpython-3+1.tar.gz").ends_with("/cpython-3%2B1.tar.gz"));
        let dirs: BTreeSet<_> = MODELS.iter().map(|m| m.mlx.unwrap().dir).collect();
        assert_eq!(dirs.len(), MODELS.len());
        for model in MODELS {
            let weights = model.mlx.unwrap();
            assert_eq!(weights.revision.len(), 40);
            // The RAM estimate is made from the GGUF file.
            assert!(weights.size() < model.size, "{}", model.alias());
        }
    }

    #[test]
    fn needs_macos_15() {
        for good in ["15.0", "15.7.3", "26.1", "27"] {
            require_macos(good).unwrap();
        }
        for bad in ["14.7", "13.0.1", "", "unknown"] {
            assert!(require_macos(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_hostile_archive_names() {
        let dir = cache::test_dir();
        for name in ["../x", "a/../x", "/x", "a//x", "./x", "a\\x", "C:x", ""] {
            assert!(add(&dir.0, name, 1, &b"x"[..], &mut 9).is_err(), "{name}");
        }
        add(&dir.0, "a/b", 1, &b"x"[..], &mut 9).unwrap();
        // Never overwrites, and keeps to the declared and the total size.
        assert!(add(&dir.0, "a/b", 1, &b"x"[..], &mut 9).is_err());
        assert!(add(&dir.0, "a/c", 1, &b"xy"[..], &mut 9).is_err());
        assert!(add(&dir.0, "a/d", 2, &b"xy"[..], &mut 1).is_err());
        assert!(unused("bin/pip3") && unused("lib/python3.13/site-packages/pip/x.py"));
        assert!(!unused("bin/python3.13") && !unused("lib/python3.13/json/decoder.py"));
    }

    #[test]
    fn tree_rejects_changed_missing_and_extra_files() {
        let dir = cache::test_dir();
        for name in [PYTHON, "site/a.py", "site/b/c.py"] {
            add(&dir.0, name, 1, &b"x"[..], &mut 9).unwrap();
        }
        let expected = tree_digest(&dir.0, 9).unwrap();
        verify_tree(&dir.0, &expected, 9).unwrap();
        assert!(verify_tree(&dir.0, &expected, 2).is_err());
        let fails = || assert!(verify_tree(&dir.0, &expected, 99).is_err());
        let extra = dir.0.join("site/b/json.py");
        fs::write(&extra, "x").unwrap();
        fails();
        fs::remove_file(&extra).unwrap();
        fs::write(dir.0.join("site/a.py"), "y").unwrap();
        fails();
        fs::write(dir.0.join("site/a.py"), "x").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("a.py", &extra).unwrap();
            fails();
            fs::remove_file(&extra).unwrap();
        }
        verify_tree(&dir.0, &expected, 9).unwrap();
        fs::remove_file(dir.0.join("site/b/c.py")).unwrap();
        fails();
    }

    #[tokio::test]
    async fn weights_are_checked_before_use_and_removed_together() {
        // SHA-256 of "a" and "b".
        const FILES: &[WeightFile] = &[
            WeightFile {
                name: "config.json",
                size: 1,
                sha256: "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb",
            },
            WeightFile {
                name: "model.safetensors",
                size: 1,
                sha256: "3e23e8160039594a33894f6564e1b1348bbd7a0088d42c4acb73eeaed59c009d",
            },
        ];
        let weights = Weights {
            repo: "test/model",
            revision: "main",
            quantization: "none",
            dir: "test-mlx",
            files: FILES,
        };
        let root = cache::test_dir();
        let cache = Cache::open(&root.0).unwrap();
        let offline = Downloader::new(true, download::Network::default()).unwrap();
        assert!(weights.state(&cache).unwrap() == State::Missing);
        let error = weights.ensure("test:1", &cache, &offline, false).await;
        assert!(error.unwrap_err().to_string().contains("--device mlx"));
        assert!(weights.state(&cache).unwrap() == State::Missing);

        let dir = weights.dir(&cache);
        cache::make_dir(&dir, false).unwrap();
        fs::write(dir.join("config.json"), "a").unwrap();
        // Incomplete.
        assert!(weights.state(&cache).unwrap() == State::Unverified);
        assert!(!weights.verify(&cache).unwrap());
        fs::write(dir.join("model.safetensors"), "b").unwrap();
        assert!(weights.state(&cache).unwrap() == State::Unverified);
        let found = weights.ensure("test:1", &cache, &offline, false).await;
        assert_eq!(found.unwrap(), dir);
        assert!(weights.state(&cache).unwrap() == State::Verified);

        fs::write(dir.join("model.safetensors"), "changed").unwrap();
        assert!(weights.state(&cache).unwrap() == State::Unverified);
        assert!(
            weights
                .ensure("test:1", &cache, &offline, false)
                .await
                .is_err()
        );
        weights.remove(&cache).unwrap();
        assert!(weights.state(&cache).unwrap() == State::Missing);
    }

    /// A shell script in place of Python: checks what it is given, then says
    /// what mlx_server.py says.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn starts_isolated_and_reports_the_gpu() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let root = cache::test_dir();
        let cache = Cache::open(&root.0).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = socket.read(&mut [0; 4096]).await;
                let body = r#"{"data":[{"id":"qwen3:0.6b"}]}"#;
                let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}", body.len()).as_bytes()).await;
            }
        });
        let client = engine::local_client().unwrap();
        let run = async |name: &str, script: String| {
            let dir = cache.engines.join(name);
            let size = script.len() as u64;
            add(&dir, PYTHON, size, script.as_bytes(), &mut 9999).unwrap();
            let options = options(4096, Some(2));
            let model = Path::new("weights");
            start(&dir, model, &record(), &cache, &options, &client).await
        };
        let state = r#"mistl-mlx: {"gpu": "Apple M9", "layers": 28, "bytes": 629145600}"#;
        let (_process, endpoint, offload) = run(
            "good",
            format!(
                "#!/bin/sh\n[ -z \"$HOME$PYTHONPATH\" ] && [ -n \"$MISTLM_API_KEY\" ] || exit 3\n[ \"$1 $2 $3 $4\" = '-I -S -B -c' ] || exit 4\nshift 6\n[ \"$*\" = 'weights qwen3:0.6b 4096 2 gpu' ] || exit 5\necho '{state}'\necho 'listening on http://127.0.0.1:{port}'\nexec /bin/sleep 60\n"
            ),
        )
        .await
        .unwrap();
        assert_eq!(endpoint.base_url, format!("http://127.0.0.1:{port}/v1"));
        let text = offload.unwrap().to_string();
        assert_eq!(text, "Apple M9, 28/28 layers, 600 MiB of its memory");

        let script = "#!/bin/sh\necho 'MLX found no Metal GPU it can use.'\nexit 1\n";
        let error = run("bad", script.into()).await.err().unwrap();
        let text = error.to_string();
        assert!(
            text.contains("MLX-LM server exited") && text.contains("no Metal GPU"),
            "{text}"
        );
    }

    #[test]
    #[ignore = "requires the pinned Python archive and wheels in MISTLM_TEST_MLX_ARCHIVES"]
    fn pinned_mlx_archives_match_the_tree_digest() {
        let base = std::env::var_os("MISTLM_TEST_MLX_ARCHIVES").expect("Set it");
        engine::extract_mlx_for_test(Path::new(&base));
    }

    /// The real server with a real model. Without variables this downloads the
    /// pinned engine and qwen3:0.6b (about 700 MB) and needs Apple Silicon with
    /// macOS 15. MISTLM_TEST_MLX_ENGINE (`python/` and `site/` with mlx[cpu])
    /// and MISTLM_TEST_MLX_MODEL check the same path on a CPU elsewhere.
    #[tokio::test]
    #[ignore = "needs Apple Silicon and a download, or the two variables"]
    async fn mlx_answers_and_keeps_to_its_limits() {
        let root = cache::test_dir();
        let cache = Cache::open(&root.0).unwrap();
        let client = engine::local_client().unwrap();
        let var = |name| std::env::var_os(name).map(PathBuf::from);
        let given = var("MISTLM_TEST_MLX_ENGINE").zip(var("MISTLM_TEST_MLX_MODEL"));
        let (device, dir, model) = match &given {
            Some((dir, model)) => ("cpu", dir.clone(), model.clone()),
            None => {
                let downloads = Downloader::new(false, download::Network::default()).unwrap();
                let (plan, model) = crate::prepare(&cache, &downloads, &MODELS[0], Choice::Mlx)
                    .await
                    .unwrap();
                ("gpu", plan.dir, model)
            }
        };
        let options = options(200, Some(2));
        let record = record();
        let (_process, endpoint, offload) =
            start_on(device, &dir, &model, &record, &cache, &options, &client)
                .await
                .unwrap();
        eprintln!("Running on {}.", offload.unwrap());
        let url = format!("{}/chat/completions", endpoint.base_url);
        let ask = async |key: &str, body: Value| {
            let request = client.post(&url).bearer_auth(key).json(&body);
            let response = request.send().await.unwrap();
            let status = response.status().as_u16();
            (status, response.json::<Value>().await.unwrap())
        };
        let message = |text: &str| json!([{"role": "user", "content": text}]);
        let question = message("What is 17 + 26? Answer with the number only.");
        let key = &record.api_key;

        assert_eq!(ask("wrong", json!({"messages": question})).await.0, 401);
        // Names neither another model nor files to load.
        let body = json!({"model": "other/model", "adapters": "x", "draft_model": "y",
            "temperature": 0, "messages": question});
        let (status, value) = ask(key, body).await;
        assert_eq!(
            (status, &value["model"]),
            (200, &json!("qwen3:0.6b")),
            "{value}"
        );
        let answer = value["choices"][0]["message"]["content"].as_str().unwrap();
        eprintln!("{answer}");
        if given.is_none() {
            assert!(answer.contains("43"), "{answer}");
        }
        // Two at once; neither may pass its context.
        let long = || {
            json!({"temperature": 0, "logit_bias": {"151645": -100, "151643": -100},
                "messages": message("Count from 1 to 1000.")})
        };
        for (status, value) in <[_; 2]>::from(tokio::join!(ask(key, long()), ask(key, long()))) {
            assert_eq!(status, 200, "{value}");
            assert_eq!(value["choices"][0]["finish_reason"], "length");
            assert_eq!(value["usage"]["total_tokens"], 200);
        }
        let (status, value) = ask(key, json!({"messages": message(&"word ".repeat(300))})).await;
        assert_eq!(status, 400);
        let error = value["error"].as_str().unwrap();
        assert!(
            error.contains("exceeds the available context size"),
            "{error}"
        );
        let image = json!([{"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": "http://127.0.0.1:1/x"}}]}]);
        assert_eq!(ask(key, json!({"messages": image})).await.0, 400);

        let body = json!({"stream": true, "stream_options": {"include_usage": true},
            "max_tokens": 20, "messages": question});
        let request = client.post(&url).bearer_auth(key).json(&body);
        let text = request.send().await.unwrap().text().await.unwrap();
        assert!(text.contains("\"predicted_per_second\"") && text.contains("data: [DONE]"));
        let timings = text.lines().rfind(|line| line.contains("timings")).unwrap();
        eprintln!("{timings}");
    }
}
