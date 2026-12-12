use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::time::{sleep, timeout};

use super::{Seed, bridge::Bridge};
use crate::{
    ai, child_process,
    daemon::AppState,
    vm::{host, sshkey},
    web::auth::ct_eq,
};

const HEAD_LIMIT: u64 = 32 * 1024;

#[derive(Default)]
struct Health {
    seen: Option<Instant>,
    failure: Option<(Instant, String)>,
}

#[derive(Clone, Default)]
pub(in crate::vm) struct Link(Arc<Mutex<Health>>);

impl Link {
    pub(super) fn seen(&self) {
        let mut health = self.0.lock().expect("forward health");
        health.seen = Some(Instant::now());
        health.failure = None;
    }

    fn failed(&self, message: String) {
        tracing::debug!("VM template forward: {message}");
        let mut health = self.0.lock().expect("forward health");
        let since = health.failure.as_ref().map_or_else(Instant::now, |f| f.0);
        health.failure = Some((since, message));
    }

    pub(super) fn status(&self) -> (&'static str, Option<String>) {
        let health = self.0.lock().expect("forward health");
        if health
            .seen
            .is_some_and(|at| at.elapsed() < Duration::from_secs(60))
        {
            return ("connected", None);
        }
        let error = health
            .failure
            .as_ref()
            .filter(|(at, _)| at.elapsed() > Duration::from_secs(300))
            .map(|(_, message)| message.clone());
        ("connecting", error)
    }
}

fn matching_key(scan: &str, fingerprint: &str) -> Option<String> {
    scan.lines().find_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        fields.next()?;
        if fields.next()? != "ssh-ed25519" {
            return None;
        }
        let blob = fields.next()?;
        let bytes = STANDARD.decode(blob).ok()?;
        let hash = STANDARD_NO_PAD.encode(Sha256::digest(bytes));
        (fingerprint == format!("SHA256:{hash}")).then(|| format!("ssh-ed25519 {blob}"))
    })
}

async fn pin(dir: &Path, id: &str, port: u16) -> Result<()> {
    // This known_hosts file is private to the forward. Never inherit a CLI TOFU entry.
    if !sshkey::export_known_hosts(dir, id)?.is_empty() {
        return Ok(());
    }
    let fingerprint = sshkey::host_fingerprint_from_serial(&dir.join("serial.log"))
        .or_else(|| sshkey::host_fingerprint_from_serial(&dir.join("serial.log.1")))
        .context("Waiting for the guest SSH fingerprint on the serial console")?;
    let mut scan =
        Command::new(host::find_ssh_tool("ssh-keyscan").context("ssh-keyscan was not found")?);
    child_process::prepare(&mut scan);
    scan.args([
        "-T",
        "5",
        "-t",
        "ed25519",
        "-p",
        &port.to_string(),
        "127.0.0.1",
    ])
    .stdin(Stdio::null())
    .stderr(Stdio::null());
    let output = timeout(Duration::from_secs(10), scan.output())
        .await
        .context("SSH key scan timed out")??;
    let key = matching_key(&String::from_utf8_lossy(&output.stdout), &fingerprint)
        .context("Waiting for an SSH host key matching the guest serial fingerprint")?;
    let alias = sshkey::host_key_alias(id);
    sshkey::merge_known_hosts(dir, id, &[format!("{alias} {key}")])
}

async fn connect(dir: &Path, port: u16, key: &Path, api: u16, bridge: u16) -> Result<()> {
    let id = dir
        .file_name()
        .and_then(|s| s.to_str())
        .context("invalid VM directory")?;
    pin(dir, id, port).await?;
    let known_hosts = sshkey::ssh_path_token(
        sshkey::known_hosts_path(dir)
            .to_str()
            .context("invalid SSH path")?,
    );
    let mut ssh = Command::new(host::find_ssh_tool("ssh").context("ssh was not found")?);
    child_process::prepare(&mut ssh);
    ssh.args(["-F", "none", "-N", "-p", &port.to_string(), "-i"])
        .arg(key)
        .args([
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "GlobalKnownHostsFile=none",
            "-o",
            "UpdateHostKeys=no",
            "-o",
            "HostKeyAlgorithms=ssh-ed25519",
            "-o",
            &format!("UserKnownHostsFile={known_hosts}"),
            "-o",
            &format!("HostKeyAlias={}", sshkey::host_key_alias(id)),
            "-o",
            "ExitOnForwardFailure=yes",
            "-o",
            "ServerAliveInterval=5",
            "-o",
            "ServerAliveCountMax=3",
            "-R",
            &format!("127.0.0.1:16478:127.0.0.1:{api}"),
            "-R",
            &format!("127.0.0.1:16479:127.0.0.1:{bridge}"),
            "mistl-fwd@127.0.0.1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let exit = ssh.status().await.context("running SSH forward")?;
    bail!("SSH forward exited with {exit}")
}

/// Whether a complete request head carries this VM's token, and only that.
/// Bare CR or LF is refused so that the API cannot read the head differently.
fn has_token(head: &[u8], token: &str) -> bool {
    let Some(head) = std::str::from_utf8(head)
        .ok()
        .and_then(|head| head.strip_suffix("\r\n\r\n"))
    else {
        return false;
    };
    let auth: Vec<_> = head
        .split("\r\n")
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value.trim())
        .collect();
    !head.replace("\r\n", "").contains(['\r', '\n'])
        && matches!(auth[..], [value] if value
            .strip_prefix("Bearer ")
            .is_some_and(|given| ct_eq(given.as_bytes(), token.as_bytes())))
}

/// Passes one request to the local API, which answers one per connection. The
/// API may serve local programs without a token, but not this VM: its token
/// limits it to one model.
async fn proxy(socket: TcpStream, token: &str) -> Result<()> {
    let mut socket = BufReader::new(socket);
    let mut head = Vec::new();
    let complete = timeout(Duration::from_secs(15), async {
        let mut limited = (&mut socket).take(HEAD_LIMIT);
        while !head.ends_with(b"\r\n\r\n") {
            if limited.read_until(b'\n', &mut head).await? == 0 {
                return anyhow::Ok(false);
            }
        }
        Ok(true)
    })
    .await??;
    if !complete || !has_token(&head, token) {
        let body = r#"{"error":{"message":"This VM's API token is required"}}"#;
        let answer = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(answer.as_bytes()).await?;
        return Ok(());
    }
    let Some(mut addr) = ai::api_addr().await else {
        return Ok(());
    };
    if addr.ip().is_unspecified() {
        addr.set_ip(if addr.is_ipv4() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        });
    }
    let mut upstream = TcpStream::connect(addr).await?;
    upstream.write_all(&head).await?;
    tokio::io::copy_bidirectional(&mut socket, &mut upstream).await?;
    Ok(())
}

