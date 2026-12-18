use crate::{
    Endpoint,
    cache::{self, Cache},
    catalog,
    gpu::{Backend, Offload},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(crate) const POLL: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Chat,
    Serve,
}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Chat => "chat",
            Self::Serve => "serve",
        })
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Record {
    pub id: String,
    pub model: String,
    pub kind: Kind,
    pub port: u16,
    pub api_key: String,
    pub started: u64,
    // Missing in records of older versions, which only used the CPU.
    #[serde(default)]
    pub device: Backend,
    #[serde(default)]
    pub offload: Option<Offload>,
    /// Why `auto` did not use a GPU.
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel: Option<u32>,
}

impl Record {
    pub fn device_text(&self) -> String {
        match &self.offload {
            Some(offload) => format!("{}: {offload}", self.device),
            None => self.device.to_string(),
        }
    }

    pub fn endpoint(&self) -> Endpoint {
        Endpoint {
            base_url: format!("http://127.0.0.1:{}/v1", self.port),
            api_key: self.api_key.clone(),
            model: self.model.clone(),
        }
    }
}

pub(crate) struct Owner {
    pub record: Record,
    files: Files,
    lock: Option<File>,
}

impl Owner {
    pub fn new(cache: &Cache, id: String, model: String, kind: Kind) -> Result<Self> {
        ensure!(cache::is_id(&id), "Invalid mistlm session ID");
        let files = Files::new(&cache.run, &id);
        let lock = cache::open_file(
            &files.lock,
            OpenOptions::new().read(true).write(true).create_new(true),
        )?;
        // `serve` polls this file and may hold the lock for an instant.
        for attempt in 0.. {
            match lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if attempt < 100 => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error).context("Locking the new session"),
            }
        }
        prune_logs(&cache.logs);
        Ok(Self {
            record: Record {
                id,
                model,
                kind,
                port: 0,
                api_key: cache::random_id(),
                started: catalog::now(),
                device: Backend::Cpu,
                offload: None,
                note: None,
                parallel: None,
            },
            files,
            lock: Some(lock),
        })
    }

    pub fn publish(&mut self, endpoint: &Endpoint) -> Result<()> {
        let url = reqwest::Url::parse(&endpoint.base_url)?;
        self.record.port = url
            .port()
            .context("Engine endpoint did not include a port")?;
        cache::atomic_write(&self.files.record, &serde_json::to_vec(&self.record)?)
    }

    pub fn stopping(&self) -> bool {
        self.files.stop.is_file()
    }

    /// Does not borrow the owner, which changes while the engine starts.
    pub fn wait_for_stop(&self) -> impl Future<Output = ()> + use<> {
        let stop = self.files.stop.clone();
        async move {
            while !stop.is_file() {
                tokio::time::sleep(POLL).await;
            }
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.files.record);
        let _ = fs::remove_file(&self.files.stop);
        if let Some(lock) = self.lock.take() {
            release(lock);
        }
        let _ = fs::remove_file(&self.files.lock);
    }
}

/// Closing the file is not enough: a child process that is just being started
/// holds a copy of it until its exec, and the lock with it.
fn release(lock: File) {
    let _ = lock.unlock();
}

struct Files {
    record: PathBuf,
    lock: PathBuf,
    stop: PathBuf,
}

impl Files {
    fn new(directory: &Path, id: &str) -> Self {
        Self {
            record: directory.join(format!("{id}.json")),
            lock: directory.join(format!("{id}.lock")),
            stop: directory.join(format!("{id}.stop")),
        }
    }

