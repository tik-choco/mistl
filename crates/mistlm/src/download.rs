use crate::cache::{self, Cache};
use anyhow::{Context, Result, bail};
use reqwest::{Client, StatusCode, header};
use std::{
    fs::{self, OpenOptions},
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(crate) struct Network {
    pub engine_base: String,
    pub model_base: String,
    pub https_only: bool,
    use_proxy: bool,
}

impl Default for Network {
    fn default() -> Self {
        Self {
            engine_base: "https://github.com/ggml-org/llama.cpp/releases/download".into(),
            model_base: "https://huggingface.co".into(),
            https_only: true,
            use_proxy: true,
        }
    }
}

pub(crate) struct Artifact<'a> {
    pub name: &'a str,
    pub url: &'a str,
    pub size: u64,
    pub sha256: &'a str,
}

impl Artifact<'_> {
    fn partial(&self, cache: &Cache) -> PathBuf {
        cache.downloads.join(format!("{}.partial", self.sha256))
    }

    pub fn remaining(&self, cache: &Cache) -> Result<u64> {
        let offset = cache::regular(&self.partial(cache))?.map_or(0, |info| info.len());
        Ok(self.size - if offset <= self.size { offset } else { 0 })
    }

    pub fn verify(&self, path: &Path) -> Result<bool> {
        Ok(
            cache::regular(path)?.is_some_and(|info| info.len() == self.size)
                && cache::digest(path)? == self.sha256,
        )
    }
}

pub(crate) struct Downloader {
    pub offline: bool,
    pub network: Network,
    client: Client,
}

enum Transfer {
    More,
    Restart,
    Retry(String),
    Invalid(String),
    Done,
}

