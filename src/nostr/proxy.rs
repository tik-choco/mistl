//! Outgoing TCP connections to external relays, through a proxy when the
//! environment names one.
//!
//! `HTTPS_PROXY` (for `wss:`), `HTTP_PROXY` (for `ws:`), `ALL_PROXY` and
//! `NO_PROXY` are read as curl and reqwest do, with the same rules as mistlib's
//! own signaling connections (0.8.0-beta.10 and later; it does not export them).
//! The proxy resolves the relay's name, so local DNS may be unavailable.
//! Loopback relays are always reached directly.

use std::error::Error as StdError;
use std::net::IpAddr;

use anyhow::{Context, Result, anyhow, bail};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::connect::proxy::{SocksV5, Tunnel};
use hyper_util::client::proxy::matcher::Matcher;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::http::Uri;
use tower_service::Service;

type BoxError = Box<dyn StdError + Send + Sync>;

/// Opens a TCP connection to `host:port`; `host` has no IPv6 brackets.
/// `secure` selects `HTTPS_PROXY` over `HTTP_PROXY`. TLS with the relay is up
/// to the caller.
pub(super) async fn connect(
    proxies: &Matcher,
    secure: bool,
    host: &str,
    port: u16,
) -> Result<TcpStream> {
    if is_loopback(host) {
        return Ok(TcpStream::connect((host, port)).await?);
    }
    let scheme = if secure { "https" } else { "http" };
    let target: Uri = if host.contains(':') {
        format!("{scheme}://[{host}]:{port}")
    } else {
        format!("{scheme}://{host}:{port}")
    }
    .parse()
    .context("invalid upstream address")?;
    let Some(proxy) = proxies.intercept(&target) else {
        return Ok(TcpStream::connect((host, port)).await?);
    };

    let mut tcp = HttpConnector::new();
    tcp.enforce_http(false);
    let stream = match proxy.uri().scheme_str() {
        Some("http") => {
            let mut tunnel = Tunnel::new(proxy.uri().clone(), tcp);
            if let Some(auth) = proxy.basic_auth() {
                tunnel = tunnel.with_auth(auth.clone());
            }
            tunnel.call(target).await.map_err(BoxError::from)
        }
        Some("socks5" | "socks5h") => {
            let mut socks = SocksV5::new(proxy.uri().clone(), tcp);
            if let Some((user, password)) = proxy.raw_auth() {
                socks = socks.with_auth(user.into(), password.into());
            }
            socks.call(target).await.map_err(BoxError::from)
        }
        _ => bail!(
            "proxy {}: only http://, socks5:// and socks5h:// proxies are supported",
            proxy.uri()
        ),
    };
    // The matcher has moved any credentials out of the URI.
    stream
        .map(|stream| stream.into_inner())
        .map_err(|error| anyhow!(error).context(format!("proxy {}", proxy.uri())))
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use base64::Engine;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    /// Not a real account: only the fake proxies in these tests see it.
    const DUMMY_LOGIN: &str = "dummy-user:dummy-password";

    /// A CONNECT proxy that sends every tunnel to `target`, whatever name was
    /// asked for, and reports the request heads.
    pub(in crate::nostr) async fn http_proxy(
        target: SocketAddr,
    ) -> (SocketAddr, mpsc::UnboundedReceiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        head.push(client.read_u8().await.unwrap());
                    }
                    let head = String::from_utf8(head).unwrap();
                    let denied = head.starts_with("CONNECT denied.");
                    let _ = tx.send(head);
                    if denied {
                        let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n").await;
                        return;
                    }
                    let mut server = TcpStream::connect(target).await.unwrap();
                    client.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
                    let _ = copy_bidirectional(&mut client, &mut server).await;
                });
            }
        });
        (addr, rx)
    }

    /// Accepts one connection and echoes four bytes.
    async fn echo() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut bytes = [0; 4];
                stream.read_exact(&mut bytes).await.unwrap();
                stream.write_all(&bytes).await.unwrap();
            }
        });
        addr
    }

    async fn assert_echoes(mut stream: TcpStream) {
        stream.write_all(b"ping").await.unwrap();
        let mut reply = [0; 4];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ping");
    }

    #[tokio::test]
    async fn http_proxy_gets_the_unresolved_name_and_credentials() {
        let (proxy, mut requests) = http_proxy(echo().await).await;
        let proxies = Matcher::builder()
            .https(format!("http://{DUMMY_LOGIN}@{proxy}"))
            .build();
        let stream = connect(&proxies, true, "relay.example.invalid", 443)
            .await
            .unwrap();
        assert_echoes(stream).await;
        let head = requests.recv().await.unwrap();
        assert!(head.starts_with("CONNECT relay.example.invalid:443 HTTP/1.1\r\n"));
        let login = base64::engine::general_purpose::STANDARD.encode(DUMMY_LOGIN);
        assert!(head.contains(&format!("Proxy-Authorization: Basic {login}\r\n")));

        let stream = connect(&proxies, true, "2001:db8::1", 443).await.unwrap();
        assert_echoes(stream).await;
        let head = requests.recv().await.unwrap();
        assert!(head.starts_with("CONNECT [2001:db8::1]:443 "), "{head}");
    }

    #[tokio::test]
    async fn socks5_proxy_gets_the_unresolved_name() {
        let target = echo().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut greeting = [0; 2];
            client.read_exact(&mut greeting).await.unwrap();
            let mut methods = vec![0; greeting[1].into()];
            client.read_exact(&mut methods).await.unwrap();
            client.write_all(&[5, 0]).await.unwrap();
            let mut request = [0; 5];
            client.read_exact(&mut request).await.unwrap();
            assert_eq!(request[..4], [5, 1, 0, 3], "CONNECT by domain name");
            let mut name = vec![0; request[4].into()];
            client.read_exact(&mut name).await.unwrap();
            assert_eq!(name, b"relay.example.invalid");
            assert_eq!(client.read_u16().await.unwrap(), 443);
            client
                .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();
            let mut target = TcpStream::connect(target).await.unwrap();
            let _ = copy_bidirectional(&mut client, &mut target).await;
        });
        let proxies = Matcher::builder().all(format!("socks5h://{proxy}")).build();
        let stream = connect(&proxies, true, "relay.example.invalid", 443)
            .await
            .unwrap();
        assert_echoes(stream).await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn loopback_and_no_proxy_relays_are_direct() {
        let target = echo().await;
        // Nothing listens on the proxy address.
        let proxies = Matcher::builder()
            .all("http://127.0.0.1:1")
            .no("example.invalid")
            .build();
        for host in ["127.0.0.1", "localhost", "::ffff:127.0.0.1"] {
            assert!(is_loopback(host));
        }
        for host in ["127.0.0.1", "localhost"] {
            let stream = connect(&proxies, false, host, target.port()).await.unwrap();
            assert_echoes(stream).await;
        }
        for (host, proxied) in [
            ("relay.example.invalid", false),
            ("other-example.invalid", true),
        ] {
            let error = connect(&proxies, true, host, 443).await.unwrap_err();
            assert_eq!(format!("{error:#}").contains("proxy"), proxied, "{error:#}");
        }
    }

    #[tokio::test]
    async fn errors_name_the_proxy_without_its_credentials() {
        let (proxy, _requests) = http_proxy(echo().await).await;
        for (url, host, expected) in [
            // Nothing listens on port 1.
            (
                format!("http://{DUMMY_LOGIN}@127.0.0.1:1"),
                "relay.example.invalid",
                "127.0.0.1:1",
            ),
            (
                format!("http://{DUMMY_LOGIN}@{proxy}"),
                "denied.example.invalid",
                "unsuccessful",
            ),
            (
                format!("https://{DUMMY_LOGIN}@127.0.0.1:1"),
                "relay.example.invalid",
                "only http://",
            ),
        ] {
            let proxies = Matcher::builder().all(url).build();
            let error = connect(&proxies, true, host, 443).await.unwrap_err();
            let error = format!("{error:#}");
            assert!(error.starts_with("proxy http"), "{error}");
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("dummy"), "{error}");
        }
    }
}