    fn open_lock(&self) -> Result<Option<File>> {
        match cache::open_file(&self.lock, OpenOptions::new().read(true).write(true)) {
            Ok(file) => Ok(Some(file)),
            Err(error) if missing(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn read(&self, id: &str) -> Result<Option<Record>> {
        let file = match cache::open_file(&self.record, OpenOptions::new().read(true)) {
            Ok(file) => file,
            Err(error) if missing(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(4097).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 4096, "Session record {id} is too large");
        let record: Record = serde_json::from_slice(&bytes).with_context(|| {
            format!("Reading session record {id}. Stop the active invocation and retry")
        })?;
        ensure!(
            record.id == id
                && record.port != 0
                && cache::is_id(&record.api_key)
                && catalog::resolve(&record.model).is_ok_and(|model| model.alias() == record.model),
            "Invalid session record {id}. Stop the active invocation and retry."
        );
        Ok(Some(record))
    }

    fn clear(&self) -> Result<()> {
        remove_if_present(&self.record)?;
        remove_if_present(&self.stop)
    }
}

fn missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("Removing {}", path.display())),
    }
}

/// Keep the newest logs; every session adds one or two.
fn prune_logs(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut logs: Vec<_> = entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "log"))
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    logs.sort();
    for (_, path) in logs.iter().rev().skip(20) {
        let _ = fs::remove_file(path);
    }
}

pub(crate) fn read(cache: &Cache, id: &str) -> Result<Option<Record>> {
    let files = Files::new(&cache.run, id);
    if running(cache, id)? {
        files.read(id)
    } else {
        Ok(None)
    }
}

pub(crate) fn running(cache: &Cache, id: &str) -> Result<bool> {
    let Some(lock) = Files::new(&cache.run, id).open_lock()? else {
        return Ok(false);
    };
    match lock.try_lock() {
        Ok(()) => {
            release(lock);
            Ok(false)
        }
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(error) => Err(error).context("Checking session lock"),
    }
}

/// Snapshot local session models without deleting stale entries or
/// creating files. Inspect locks, not just records: a starting owner can
/// hold its lock before its model record exists.
pub(crate) fn inspect_models(cache: &Cache) -> Result<std::collections::BTreeSet<String>> {
    let mut models = std::collections::BTreeSet::new();
    let entries = match fs::read_dir(&cache.run) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(models),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|extension| extension != "lock") {
            continue;
        }
        let Some(id) = path
            .file_stem()
            .and_then(|name| name.to_str())
            .filter(|id| cache::is_id(id))
        else {
            continue;
        };
        if running(cache, id)? {
            let record = Files::new(&cache.run, id)
                .read(id)?
                .context("An active mistlm session has no readable model record yet")?;
            models.insert(record.model);
        }
    }
    Ok(models)
}

pub(crate) fn scan(cache: &Cache) -> Result<(Vec<Record>, usize)> {
    let mut list = Vec::new();
    let mut stale = 0;
    for entry in fs::read_dir(&cache.run)? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(id) = path
            .file_stem()
            .and_then(|name| name.to_str())
            .filter(|id| cache::is_id(id))
        else {
            continue;
        };
        let files = Files::new(&cache.run, id);
        let lock = files.open_lock()?;
        match lock.as_ref().map(File::try_lock) {
            Some(Err(TryLockError::WouldBlock)) => list.extend(files.read(id)?),
            Some(Err(error)) => return Err(error).context("Checking session lock"),
            Some(Ok(())) | None => {
                stale += 1;
                files.clear()?;
                if let Some(lock) = lock {
                    release(lock);
                }
                remove_if_present(&files.lock)?;
            }
        }
    }
    list.sort_by(|a, b| (a.started, &a.id).cmp(&(b.started, &b.id)));
    Ok((list, stale))
}

pub(crate) fn request_stop(cache: &Cache, id: &str) -> Result<()> {
    let files = Files::new(&cache.run, id);
    if let Err(error) = cache::new_file(&files.stop)
        && error
            .downcast_ref::<io::Error>()
            .is_none_or(|err| err.kind() != io::ErrorKind::AlreadyExists)
    {
        return Err(error).context("Requesting session stop");
    }
    Ok(())
}