impl Downloader {
    pub fn new(offline: bool, network: Network) -> Result<Self> {
        let mut builder = Client::builder()
            .https_only(network.https_only)
            .user_agent(concat!("mistlm/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(60));
        if !network.use_proxy {
            builder = builder.no_proxy();
        }
        let client = builder.build().context("Configuring HTTPS downloads")?;
        Ok(Self {
            offline,
            network,
            client,
        })
    }

    pub async fn reachable(&self, url: &str) -> Result<()> {
        if self.offline {
            bail!("Network checks are disabled in offline mode.");
        }
        self.client
            .head(url)
            .timeout(Duration::from_secs(8))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    pub async fn fetch(&self, cache: &Cache, artifact: &Artifact<'_>, dest: &Path) -> Result<()> {
        if self.offline {
            bail!(
                "{} is missing. Run `mistl lm pull <model>` online.",
                artifact.name
            );
        }
        let label = format!("the {} download", artifact.name);
        let _lock = cache::lock(
            &cache.downloads.join(format!("{}.lock", artifact.sha256)),
            &label,
        )
        .await?;
        if artifact.verify(dest)? {
            return Ok(());
        }

        let partial = artifact.partial(cache);
        let mut progress = Progress::new(artifact);
        let mut retries = 0;
        let mut failed_at = None;
        loop {
            let offset = cache::regular(&partial)?.map_or(0, |info| info.len());
            if offset > artifact.size {
                discard(&partial, artifact.name, "partial exceeds the pinned size")?;
            }
            if offset == artifact.size && cache::regular(&partial)?.is_some() {
                break;
            }
            match self
                .transfer(artifact, &partial, offset, &mut progress)
                .await?
            {
                Transfer::Done => break,
                Transfer::More => retries = 0,
                Transfer::Restart => {
                    fs::remove_file(&partial).context("Resetting a rejected download range")?;
                }
                Transfer::Invalid(reason) => discard(&partial, artifact.name, &reason)?,
                Transfer::Retry(reason) => {
                    // Only failures without progress count against the limit.
                    if failed_at != Some(offset) {
                        failed_at = Some(offset);
                        retries = 0;
                    }
                    retries += 1;
                    if retries == 3 {
                        bail!(
                            "Downloading {} failed ({reason}). The next run resumes the partial download.",
                            artifact.name
                        );
                    }
                    progress.finish_line();
                    eprintln!("Retrying {} ({reason}).", artifact.name);
                    tokio::time::sleep(Duration::from_millis(250 * retries)).await;
                }
            }
        }
        if !artifact.verify(&partial)? {
            discard(
                &partial,
                artifact.name,
                "size or SHA-256 did not match the pin",
            )?;
        }
        progress.show(artifact.size, true);
        fs::rename(&partial, dest).with_context(|| {
            format!(
                "Installing {} at {}. Check that the cache is writable and on one filesystem.",
                artifact.name,
                dest.display()
            )
        })?;
        Ok(())
    }

    async fn transfer(
        &self,
        artifact: &Artifact<'_>,
        partial: &Path,
        offset: u64,
        progress: &mut Progress<'_>,
    ) -> Result<Transfer> {
        let directory = partial.parent().context("Download directory is missing")?;
        check_space(directory, artifact, artifact.size - offset)?;

        let mut request = self
            .client
            .get(artifact.url)
            .header(header::ACCEPT_ENCODING, "identity");
        if offset != 0 {
            request = request.header(header::RANGE, format!("bytes={offset}-"));
        }
        let mut response = match request.send().await {
            Ok(response) => response,
            Err(error) => return Ok(Transfer::Retry(error.without_url().to_string())),
        };
        let status = response.status();
        let (start, end) = match status {
            StatusCode::OK => {
                if offset != 0 {
                    fs::remove_file(partial).context("Restarting a download from the beginning")?;
                    check_space(directory, artifact, artifact.size)?;
                }
                (0, artifact.size)
            }
            StatusCode::PARTIAL_CONTENT => {
                let range = response
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok());
                let Some(end) = range.and_then(|range| range_end(range, offset, artifact.size))
                else {
                    return Ok(Transfer::Invalid(
                        "server returned an invalid Content-Range".into(),
                    ));
                };
                (offset, end)
            }
            StatusCode::RANGE_NOT_SATISFIABLE if offset != 0 => return Ok(Transfer::Restart),
            status if status.is_server_error() || matches!(status.as_u16(), 408 | 429) => {
                return Ok(Transfer::Retry(format!("HTTP {status}")));
            }
            _ => bail!(
                "Downloading {} returned HTTP {status}. Check the network and update mistl if the error persists.",
                artifact.name
            ),
        };
        if response
            .content_length()
            .is_some_and(|size| size > end - start)
        {
            return Ok(Transfer::Invalid(
                "response exceeds the pinned size or requested range".into(),
            ));
        }
        let mut file = cache::open_file(
            partial,
            OpenOptions::new()
                .create(true)
                .write(true)
                .append(start != 0)
                .truncate(start == 0),
        )?;
        let mut position = start;
        progress.show(position, false);
        loop {
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(error) => return Ok(Transfer::Retry(error.without_url().to_string())),
            };
            if chunk.len() as u64 > end - position {
                return Ok(Transfer::Invalid(
                    "response exceeds the pinned size or requested range".into(),
                ));
            }
            file.write_all(&chunk).with_context(|| {
                format!("Writing {}. Check free cache space.", partial.display())
            })?;
            position += chunk.len() as u64;
            progress.show(position, false);
        }
        if position != end {
            return Ok(Transfer::Invalid(format!(
                "response ended at {position} bytes, expected {end}"
            )));
        }
        Ok(if end == artifact.size {
            Transfer::Done
        } else {
            Transfer::More
        })
    }
}

fn range_end(header: &str, offset: u64, size: u64) -> Option<u64> {
    let (range, total) = header.strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let (start, end) = (start.parse::<u64>().ok()?, end.parse::<u64>().ok()?);
    (start == offset && end >= start && end < size && total.parse::<u64>().ok()? == size)
        .then(|| end + 1)
}

fn discard(partial: &Path, name: &str, reason: &str) -> Result<()> {
    if cache::regular(partial)?.is_some() {
        fs::remove_file(partial).with_context(|| format!("Removing invalid partial for {name}"))?;
    }
    bail!(
        "Verification of {name} failed ({reason}). The partial download was discarded. Retry the pull."
    );
}

fn check_space(directory: &Path, artifact: &Artifact<'_>, required: u64) -> Result<()> {
    let available = cache::free_space(directory)?;
    if available < required {
        bail!(
            "{} needs {} of free cache space, but only {} is available. Free space or use --cache-dir.",
            artifact.name,
            cache::mib(required),
            cache::mib(available)
        );
    }
    Ok(())
}

struct Progress<'a> {
    name: &'a str,
    size: u64,
    tty: bool,
    last: Option<Instant>,
    active: bool,
}

impl<'a> Progress<'a> {
    fn new(artifact: &'a Artifact<'_>) -> Self {
        Self {
            name: artifact.name,
            size: artifact.size,
            tty: io::stderr().is_terminal(),
            last: None,
            active: false,
        }
    }

