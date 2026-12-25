//! Reads models that Ollama has already downloaded, without running Ollama and
//! without changing its files.
//!
//! `ollama:NAME[:TAG]` names one. Its manifest gives the size and SHA-256 of
//! the GGUF; the file is hashed before its first use like any other model, and
//! only our own stamp is written, to the mistlm cache.

use crate::catalog::Model;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

pub(crate) const PREFIX: &str = "ollama:";
const MAX_MANIFEST_BYTES: u64 = 1 << 20;
const MODEL_LAYER: &str = "application/vnd.ollama.image.model";
const ADAPTER_LAYER: &str = "application/vnd.ollama.image.adapter";
const NOTE: &str = "Reusing Ollama's file. Its template, system prompt and parameters from Ollama are not applied, so answers can differ from Ollama's.";

/// `[HOST/][NAMESPACE/]MODEL[:TAG]` as Ollama reads it.
#[derive(Debug, PartialEq, Eq)]
struct Name {
    host: String,
    namespace: String,
    model: String,
    tag: String,
}

impl Name {
    fn parse(text: &str) -> Result<Self> {
        let (path, tag) = match text.rsplit_once(':') {
            // The colon of `host:port/model` is not a tag.
            Some((path, tag)) if !tag.contains('/') => (path, tag),
            _ => (text, "latest"),
        };
        let parts: Vec<_> = path.split('/').collect();
        let (host, namespace, model) = match parts[..] {
            [model] => ("registry.ollama.ai", "library", model),
            [namespace, model] => ("registry.ollama.ai", namespace, model),
            [host, namespace, model] => (host, namespace, model),
            _ => bail!("Invalid Ollama model name {text:?}."),
        };
        // These become directory names, so nothing may leave the store.
        let valid = |part: &str| {
            part.len() <= 128
                && part.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        };
        ensure!(
            [host, namespace, model, tag].into_iter().all(valid),
            "Invalid Ollama model name {text:?}. Use the name `ollama ls` shows."
        );
        Ok(Self {
            host: host.into(),
            namespace: namespace.into(),
            model: model.into(),
            tag: tag.into(),
        })
    }

    /// The model without its tag, as `ollama ls` shows it.
    fn short(&self) -> String {
        match (self.host.as_str(), self.namespace.as_str()) {
            ("registry.ollama.ai", "library") => self.model.clone(),
            ("registry.ollama.ai", namespace) => format!("{namespace}/{}", self.model),
            (host, namespace) => format!("{host}/{namespace}/{}", self.model),
        }
    }

    fn alias(&self) -> String {
        format!("{PREFIX}{}:{}", self.short(), self.tag)
    }

    fn manifest(&self, store: &Path) -> PathBuf {
        store
            .join("manifests")
            .join(&self.host)
            .join(&self.namespace)
            .join(&self.model)
            .join(&self.tag)
    }
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(default)]
    layers: Vec<Layer>,
}

#[derive(Deserialize)]
struct Layer {
    #[serde(rename = "mediaType")]
    media_type: String,
    digest: String,
    size: u64,
}

impl Manifest {
    fn read(path: &Path) -> Result<Option<Self>> {
        let info = match fs::metadata(path) {
            Ok(info) => info,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error).with_context(|| format!("Reading {}", path.display())),
        };
        ensure!(
            info.is_file() && info.len() <= MAX_MANIFEST_BYTES,
            "{} is not an Ollama manifest.",
            path.display()
        );
        let bytes = fs::read(path).with_context(|| format!("Reading {}", path.display()))?;
        serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| format!("Reading the Ollama manifest {}", path.display()))
    }

    /// The SHA-256 and size of the only GGUF.
    fn gguf(&self) -> Result<(&str, u64)> {
        ensure!(
            !self.layers.iter().any(|l| l.media_type == ADAPTER_LAYER),
            "it uses an adapter, and without it the answers would come from another model"
        );
        let mut files = self.layers.iter().filter(|l| l.media_type == MODEL_LAYER);
        let layer = match (files.next(), files.next()) {
            (Some(layer), None) => layer,
            (None, _) => bail!("it has no GGUF file here (a cloud model or another format)"),
            _ => bail!("it is split into several files"),
        };
        let sha256 = layer
            .digest
            .strip_prefix("sha256:")
            .filter(|hex| {
                hex.len() == 64
                    && hex
                        .bytes()
                        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            })
            .context("its manifest has no valid SHA-256")?;
        Ok((sha256, layer.size))
    }
}

/// Where Ollama keeps its models: `OLLAMA_MODELS`, or else the directory of
/// this user and that of the Linux service.
fn stores() -> Result<Vec<PathBuf>> {
    if let Some(path) = env::var_os("OLLAMA_MODELS").filter(|path| !path.is_empty()) {
        return Ok(vec![std::path::absolute(path)?]);
    }
    let mut stores: Vec<_> = directories::BaseDirs::new()
        .map(|dirs| dirs.home_dir().join(".ollama").join("models"))
        .into_iter()
        .collect();
    if cfg!(target_os = "linux") {
        stores.push("/usr/share/ollama/.ollama/models".into());
    }
    Ok(stores)
}