async fn serve(
    dir: &Path,
    port: u16,
    key: &Path,
    token: &str,
    link: &Link,
    bridge: &Bridge,
) -> Result<()> {
    let api = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let http = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let ssh = connect(
        dir,
        port,
        key,
        api.local_addr()?.port(),
        http.local_addr()?.port(),
    );
    tokio::pin!(ssh);
    let mut clients = FuturesUnordered::new();
    loop {
        tokio::select! {
            result = &mut ssh => return result,
            incoming = api.accept(), if clients.len() < 128 => {
                clients.push(proxy(incoming?.0, token).boxed());
            }
            incoming = http.accept(), if clients.len() < 128 => {
                clients.push(bridge.handle(incoming?.0, link).boxed());
            }
            Some(result) = clients.next() => {
                if result.is_err() {
                    tracing::debug!("VM template connection closed");
                }
            }
        }
    }
}

pub(in crate::vm) async fn run(
    dir: PathBuf,
    port: u16,
    seed: Seed,
    link: Link,
    state: Arc<AppState>,
) {
    let token = seed.state.api_token.clone();
    let bridge = Bridge::new(dir.clone(), seed.state, state);
    let mut delay = 3;
    loop {
        let since = Instant::now();
        if let Err(error) = serve(&dir, port, &seed.key.private, &token, &link, &bridge).await {
            link.failed(error.to_string());
        }
        if since.elapsed() > Duration::from_secs(60) {
            delay = 3;
        }
        sleep(Duration::from_secs(delay)).await;
        delay = (delay * 2).min(15);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_serial_ed25519_key_can_be_pinned() {
        let key = b"\0\0\0\x0bssh-ed25519\0\0\0\x20abcdefghijklmnopqrstuvwxyz012345";
        let blob = STANDARD.encode(key);
        let fingerprint = format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(key)));
        let scan = format!("[127.0.0.1]:22 ssh-ed25519 {blob}\n");
        assert!(matching_key(&scan, "SHA256:wrong").is_none());
        assert!(matching_key(&scan.replace("ssh-ed25519", "ssh-rsa"), &fingerprint).is_none());
        assert_eq!(
            matching_key(&scan, &fingerprint),
            Some(format!("ssh-ed25519 {blob}"))
        );
    }

    #[test]
    fn api_requests_need_exactly_this_vms_token() {
        let ok = |headers: &str| {
            has_token(
                format!("GET /v1/models HTTP/1.1\r\n{headers}\r\n\r\n").as_bytes(),
                "mst_dummy",
            )
        };
        assert!(ok("Host: a\r\naUthorization: Bearer mst_dummy"));
        for headers in [
            "Host: a",
            "Authorization: Bearer mst_other",
            "Authorization: mst_dummy",
            "Authorization: Bearer mst_dummy\r\nAuthorization: Bearer mst_dummy",
            "X: \n\nAuthorization: Bearer mst_dummy",
            "X: \nAuthorization: Bearer mst_dummy",
        ] {
            assert!(!ok(headers), "{headers:?}");
        }
        assert!(!has_token(
            b"Authorization: Bearer mst_dummy\r\n\r\n",
            "mst_dummy"
        ));
    }

    #[test]
    fn forward_health_expires_and_only_reports_persistent_failures() {
        let link = Link::default();
        link.failed("waiting".into());
        assert_eq!(link.status(), ("connecting", None));
        link.0.lock().unwrap().failure.as_mut().unwrap().0 -= Duration::from_secs(301);
        link.failed("SSH failed".into());
        assert_eq!(link.status(), ("connecting", Some("SSH failed".into())));
        link.seen();
        assert_eq!(link.status(), ("connected", None));
        *link.0.lock().unwrap().seen.as_mut().unwrap() -= Duration::from_secs(61);
        assert_eq!(link.status(), ("connecting", None));
    }
}
