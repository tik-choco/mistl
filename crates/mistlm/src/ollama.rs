//! Reads models that Ollama has already downloaded, without running Ollama and
//! without changing its files.
//!
//! `ollama:NAME[:TAG]` names one. Its manifest gives the size and SHA-256 of
//! the GGUF; the file is hashed before its first use like any other model, and
//! only our own stamp is written, to the mistlm cache.

use crate::{
    cache::{self, Cache},
    catalog::{Model, State},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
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
        return Ok(model(&name, store, sha256, size));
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

fn model(name: &Name, store: &Path, sha256: &str, size: u64) -> Model {
    Model {
        name: leak(format!("{PREFIX}{}", name.short())),
        tag: leak(name.tag.clone()),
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
        mlx: None,
    }
}

pub(crate) const VIA_API: &str = "Ollama itself can still serve it: add http://127.0.0.1:11434/v1 as a connection in mistl's AI settings.";
const DENIED: &str = "Your user may not read the models of the Ollama service. Add http://127.0.0.1:11434/v1 as a connection in mistl's AI settings instead, or get read access to its models directory";

fn denied(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
}

/// One process looks up one model or lists them once, so this stays small.
fn leak(text: String) -> &'static str {
    text.leak()
}

/// What a look at a model's file tells without hashing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    /// Hashed before and unchanged since.
    Verified,
    /// Present with the right size; hashed before its first use.
    Unverified,
    Missing,
    SizeMismatch,
    /// The file or its manifest cannot be read.
    Unreadable,
    /// The manifest is damaged, or describes something `mistl lm` cannot run.
    Unsupported,
}

/// Checks a model's file without reading its contents. An error comes with
/// the status it stands for.
fn glance(path: &Path, size: u64) -> std::result::Result<(), (Status, anyhow::Error)> {
    let unreadable = |error| (Status::Unreadable, error);
    let Some(info) = cache::regular(path).map_err(unreadable)? else {
        return Err((
            Status::Missing,
            anyhow::anyhow!("its file is missing (removed, or never completely downloaded)"),
        ));
    };
    if info.len() != size {
        return Err((
            Status::SizeMismatch,
            anyhow::anyhow!("its file has {} bytes instead of {size}", info.len()),
        ));
    }
    cache::open_file(path, fs::OpenOptions::new().read(true))
        .map(drop)
        .map_err(unreadable)
}

/// Refuses a file that cannot be the right one, before anything is hashed.
pub(crate) fn check(alias: &str, path: &Path, size: u64) -> Result<()> {
    let name = alias.strip_prefix(PREFIX).unwrap_or(alias);
    glance(path, size).map_err(|(status, error)| {
        let advice = if status != Status::Unreadable {
            format!("Run `ollama pull {name}` to repair it.")
        } else if denied(&error) {
            format!("{DENIED}.")
        } else {
            VIA_API.into()
        };
        anyhow::anyhow!(
            "{alias} cannot be used: {error:#}. {advice}\n{}",
            path.display()
        )
    })
}

#[derive(Debug, Serialize)]
pub(crate) struct Listed {
    pub model: String,
    /// As the manifest gives it, also if the file differs.
    pub size: Option<u64>,
    pub status: Status,
    /// Why `mistl lm` cannot run it.
    pub unusable: Option<String>,
}

pub(crate) fn list(cache: &Cache) -> Result<Vec<Listed>> {
    list_in(&stores()?, cache)
}

fn list_in(stores: &[PathBuf], cache: &Cache) -> Result<Vec<Listed>> {
    let mut found = BTreeMap::new();
    // Models whose manifest could not be read; `find` then tries the next store.
    let mut failed = BTreeMap::new();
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
            if found.contains_key(&alias) {
                continue;
            }
            match Manifest::read(&path) {
                Ok(Some(manifest)) => {
                    found.insert(alias, describe(&name, store, &manifest, cache));
                }
                // Removed since the directory was read.
                Ok(None) => {}
                Err(error) => {
                    let status = if error.is::<io::Error>() {
                        Status::Unreadable
                    } else {
                        Status::Unsupported
                    };
                    failed.insert(alias.clone(), unusable(alias, None, status, &error));
                }
            }
        }
    }
    for (alias, item) in failed {
        found.entry(alias).or_insert(item);
    }
    Ok(found.into_values().collect())
}