/// The full name of `ollama:NAME`, without looking for the model.
pub(crate) fn alias(query: &str) -> Option<Result<String>> {
    let name = query.strip_prefix(PREFIX)?;
    Some(Name::parse(name).map(|name| name.alias()))
}

pub(crate) fn find(query: &str) -> Result<Model> {
    find_in(query, &stores()?)
}

fn find_in(query: &str, stores: &[PathBuf]) -> Result<Model> {
    let name = Name::parse(query.strip_prefix(PREFIX).unwrap_or(query))?;
    let mut failure = None;
    for store in stores {
        let manifest = match Manifest::read(&name.manifest(store)) {
            Ok(Some(manifest)) => manifest,
            Ok(None) => continue,
            Err(error) => {
                failure = Some(error);
                continue;
            }
        };
        let alias = name.alias();
        let (sha256, size) = manifest.gguf().with_context(|| {
            format!("mistl lm cannot run {alias} from Ollama's files. {VIA_API}")
        })?;
        return Ok(Model {
            name: leak(format!("{PREFIX}{}", name.short())),
            tag: leak(name.tag),
            repo: "local Ollama store",
            revision: "-",
            file: leak(format!("sha256-{sha256}")),
            size,
            sha256: leak(sha256.into()),
            license: "see `ollama show NAME --license`",
            publisher: "unknown (added with Ollama)",
            note: NOTE,
            published: "unknown",
            local: Some(Box::leak(
                store
                    .join("blobs")
                    .join(format!("sha256-{sha256}"))
                    .into_boxed_path(),
            )),
        });
    }
    let searched = stores
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let missing = format!(
        "Ollama has no model {:?} here (searched {searched}). `mistl lm ls --ollama` lists what can be found; set OLLAMA_MODELS if the models are elsewhere.",
        format!("{}:{}", name.short(), name.tag)
    );
    match failure {
        Some(error) if denied(&error) => Err(error.context(DENIED)),
        Some(error) => Err(error.context(missing)),
        None => bail!(missing),
    }
}

pub(crate) const VIA_API: &str = "Ollama itself can still serve it: add http://127.0.0.1:11434/v1 as a connection in mistl's AI settings.";
const DENIED: &str = "Your user may not read the models of the Ollama service. Add http://127.0.0.1:11434/v1 as a connection in mistl's AI settings instead, or get read access to its models directory";

fn denied(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
}

/// One process looks up one model, so this stays small.
fn leak(text: String) -> &'static str {
    text.leak()
}

#[derive(Debug, Serialize)]
pub(crate) struct Listed {
    pub model: String,
    pub size: Option<u64>,
    /// Why `mistl lm` cannot run it.
    pub unusable: Option<String>,
}

pub(crate) fn list() -> Result<Vec<Listed>> {
    list_in(&stores()?)
}

fn list_in(stores: &[PathBuf]) -> Result<Vec<Listed>> {
    let mut found: Vec<Listed> = Vec::new();
    for store in stores {
        let mut paths = vec![store.join("manifests")];
        // manifests/HOST/NAMESPACE/MODEL/TAG
        for _ in 0..4 {
            let mut next = Vec::new();
            for path in paths {
                next.extend(children(&path)?);
            }
            paths = next;
        }
        for path in paths {
            let parts: Vec<_> = path
                .iter()
                .rev()
                .take(4)
                .filter_map(|part| part.to_str())
                .collect();
            let [tag, model, namespace, host] = parts[..] else {
                continue;
            };
            let Ok(name) = Name::parse(&format!("{host}/{namespace}/{model}:{tag}")) else {
                continue;
            };
            let alias = name.alias();
            // `find` uses the first store that has the model.
            if found.iter().any(|item| item.model == alias) {
                continue;
            }
            let result = Manifest::read(&path).and_then(|manifest| {
                let manifest = manifest.context("its manifest disappeared")?;
                manifest.gguf().map(|(_, size)| size)
            });
            found.push(Listed {
                model: alias,
                size: result.as_ref().ok().copied(),
                unusable: result.err().map(|error| format!("{error:#}")),
            });
        }
    }
    found.sort_by(|a, b| a.model.cmp(&b.model));
    Ok(found)
}

fn children(path: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Vec::new());
        }
        // One unreadable store must not hide the other.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            eprintln!("{} cannot be read. {DENIED}.", path.display());
            return Ok(Vec::new());
        }
        Err(error) => return Err(error).with_context(|| format!("Reading {}", path.display())),
    };
    entries
        .map(|entry| Ok(entry?.path()))
        .collect::<Result<_>>()
}