pub(crate) async fn stop(cache: &Cache, alias: Option<&str>) -> Result<Vec<Record>> {
    let (mut records, _) = scan(cache)?;
    records.retain(|record| alias.is_none_or(|alias| record.model == alias));
    for record in &records {
        request_stop(cache, &record.id)?;
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    for record in &records {
        while running(cache, &record.id)? {
            if Instant::now() >= deadline {
                bail!(
                    "{} session {} did not stop within 15 seconds. Check the logs or close the owning mistl invocation.",
                    record.model,
                    record.id
                );
            }
            tokio::time::sleep(POLL).await;
        }
        remove_if_present(&Files::new(&cache.run, &record.id).stop)?;
    }
    Ok(records)
}

pub(crate) enum Signal {
    Interrupt,
    Terminate,
}

pub(crate) struct Signals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
    #[cfg(unix)]
    hup: tokio::signal::unix::Signal,
    #[cfg(windows)]
    interrupt: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
}

impl Signals {
    pub fn new() -> Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                interrupt: signal(SignalKind::interrupt())?,
                term: signal(SignalKind::terminate())?,
                hup: signal(SignalKind::hangup())?,
            })
        }
        #[cfg(windows)]
        {
            use tokio::signal::windows::{ctrl_break, ctrl_c};
            Ok(Self {
                interrupt: ctrl_c()?,
                ctrl_break: ctrl_break()?,
            })
        }
        #[cfg(not(any(unix, windows)))]
        Ok(Self {})
    }

    pub async fn next(&mut self) -> Signal {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.interrupt.recv() => Signal::Interrupt,
                _ = self.term.recv() => Signal::Terminate,
                _ = self.hup.recv() => Signal::Terminate,
            }
        }
        #[cfg(windows)]
        {
            tokio::select! {
                _ = self.interrupt.recv() => Signal::Interrupt,
                _ = self.ctrl_break.recv() => Signal::Terminate,
            }
        }
        #[cfg(not(any(unix, windows)))]
        std::future::pending().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(cache: &Cache) -> Owner {
        let mut owner =
            Owner::new(cache, cache::random_id(), "qwen3:0.6b".into(), Kind::Serve).unwrap();
        owner
            .publish(&Endpoint {
                base_url: "http://127.0.0.1:20000/v1".into(),
                model: owner.record.model.clone(),
                api_key: owner.record.api_key.clone(),
            })
            .unwrap();
        owner
    }

    #[tokio::test]
    async fn stop_waits_for_owner_and_only_signals_selected_model() {
        let root = cache::test_dir();
        let cache = Cache::open(&root.0).unwrap();
        let owner = owner(&cache);
        let id = owner.record.id.clone();
        assert!(running(&cache, &id).unwrap());
        assert_eq!(scan(&cache).unwrap().0.len(), 1);
        assert!(stop(&cache, Some("qwen3:4b")).await.unwrap().is_empty());
        assert!(!owner.stopping());
        let owner_task = tokio::spawn(async move {
            for _ in 0..20 {
                if owner.stopping() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("Stop marker did not reach the session owner");
        });
        let (result, owner_result) = tokio::join!(stop(&cache, None), owner_task);
        owner_result.unwrap();
        assert_eq!(result.unwrap()[0].id, id);
        assert!(!running(&cache, &id).unwrap());
        assert!(scan(&cache).unwrap().0.is_empty());
        assert!(!Files::new(&cache.run, &id).stop.exists());
    }

    #[test]
    fn scans_and_removes_records_with_unheld_or_missing_locks() {
        let root = cache::test_dir();
        let cache = Cache::open(&root.0).unwrap();
        let mut owner = owner(&cache);
        let id = owner.record.id.clone();
        let files = Files::new(&cache.run, &id);
        request_stop(&cache, &id).unwrap();
        release(owner.lock.take().unwrap());
        let orphan = Files::new(&cache.run, &cache::random_id());
        fs::write(&orphan.record, b"stale, unreadable data").unwrap();
        let (items, stale) = scan(&cache).unwrap();
        assert!(items.is_empty());
        assert_eq!(stale, 2);
        assert!(
            !files.record.exists()
                && !files.lock.exists()
                && !files.stop.exists()
                && !orphan.record.exists()
        );
    }
}