    fn show(&mut self, position: u64, done: bool) {
        let interval = if self.tty {
            Duration::from_millis(150)
        } else {
            Duration::from_secs(10)
        };
        if !done && self.last.is_some_and(|last| last.elapsed() < interval) {
            return;
        }
        self.last = Some(Instant::now());
        let mut stderr = io::stderr().lock();
        if self.tty {
            let _ = write!(stderr, "\r");
        }
        let percentage = position as f64 / self.size.max(1) as f64 * 100.0;
        let _ = write!(
            stderr,
            "Downloading {}  {:5.1}%  {} / {}   ",
            self.name,
            percentage,
            cache::mib(position),
            cache::mib(self.size)
        );
        self.active = self.tty && !done;
        if !self.active {
            let _ = writeln!(stderr);
        }
        let _ = stderr.flush();
    }

    fn finish_line(&mut self) {
        if self.active {
            let _ = writeln!(io::stderr());
            self.active = false;
        }
    }
}

impl Drop for Progress<'_> {
    fn drop(&mut self) {
        self.finish_line();
    }
}

/// A downloader whose servers are a loopback stand-in that answers every
/// request with 404, and the number of connections it received.
#[cfg(test)]
pub(crate) fn refusing() -> (Downloader, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::{
        io::{Read, Write},
        sync::{Arc, atomic},
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(atomic::AtomicUsize::new(0));
    let seen = count.clone();
    // Ends with the test process.
    std::thread::spawn(move || {
        for mut socket in listener.incoming().flatten() {
            seen.fetch_add(1, atomic::Ordering::SeqCst);
            let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = socket.read(&mut [0; 4096]);
            let _ = socket.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    let network = Network {
        engine_base: base.clone(),
        model_base: base,
        https_only: false,
        use_proxy: false,
    };
    (Downloader::new(false, network).unwrap(), count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::{
        io::{BufRead, BufReader, Read},
        net::{TcpListener, TcpStream},
        thread,
    };

    const CONTENT: &[u8] = b"verified artifact";

    fn server(responses: &[(&str, &[u8])]) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let responses: Vec<_> = responses
            .iter()
            .map(|(headers, body)| (headers.to_string(), body.to_vec()))
            .collect();
        let handle = thread::spawn(move || {
            responses
                .into_iter()
                .map(|(headers, body)| {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let mut socket = loop {
                        match listener.accept() {
                            Ok((socket, _)) => break socket,
                            Err(error)
                                if error.kind() == io::ErrorKind::WouldBlock
                                    && Instant::now() < deadline =>
                            {
                                thread::sleep(Duration::from_millis(5))
                            }
                            Err(error) => panic!("Accepting download request: {error}"),
                        }
                    };
                    // Windows sockets inherit the listener's non-blocking mode, which
                    // would make reads fail instead of waiting for the request.
                    socket.set_nonblocking(false).unwrap();
                    socket
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut reader = BufReader::new(&socket);
                    let mut request = String::new();
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                        request.push_str(&line);
                    }
                    write!(socket, "HTTP/1.1 {headers}\r\nConnection: close\r\n\r\n").unwrap();
                    socket.write_all(&body).unwrap();
                    request.to_ascii_lowercase()
                })
                .collect()
        });
        (base, handle)
    }

    async fn exercise(
        responses: &[(&str, &[u8])],
        prefix: &[u8],
        offline: bool,
    ) -> (Result<Vec<u8>>, Option<Vec<u8>>, Vec<String>) {
        let dir = cache::test_dir();
        let cache = Cache::open(&dir.0).unwrap();
        let (base, handle) = server(responses);
        let url = format!("{base}/artifact");
        let sha = hex::encode(Sha256::digest(CONTENT));
        let partial = cache.downloads.join(format!("{sha}.partial"));
        if !prefix.is_empty() {
            fs::write(&partial, prefix).unwrap();
        }
        let downloader = Downloader::new(
            offline,
            Network {
                engine_base: base.clone(),
                model_base: base,
                https_only: false,
                use_proxy: false,
            },
        )
        .unwrap();
        let artifact = Artifact {
            name: "test",
            url: &url,
            size: CONTENT.len() as u64,
            sha256: &sha,
        };
        let dest = cache.models.join("artifact");
        let result = downloader
            .fetch(&cache, &artifact, &dest)
            .await
            .and_then(|()| Ok(fs::read(dest)?));
        (result, fs::read(partial).ok(), handle.join().unwrap())
    }

    #[test]
    fn server_waits_for_a_request_that_arrives_after_the_connection() {
        let (base, handle) = server(&[("200 OK", CONTENT)]);
        let mut client = TcpStream::connect(base.strip_prefix("http://").unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        for part in ["GET /artifact HTTP/1.1\r\n", "Host: test\r\n\r\n"] {
            // Long enough for the server to accept and start reading first.
            thread::sleep(Duration::from_millis(100));
            client.write_all(part.as_bytes()).unwrap();
        }
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert!(response.ends_with(CONTENT));
        assert_eq!(
            handle.join().unwrap(),
            ["get /artifact http/1.1\r\nhost: test\r\n"]
        );
    }

    #[tokio::test]
    async fn resumes_checked_ranges_and_handles_full_responses() {
        let (result, partial, requests) = exercise(
            &[
                (
                    "206 Partial Content\r\nContent-Range: bytes 4-8/17",
                    &CONTENT[4..9],
                ),
                (
                    "206 Partial Content\r\nContent-Range: bytes 9-16/17",
                    &CONTENT[9..],
                ),
            ],
            &CONTENT[..4],
            false,
        )
        .await;
        assert_eq!(result.unwrap(), CONTENT);
        assert!(partial.is_none());
        assert!(requests[0].contains("range: bytes=4-"));
        assert!(requests[1].contains("range: bytes=9-"));
        let (result, _, requests) = exercise(&[("200 OK", CONTENT)], b"wrong", false).await;
        assert!(requests[0].contains("range: bytes=5-"));
        assert_eq!(result.unwrap(), CONTENT);
    }

    #[tokio::test]
    async fn restarts_after_416_and_rejects_bad_content_range() {
        let (result, _, requests) = exercise(
            &[("416 Range Not Satisfiable", b""), ("200 OK", CONTENT)],
            b"old",
            false,
        )
        .await;
        assert_eq!(result.unwrap(), CONTENT);
        assert!(requests[0].contains("range: bytes=3-"));
        assert!(!requests[1].contains("range: bytes="));
        let (result, partial, _) = exercise(
            &[(
                "206 Partial Content\r\nContent-Range: bytes 0-16/17",
                CONTENT,
            )],
            b"old",
            false,
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("Content-Range"));
        assert!(partial.is_none());
    }

    #[tokio::test]
    async fn discards_wrong_hash_oversized_and_cleanly_truncated_responses() {
        for (body, message) in [
            (&b"invalid! artifact"[..], "SHA-256"),
            (&b"verified artifact!"[..], "exceeds"),
            (&CONTENT[..8], "ended"),
        ] {
            let (result, partial, _) = exercise(&[("200 OK", body)], b"", false).await;
            assert!(result.unwrap_err().to_string().contains(message));
            assert!(partial.is_none());
        }
    }

    #[tokio::test]
    async fn keeps_partial_on_transport_failure() {
        let (result, partial, _) = exercise(
            &[
                ("200 OK\r\nContent-Length: 17", &CONTENT[..4]),
                ("503 Unavailable", b""),
                ("503 Unavailable", b""),
            ],
            b"",
            false,
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("next run resumes"));
        assert_eq!(partial.unwrap(), &CONTENT[..4]);
        let (result, partial, requests) = exercise(&[], &CONTENT[..4], true).await;
        assert!(result.unwrap_err().to_string().contains("online"));
        assert_eq!(partial.unwrap(), &CONTENT[..4]);
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn offline_reachability_check_opens_no_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let network = Network {
            https_only: false,
            use_proxy: false,
            ..Network::default()
        };
        let downloader = Downloader::new(true, network).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        assert!(downloader.reachable(&url).await.is_err());
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[tokio::test]
    async fn offline_does_not_attempt_to_download() {
        let dir = cache::test_dir();
        let cache = Cache::open(&dir.0).unwrap();
        let downloader = Downloader::new(true, Network::default()).unwrap();
        let artifact = Artifact {
            name: "test",
            url: "invalid-url",
            size: CONTENT.len() as u64,
            sha256: "",
        };
        let result = downloader
            .fetch(&cache, &artifact, &cache.models.join("artifact"))
            .await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("pull <model>` online")
        );
        assert_eq!(fs::read_dir(cache.downloads).unwrap().count(), 0);
    }
}