/// Our own directory for the stamp of a verified file.
pub(crate) fn stamp_dir(models: &Path, sha256: &str) -> PathBuf {
    models.join(format!("ollama-{sha256}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cache::{self, Cache},
        catalog::State,
        download::{Downloader, Network},
    };
    use sha2::{Digest, Sha256};

    fn add(store: &Path, path: &str, layers: &[(&str, &[u8])]) -> PathBuf {
        fs::create_dir_all(store.join("blobs")).unwrap();
        let mut list = Vec::new();
        let mut last = PathBuf::new();
        for (kind, bytes) in layers {
            let hash = hex::encode(Sha256::digest(bytes));
            last = store.join("blobs").join(format!("sha256-{hash}"));
            fs::write(&last, bytes).unwrap();
            list.push(serde_json::json!({
                "mediaType": format!("application/vnd.ollama.image.{kind}"),
                "digest": format!("sha256:{hash}"), "size": bytes.len(),
            }));
        }
        let manifest = store.join("manifests").join(path);
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::write(manifest, serde_json::json!({"layers": list}).to_string()).unwrap();
        last
    }

    #[test]
    fn names_follow_ollama_and_stay_in_the_store() {
        for (query, full) in [
            ("ollama:qwen3", "ollama:qwen3:latest"),
            ("ollama:qwen3:0.6b", "ollama:qwen3:0.6b"),
            ("ollama:me/tuned:v1", "ollama:me/tuned:v1"),
            ("ollama:hf.co/a/b:Q4_K_M", "ollama:hf.co/a/b:Q4_K_M"),
            ("ollama:registry.ollama.ai/library/a:b", "ollama:a:b"),
        ] {
            assert_eq!(alias(query).unwrap().unwrap(), full);
            assert_eq!(alias(full).unwrap().unwrap(), full);
        }
        assert!(alias("qwen3").is_none());
        for bad in [
            "", ":", "a:", "..", "../a", "a/../b", "a/b/c/d", "a:..", "a b", "a\\b", "/a", "-a",
            "a:b:c",
        ] {
            assert!(alias(&format!("ollama:{bad}")).unwrap().is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn reuses_a_model_without_touching_the_store() {
        let dir = cache::test_dir();
        let store = dir.0.join("store");
        let path = "registry.ollama.ai/library/tiny/latest";
        let blob = add(&store, path, &[("template", b"t"), ("model", b"GGUF one")]);
        let cache = Cache::open(&dir.0.join("cache")).unwrap();
        let offline = Downloader::new(true, Network::default()).unwrap();
        let stores = [dir.0.join("absent"), store.clone()];

        let model = find_in("ollama:tiny", &stores).unwrap();
        assert_eq!(model.alias(), "ollama:tiny:latest");
        assert!(model.state(&cache).unwrap() == State::Unverified);
        assert_eq!(model.ensure(&cache, &offline, false).await.unwrap(), blob);
        assert!(model.state(&cache).unwrap() == State::Verified);
        assert_eq!(fs::read_dir(store.join("blobs")).unwrap().count(), 2);

        // A file that no longer matches its name is neither used nor repaired.
        fs::write(&blob, b"GGUF two!").unwrap();
        let error = model.ensure(&cache, &offline, false).await.unwrap_err();
        assert!(error.to_string().contains("ollama pull"), "{error:#}");
        assert_eq!(fs::read(&blob).unwrap(), b"GGUF two!");
        fs::remove_file(&blob).unwrap();
        assert!(model.ensure(&cache, &offline, false).await.is_err());
        assert!(!blob.exists());
    }

    #[test]
    fn refuses_what_would_answer_differently_and_lists_the_reason() {
        let dir = cache::test_dir();
        let store = dir.0.clone();
        let library = |name: &str| format!("registry.ollama.ai/library/{name}/latest");
        add(&store, &library("good"), &[("model", b"GGUF")]);
        add(&store, &library("cloud"), &[("license", b"x")]);
        add(
            &store,
            &library("tuned"),
            &[("model", b"GGUF"), ("adapter", b"a")],
        );
        add(
            &store,
            &library("split"),
            &[("model", b"GGUF"), ("model", b"GGUF2")],
        );
        add(&store, "hf.co/a/b/Q4", &[("model", b"GGUF")]);
        let stores = [store.clone(), store];
        for name in ["cloud", "tuned", "split"] {
            let error = find_in(&format!("ollama:{name}"), &stores).err().unwrap();
            assert!(format!("{error:#}").contains("11434/v1"), "{error:#}");
        }
        assert!(find_in("ollama:absent", &stores).is_err());
        let list = list_in(&stores).unwrap();
        let usable: Vec<_> = list
            .iter()
            .filter(|item| item.unusable.is_none())
            .map(|item| item.model.as_str())
            .collect();
        assert_eq!(list.len(), 5);
        assert_eq!(usable, ["ollama:good:latest", "ollama:hf.co/a/b:Q4"]);
    }
}
