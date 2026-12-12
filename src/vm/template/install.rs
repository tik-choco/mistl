use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::{Client, Response, StatusCode};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Mutex;

use super::{LOCK, NODE_SHA256, NODE_VERSION};
use crate::{ai, statefile, vm::image::TempFile};

static DOWNLOAD: Mutex<()> = Mutex::const_new(());
static HTTP: LazyLock<reqwest::Result<Client>> = LazyLock::new(|| {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(300))
        .build()
});
static PACKAGES: LazyLock<HashSet<String>> = LazyLock::new(|| {
    let lock: Value = serde_json::from_str(LOCK).expect("embedded package lock");
    lock["packages"]
        .as_object()
        .expect("lock packages")
        .values()
        .filter_map(|p| p["resolved"].as_str().map(str::to_owned))
        .collect()
});

pub(super) fn npm_url(path: &str) -> Option<&'static str> {
    let lookup = |path: &str| {
        PACKAGES
            .get(&format!("https://registry.npmjs.org/{path}"))
            .map(String::as_str)
    };
    lookup(path).or_else(|| lookup(&ai::percent_decode(path)?))
}

pub(super) async fn fetch(url: &str) -> Result<Response> {
    let client = HTTP
        .as_ref()
        .map_err(|_| anyhow::anyhow!("cannot initialize HTTP client"))?;
    let response = client.get(url).send().await?;
    ensure!(response.status() == StatusCode::OK, "download failed");
    Ok(response)
}

// If a registry response is chunked, determine its length without buffering it in RAM.
pub(super) async fn spool(dir: &Path, mut response: Response) -> Result<File> {
    let (temp, file) = TempFile::beside(&dir.join("package"))?;
    let mut file = File::from_std(file);
    while let Some(chunk) = response.chunk().await? {
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    File::open(&temp.0).await.map_err(Into::into)
}

async fn verified(path: &Path) -> Result<Option<File>> {
    let mut file = match File::open(path).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut hash = Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    if hex::encode(hash.finalize()) != NODE_SHA256 {
        return Ok(None);
    }
    file.rewind().await?;
    Ok(Some(file))
}

pub(super) async fn node(dir: &Path) -> Result<File> {
    let _guard = DOWNLOAD.lock().await;
    let cache = dir.parent().context("missing VM root")?.join("templates");
    statefile::create_private_dir(&cache)?;
    let name = format!("node-{NODE_VERSION}-linux-x64.tar.xz");
    let path = cache.join(&name);
    if let Some(file) = verified(&path).await? {
        return Ok(file);
    }
    let mut response = fetch(&format!("https://nodejs.org/dist/{NODE_VERSION}/{name}")).await?;
    let (temp, file) = TempFile::beside(&path)?;
    let mut file = File::from_std(file);
    let mut size = 0;
    while let Some(chunk) = response.chunk().await? {
        size += chunk.len();
        ensure!(size <= 128 * 1024 * 1024, "Node.js archive too large");
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    let file = verified(&temp.0)
        .await?
        .context("Node.js checksum mismatch")?;
    statefile::replace_path(&temp.0, &path)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_lockfile_urls_are_allowed() {
        let path = "@agentclientprotocol/sdk/-/sdk-1.7.0.tgz";
        let url = format!("https://registry.npmjs.org/{path}");
        assert_eq!(npm_url(path), Some(url.as_str()));
        assert_eq!(npm_url(&path.replacen('/', "%2f", 1)), Some(url.as_str()));
        for invalid in [
            "@agentclientprotocol/sdk",
            "evil.org",
            "../x",
            "https://registry.npmjs.org/",
            "%zz",
            &format!("{path}?x"),
            &format!("{path}/.."),
            &path.replace("1.7.0", "2.0.0"),
        ] {
            assert_eq!(npm_url(invalid), None);
        }
    }
}