fn unusable(model: String, size: Option<u64>, status: Status, error: &anyhow::Error) -> Listed {
    Listed {
        model,
        size,
        status,
        unusable: Some(format!("{error:#}")),
    }
}

fn describe(name: &Name, store: &Path, manifest: &Manifest, cache: &Cache) -> Listed {
    let alias = name.alias();
    let (sha256, size) = match manifest.gguf() {
        Ok(file) => file,
        Err(error) => return unusable(alias, None, Status::Unsupported, &error),
    };
    let model = model(name, store, sha256, size);
    if let Err((status, error)) = glance(&model.path(cache), size) {
        return unusable(alias, Some(size), status, &error);
    }
    // An unreadable stamp only means that the file is hashed again.
    let status = match model.state(cache) {
        Ok(State::Verified) => Status::Verified,
        _ => Status::Unverified,
    };
    Listed {
        model: alias,
        size: Some(size),
        status,
        unusable: None,
    }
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
        download::{Downloader, Network},
        gpu::{Backend, Choice},
    };
    use sha2::{Digest, Sha256};
    use std::sync::atomic::Ordering;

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
        let store = dir.0.join("store");
        let cache = Cache::open(&dir.0.join("cache")).unwrap();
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
        let list = list_in(&stores, &cache).unwrap();
        let usable: Vec<_> = list
            .iter()
            .filter(|item| item.unusable.is_none())
            .map(|item| item.model.as_str())
            .collect();
        assert_eq!(list.len(), 5);
        assert_eq!(usable, ["ollama:good:latest", "ollama:hf.co/a/b:Q4"]);
    }

    /// One model for each thing that can be wrong with its file.
    fn broken_store(store: &Path) -> Vec<(&'static str, Status, PathBuf)> {
        let blob = |name: &str| {
            let path = format!("registry.ollama.ai/library/{name}/latest");
            add(
                store,
                &path,
                &[("model", format!("GGUF {name}").as_bytes())],
            )
        };
        let missing = blob("missing");
        fs::remove_file(&missing).unwrap();
        let short = blob("short");
        fs::write(&short, b"GG").unwrap();
        let folder = blob("folder");
        fs::remove_file(&folder).unwrap();
        fs::create_dir(&folder).unwrap();
        #[allow(unused_mut)]
        let mut all = vec![
            ("missing", Status::Missing, missing),
            ("short", Status::SizeMismatch, short),
            ("folder", Status::Unreadable, folder),
        ];
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = blob("locked");
            fs::set_permissions(&locked, fs::Permissions::from_mode(0)).unwrap();
            // root reads it all the same
            if fs::File::open(&locked).is_err() {
                all.push(("locked", Status::Unreadable, locked));
            }
        }
        all
    }

    #[tokio::test]
    async fn the_list_checks_files_but_does_not_hash_them() {
        let dir = cache::test_dir();
        let store = dir.0.join("store");
        let cache = Cache::open(&dir.0.join("cache")).unwrap();
        let library = |name: &str| format!("registry.ollama.ai/library/{name}/latest");
        let broken = broken_store(&store);
        add(&store, &library("good"), &[("model", b"GGUF good")]);
        // The right size with other content: only the full check can tell.
        let altered = add(&store, &library("altered"), &[("model", b"GGUF one")]);
        fs::write(&altered, b"GGUF two").unwrap();
        add(&store, &library("damaged"), &[]);
        fs::write(store.join("manifests").join(library("damaged")), b"{").unwrap();

        let stores = [store];
        let status = |name: &str| {
            let alias = format!("ollama:{name}:latest");
            let list = list_in(&stores, &cache).unwrap();
            let item = list.into_iter().find(|item| item.model == alias).unwrap();
            let usable = matches!(item.status, Status::Verified | Status::Unverified);
            assert_eq!(item.unusable.is_none(), usable, "{item:?}");
            item.status
        };
        for (name, expected, _) in &broken {
            assert_eq!(status(name), *expected, "{name}");
        }
        assert_eq!(status("damaged"), Status::Unsupported);
        assert_eq!(status("altered"), Status::Unverified);
        assert_eq!(status("good"), Status::Unverified);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let manifest = stores[0].join("manifests").join(library("damaged"));
            fs::set_permissions(&manifest, fs::Permissions::from_mode(0)).unwrap();
            if fs::File::open(&manifest).is_err() {
                assert_eq!(status("damaged"), Status::Unreadable);
            }
        }
        assert_eq!(fs::read_dir(&cache.models).unwrap().count(), 0);

        let offline = Downloader::new(true, Network::default()).unwrap();
        let good = find_in("ollama:good", &stores).unwrap();
        good.ensure(&cache, &offline, false).await.unwrap();
        assert_eq!(status("good"), Status::Verified);
        let altered = find_in("ollama:altered", &stores).unwrap();
        let error = altered.ensure(&cache, &offline, false).await.unwrap_err();
        assert!(error.to_string().contains("SHA-256"), "{error:#}");
        assert_eq!(status("altered"), Status::Unverified);
    }

    #[test]
    fn a_damaged_manifest_does_not_hide_the_next_store() {
        let dir = cache::test_dir();
        let cache = Cache::open(&dir.0.join("cache")).unwrap();
        let stores = [dir.0.join("first"), dir.0.join("second")];
        let path = "registry.ollama.ai/library/twice/latest";
        for store in &stores {
            add(store, path, &[("model", b"GGUF")]);
        }
        fs::write(stores[0].join("manifests").join(path), b"{").unwrap();
        assert!(find_in("ollama:twice", &stores).is_ok());
        let list = list_in(&stores, &cache).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].status, Status::Unverified);
    }

    #[tokio::test]
    async fn an_unusable_file_is_refused_before_any_engine_download() {
        let dir = cache::test_dir();
        let store = dir.0.join("store");
        let cache = Cache::open(&dir.0.join("cache")).unwrap();
        let broken = broken_store(&store);
        let library = |name: &str| format!("registry.ollama.ai/library/{name}/latest");
        let altered = add(&store, &library("altered"), &[("model", b"GGUF one")]);
        fs::write(&altered, b"GGUF two").unwrap();
        let good = add(&store, &library("good"), &[("model", b"GGUF good")]);
        let stores = [store];
        let (downloads, requests) = crate::download::refusing();

        for (name, path, reason) in broken
            .iter()
            .map(|(name, _, path)| (*name, path, "cannot be used"))
            .chain([("altered", &altered, "SHA-256")])
        {
            let model = find_in(&format!("ollama:{name}"), &stores).unwrap();
            for choice in [Choice::Auto, Choice::Cpu] {
                let error = crate::prepare(&cache, &downloads, &model, choice)
                    .await
                    .err()
                    .unwrap()
                    .to_string();
                assert!(error.contains(reason), "{name}: {error}");
                assert!(error.contains(path.to_str().unwrap()), "{name}: {error}");
            }
            assert_eq!(requests.load(Ordering::SeqCst), 0, "{name}");
        }
        for path in [&cache.engines, &cache.models, &cache.downloads] {
            assert_eq!(fs::read_dir(path).unwrap().count(), 0);
        }

        // The same call does ask for the engine once the model is verified.
        if crate::engine::pin(Backend::Cpu).is_ok() {
            let model = find_in("ollama:good", &stores).unwrap();
            let result = crate::prepare(&cache, &downloads, &model, Choice::Cpu).await;
            assert!(result.is_err());
            assert!(requests.load(Ordering::SeqCst) > 0);
            assert!(model.state(&cache).unwrap() == State::Verified);
            assert_eq!(fs::read(good).unwrap(), b"GGUF good");
        }
    }
}
