//! Hand-rolled HTTP/1.1 server for the dashboard (same style as
//! `crate::ai::api_server`): tokio TCP accept loop, minimal request parse,
//! a handful of routes.
//!
//! Routes:
//! - `GET /` (and `GET /index.html`) -> 200 `text/html`, [`super::INDEX_HTML`]
//! - `GET /favicon.png` -> 200 `image/png`, [`super::FAVICON_PNG`]
//! - `POST /api/call` -> body `{"cmd": "...", "args": {...}}`; runs
//!   [`crate::daemon::dispatch_as`] and answers 200 with
//!   `{"ok":true,"data":...}` or `{"ok":false,"error":"..."}`
//! - `POST /api/store/upload` -> body is the raw file bytes, name carried in
//!   the `x-file-name` header (percent-encoded UTF-8); streamed to a temp
//!   file, then `store.put`'d. Answers 200 `{"ok":...}` like `/api/call`.
//! - `GET /api/store/download?cid=...` -> `store.get`'s the cid to a temp
//!   file and streams it back with a `Content-Disposition: attachment`
//!   header, or 404 JSON error if the cid is unknown.
//! - `GET /api/ai/media/<local id>/<index>` -> saved media job file download;
//!   `?inline=1` omits the attachment header for previews.
//! - `GET /api/escrow/export?room=...` -> portable encrypted escrow download;
//!   repeat `room` to select rooms, or omit it to export all rooms.
//! - `POST /api/escrow/import?room=...` -> raw escrow export file, streamed to
//!   disk and validated before import; `room` selects rooms like the export.
//!   Answers 200 `{"ok":...}` like `/api/call`.
//! - `POST /api/store/sandbox-upload` -> identical protocol to
//!   `/api/store/upload`, but the file lands in the path-jailed content
//!   sandbox via `store.sandbox.import` instead of the content store via
//!   `store.put`.
//! - `GET /api/store/sandbox-download?path=...` -> `store.sandbox.export`'s
//!   the (percent-encoded, sandbox-relative) path to a temp file and streams
//!   it back the same way `/api/store/download` does, or 404 JSON error if
//!   the path is unknown/outside the sandbox.
//! - `POST /api/web/upload/begin`, `PUT /api/web/upload/<id>/file?path=...`,
//!   `POST /api/web/upload/<id>/finish`, `DELETE /api/web/upload/<id>` ->
//!   staged site upload for `web.publish` (see `web_upload.rs`); local
//!   sessions only.
//! - `GET /api/dev/instance` -> 200 JSON with a per-process `instance` nonce.
//!   In debug builds it also returns an asset fingerprint, and the dashboard
//!   polls for changes to either value. Release builds do not poll or read
//!   dashboard assets from disk.
//! - anything else -> 404 JSON error
//!
//! Security:
//! - Dashboard routes except `GET /favicon.png` need the `mistl_session_<port>` cookie
//!   holding the persistent dashboard token ([`super::auth`]). `GET /?token=<t>`
//!   with the right token answers 303 to `/` and sets the cookie; `GET /`
//!   without a session serves a small 401 "locked" page. This holds on
//!   loopback too: any local process could otherwise drive the daemon.
//! - `POST /api/call`, `POST /api/store/upload`, and
//!   `POST /api/store/sandbox-upload`, `POST /api/escrow/import` and the
//!   `/api/web/upload/` routes require the request header
//!   `x-mistl-ui: 1`. Browsers cannot attach custom headers cross-origin
//!   without a CORS preflight, and this server never sends CORS headers
//!   (OPTIONS -> 403), so web pages from other origins can't drive the
//!   daemon (CSRF protection).
//! - `GET /api/store/download`, `GET /api/store/sandbox-download`, `GET /api/escrow/export`,
//!   and `GET /api/ai/media/<local id>/<index>`
//!   deliberately skip the `x-mistl-ui` check; see the doc comment on
//!   `handle_store_download` for why that's still safe.
//! - The `Host` header must be `127.0.0.1[:port]` or `localhost[:port]`
//!   (DNS-rebinding protection).
//!
//! ## HTTP parsing (keep it minimal but correct)
//!
//! Read the request line + headers (case-insensitive names) up to
//! [`MAX_HEADER_BYTES`], then exactly `Content-Length` body bytes (411 if
//! missing on `POST /api/call`; 413 over [`MAX_BODY_BYTES`], except media
//! generation requests which may include reference media). One request per
//! connection, `Connection: close`. Tolerate both `\r\n` and bare `\n`.

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tracing::{debug, warn};

use crate::daemon::{AppState, Caller};

/// Header section size cap (request-line + headers), matches doc.
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Body size cap for `POST /api/call`.
const MAX_BODY_BYTES: usize = 1024 * 1024;
/// Media generation accepts up to 32 MiB of params, plus the IPC envelope.
const MAX_MEDIA_CALL_BYTES: usize = 33 * 1024 * 1024;
static LARGE_CALL_SLOTS: Semaphore = Semaphore::const_new(2);
static LM_SEARCH_SLOT: Semaphore = Semaphore::const_new(1);
/// Body size cap for `POST /api/store/upload` (streamed to disk, not memory).
const MAX_UPLOAD_BYTES: u64 = 1024 * 1024 * 1024;
/// Chunk size used when streaming an upload/download body to/from disk.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
/// Time allowed for the request line + headers to arrive (Slowloris guard).
const HEAD_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Idle time allowed between body reads.
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Connections served concurrently; excess ones are dropped on accept.
const MAX_CONNECTIONS: usize = 64;
/// Uploads (content store + sandbox) streamed concurrently.
const MAX_CONCURRENT_UPLOADS: usize = 2;
static UPLOAD_SLOTS: Semaphore = Semaphore::const_new(MAX_CONCURRENT_UPLOADS);

/// Content-Security-Policy for HTML responses. The dashboard is one page with
/// inline script/style plus same-origin feature assets; nothing external.
const CSP: &str = "default-src 'self'; img-src 'self' blob: data:; media-src 'self' blob:; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'";

/// Running dashboard server; aborts its accept loop on [`WebServer::close`].
pub struct WebServer {
    listen: String,
    handle: tokio::task::JoinHandle<()>,
}

impl WebServer {
    /// Human-facing URL of the dashboard root.
    pub fn url(&self) -> String {
        format!("http://{}/", self.listen)
    }

    /// Stop accepting connections.
    pub async fn close(self) {
        self.handle.abort();
    }
}

/// Bind `listen` and serve the dashboard until closed.
pub async fn serve(state: Arc<AppState>, listen: &str) -> Result<WebServer> {
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| format!("binding web dashboard to {listen}"))?;
    let local = listener.local_addr()?;
    let listen = local.to_string();
    if !local.ip().is_loopback() {
        warn!(
            %listen,
            "web dashboard is bound to a non-loopback address; it is reachable from the network and protected only by the dashboard token"
        );
    }
    let token: Arc<str> = Arc::from(super::auth::token()?);
    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));

    // Per-process nonce for the live-reload poll (see `/api/dev/instance`
    // above): a fresh value every time the daemon (re)starts, which is what
    // an open browser tab uses to notice `just watch` restarted it.
    let instance_id = format!("{:016x}", rand::random::<u64>());

    let handle = tokio::spawn(async move {
        loop {
            let (socket, _peer) = match listener.accept().await {
                Ok(pair) => pair,
                Err(error) => {
                    warn!(%error, "web dashboard accept failed");
                    continue;
                }
            };
            let Ok(permit) = permits.clone().try_acquire_owned() else {
                debug!("web dashboard at connection cap; dropping a connection");
                continue;
            };
            let state = state.clone();
            let instance_id = instance_id.clone();
            let token = token.clone();
            tokio::spawn(async move {
                handle_connection(socket, state, instance_id, token).await;
                drop(permit);
            });
        }
    });

    Ok(WebServer { listen, handle })
}

/// Parsed request line + headers (header names lower-cased for
/// case-insensitive lookup).
pub(super) struct RequestHead {
    pub(super) method: String,
    pub(super) path: String,
    headers: Vec<(String, String)>,
}

impl RequestHead {
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Find the end of the header section (index just past the blank-line
/// terminator), tolerating both `\r\n\r\n` and bare `\n\n`.
fn find_header_end(buf: &[u8]) -> Option<usize> {
    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some(pos + 4);
    }
    if let Some(pos) = buf.windows(2).position(|w| w == b"\n\n") {
        return Some(pos + 2);
    }
    None
}

/// Parse the request line + header lines out of the (already delimited)
/// header section bytes.
fn parse_head(bytes: &[u8]) -> Option<RequestHead> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut lines = text.split('\n');

    let request_line = lines.next()?.trim_end_matches('\r');
    let mut parts = request_line.split(' ').filter(|s| !s.is_empty());
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    // HTTP version is ignored; a request-line without it is still accepted.

    let mut headers = Vec::new();
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if let Some(idx) = line.find(':') {
            let key = line[..idx].trim().to_ascii_lowercase();
            let value = line[idx + 1..].trim().to_string();
            headers.push((key, value));
        }
    }

    Some(RequestHead {
        method,
        path,
        headers,
    })
}

/// Read bytes from `stream` until the header terminator is found (capped at
/// [`MAX_HEADER_BYTES`]). Returns the parsed head plus any body bytes that
/// were already read past the terminator. `Ok(None)` means the peer closed
/// the connection before sending anything (not an error).
async fn read_request_head(stream: &mut TcpStream) -> io::Result<Option<(RequestHead, Vec<u8>)>> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(pos) = find_header_end(&buf) {
            let head = parse_head(&buf[..pos]).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "malformed request head")
            })?;
            let leftover = buf[pos..].to_vec();
            return Ok(Some((head, leftover)));
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "header section too large",
            ));
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed mid-headers",
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// One body read that fails with `TimedOut` if the peer stays silent for
/// [`BODY_READ_TIMEOUT`].
async fn read_idle(stream: &mut TcpStream, buf: &mut [u8]) -> io::Result<usize> {
    match tokio::time::timeout(BODY_READ_TIMEOUT, stream.read(buf)).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out waiting for request body",
        )),
    }
}

/// Read the remaining body bytes (on top of any `leftover` already read
/// during header parsing) until exactly `content_length` bytes are
/// available.
pub(super) async fn read_body(
    stream: &mut TcpStream,
    mut leftover: Vec<u8>,
    content_length: usize,
) -> io::Result<Vec<u8>> {
    if leftover.len() >= content_length {
        leftover.truncate(content_length);
        return Ok(leftover);
    }
    let mut chunk = [0u8; 8192];
    while leftover.len() < content_length {
        let n = read_idle(stream, &mut chunk).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before body complete",
            ));
        }
        let take = n.min(content_length - leftover.len());
        leftover.extend_from_slice(&chunk[..take]);
    }
    Ok(leftover)
}

/// Like [`read_body`], but streams straight to `file` in fixed-size chunks
/// instead of accumulating the whole body in memory (uploads can be up to
/// [`MAX_UPLOAD_BYTES`]).
pub(super) async fn read_body_to_file(
    stream: &mut TcpStream,
    leftover: Vec<u8>,
    content_length: u64,
    file: &mut File,
) -> io::Result<()> {
    let mut written: u64 = 0;
    if !leftover.is_empty() {
        let take = (leftover.len() as u64).min(content_length) as usize;
        file.write_all(&leftover[..take]).await?;
        written += take as u64;
    }
    let mut chunk = [0u8; STREAM_CHUNK_BYTES];
    while written < content_length {
        let n = read_idle(stream, &mut chunk).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before body complete",
            ));
        }
        let take = (n as u64).min(content_length - written) as usize;
        file.write_all(&chunk[..take]).await?;
        written += take as u64;
    }
    file.flush().await
}

/// The dashboard HTML to serve for `GET /`, including the runtime bootstrap.
/// Debug builds also use disk assets and insert the live-reload script.
fn index_html_body() -> String {
    // Capture before reading the page, so an edit during loading is noticed
    // by the first poll rather than becoming the new baseline unnoticed.
    #[cfg(debug_assertions)]
    let assets = super::assets::fingerprint();
    let html = super::assets::index_html();
    let bootstrap = format!(
        "<script>window.mistlRuntime={};</script>",
        crate::runtime::build_info()
    );
    #[cfg(debug_assertions)]
    let bootstrap = format!(
        "{bootstrap}<script>window.mistlAssetFingerprint={};</script>",
        json!(assets)
    );
    let html = html.replacen("<head>", &format!("<head>{bootstrap}"), 1);
    #[cfg(debug_assertions)]
    let html = html.replacen("</body>", LIVE_RELOAD_SCRIPT, 1);
    html
}

/// Debug-only live-reload poll. Failed polls (e.g. during a rebuild) are
/// retried on the next tick.
#[cfg(debug_assertions)]
const LIVE_RELOAD_SCRIPT: &str = r#"<script>
(function () {
  var lastInstance = window.mistlRunId || null;
  var lastAssets = window.mistlAssetFingerprint || null;
  function poll() {
    fetch("/api/dev/instance", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (json) {
        var id = json && json.data && json.data.instance;
        if (!id) return;
        if (lastInstance !== null && id !== lastInstance) { location.reload(); return; }
        lastInstance = id;
        var assets = json.data.assets;
        if (typeof assets !== "string") return;
        if (lastAssets !== null && assets !== lastAssets) { location.reload(); return; }
        lastAssets = assets;
      })
      .catch(function () { /* daemon rebuilding; retry next tick */ });
  }
  setInterval(poll, 1000);
})();
</script>
</body>"#;

/// Whether `host` (the raw `Host` header value) is acceptable for a
/// connection that was actually accepted on `local_addr` (DNS-rebinding
/// guard).
///
/// The loopback names (`127.0.0.1`, `localhost`, `[::1]`) are always
/// accepted, regardless of what the dashboard is bound to -- loopback is
/// reachable no matter which interface `ui.listen` picked. On top of that,
/// a `Host` naming the literal IP `local_addr` was accepted on is also
/// accepted: this is what lets `ui.listen`/`--host` bind to `0.0.0.0` (or a
/// specific LAN IP) and be reached from another device without every
/// `/api/call` 403ing. It doesn't weaken the guard -- a hostile page can
/// only make a browser send a `Host` claiming an address the browser
/// actually opened the TCP connection to (`local_addr` is the real accepted
/// socket, not something the client can spoof), so an attacker's own origin
/// still can't rebind their way past this check.
fn host_is_allowed(host: &str, local_addr: &std::net::SocketAddr) -> bool {
    let host = host.trim();
    if host.is_empty() {
        return false;
    }
    if let Some(rest) = host.strip_prefix('[') {
        // Bracketed IPv6 literal, e.g. "[::1]" or "[::1]:8080".
        let Some(end) = rest.find(']') else {
            return false;
        };
        let addr = &rest[..end];
        let after = &rest[end + 1..];
        let port_ok = after.is_empty() || (after.starts_with(':') && is_valid_port(&after[1..]));
        if !port_ok {
            return false;
        }
        return addr == "::1" || matches_local_addr(addr, None, local_addr);
    }
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port)) if is_valid_port(port) => (name, Some(port)),
        _ => (host, None),
    };
    if name.eq_ignore_ascii_case("127.0.0.1") || name.eq_ignore_ascii_case("localhost") {
        return true;
    }
    matches_local_addr(name, port, local_addr)
}

/// Whether a request must be refused by the dashboard's guards -- the CSRF
/// header (`require_ui_header`, false only for the plain-navigation download
/// endpoints that deliberately skip it) and the `Host` allowlist -- logging
/// which one fired.
///
/// The logging is the whole point of routing every guard through here: a 403
/// tells the browser only "forbidden" and left no trace at all in
/// `daemon.log`, so a dashboard button that appeared to do nothing (a page
/// opened from `file://`, a tab reaching the daemon under a hostname the
/// allowlist doesn't cover) could not be told apart from a broken handler
/// after the fact.
pub(super) fn is_guard_denied(
    head: &RequestHead,
    local_addr: &std::net::SocketAddr,
    require_ui_header: bool,
) -> bool {
    let host = head.header("host").unwrap_or("");
    if require_ui_header && head.header("x-mistl-ui").is_none() {
        warn!(
            path = %head.path,
            %host,
            "refused a dashboard request with no x-mistl-ui header (CSRF guard)"
        );
        return true;
    }
    if !host_is_allowed(host, local_addr) {
        warn!(
            path = %head.path,
            %host,
            bound = %local_addr,
            "refused a dashboard request whose Host is not loopback or the bound address (DNS-rebinding guard)"
        );
        return true;
    }
    false
}

/// Whether `name` (an IP literal) and optional `port` match `local_addr` --
/// i.e. the `Host` header claims exactly the address the connection was
/// actually accepted on.
fn matches_local_addr(name: &str, port: Option<&str>, local_addr: &std::net::SocketAddr) -> bool {
    let Ok(ip) = name.parse::<std::net::IpAddr>() else {
        return false;
    };
    if ip != local_addr.ip() {
        return false;
    }
    match port {
        Some(port) => port.parse::<u16>() == Ok(local_addr.port()),
        None => true,
    }
}

fn is_valid_port(port: &str) -> bool {
    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
}

/// Percent-decode `input` (`%XX` escapes) into a UTF-8 string.
///
/// A malformed escape (a `%` not followed by two hex digits) fails the
/// whole decode rather than passing the raw bytes through, same as an
/// invalid UTF-8 byte sequence.
pub(super) fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            let hex = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Percent-encode `s` for use as the value in `filename*=UTF-8''<value>`
/// (RFC 5987): everything but unreserved characters is escaped.
fn percent_encode_rfc5987(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Validate a decoded upload file name: no path separators, no `..`, no
/// characters that are illegal (or awkward) in a file name on common
/// filesystems, no control characters.
fn validate_upload_filename(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("file name must not be empty");
    }
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err("file name must not contain path separators or `..`");
    }
    if name.len() > 255 {
        return Err("file name is too long");
    }
    const FORBIDDEN: [char; 7] = ['<', '>', ':', '"', '|', '?', '*'];
    if name
        .chars()
        .any(|c| FORBIDDEN.contains(&c) || c.is_control())
    {
        return Err("file name contains forbidden characters");
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("file name must not end with a dot or space");
    }
    // Windows device names are reserved with or without an extension.
    let stem = name.split('.').next().unwrap_or("").trim_end();
    let upper = stem.to_ascii_uppercase();
    let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|p| {
            upper
                .strip_prefix(p)
                .is_some_and(|n| matches!(n.as_bytes(), [b'1'..=b'9']))
        });
    if reserved {
        return Err("file name is a reserved device name");
    }
    Ok(())
}

/// Extract and percent-decode the value of `key` from a raw (undecoded)
/// query string such as `cid=abc%20def&x=1`. `None` if `key` is absent or
/// its value fails to percent-decode.
fn parse_query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        if k == key { percent_decode(v) } else { None }
    })
}

/// Build the status-line + header block for a response (everything up to
/// and including the blank line before the body).
fn response_head(status: u16, reason: &str, content_type: &str, content_length: usize) -> String {
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {content_length}\r\nConnection: close\r\n\r\n"
    )
}

pub(super) async fn write_json_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &Value,
) -> io::Result<()> {
    let body_bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let head = response_head(status, reason, "application/json", body_bytes.len());
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&body_bytes).await?;
    stream.flush().await
}

async fn write_html_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &str,
) -> io::Result<()> {
    // `no-cache` forces a fresh copy on every load, including after a rebuild
    // or a development asset edit.
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nContent-Security-Policy: {CSP}\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.flush().await
}

/// `303 See Other` to `/` that also establishes the session cookie.
async fn write_login_redirect(stream: &mut TcpStream, token: &str, port: u16) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 303 See Other\r\nLocation: /\r\nSet-Cookie: {}\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        super::auth::session_cookie(token, port)
    );
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await
}

async fn write_binary_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
    let head = response_head(status, reason, content_type, body.len());
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

/// Feature URLs are stable across builds; always revalidate alongside the
/// dashboard so a refreshed shell cannot receive an older feature contract.
async fn write_feature_response(
    stream: &mut TcpStream,
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

/// JSON error body shape used by every non-2xx response from this server.
pub(super) async fn write_error(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    message: &str,
) -> io::Result<()> {
    write_json_response(
        stream,
        status,
        reason,
        &json!({"ok": false, "error": message}),
    )
    .await
}

/// Status-line + header block for a successful `/api/store/download`
/// response: like [`response_head`] but with a `Content-Disposition`
/// attachment header carrying `filename`.
fn download_response_head(content_length: u64, filename: &str) -> String {
    let encoded = percent_encode_rfc5987(filename);
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {content_length}\r\nContent-Disposition: attachment; filename=\"download\"; filename*=UTF-8''{encoded}\r\nConnection: close\r\n\r\n"
    )
}

/// Body shape for `POST /api/call`. `cmd` is kept as a raw [`Value`] so a
/// non-string `cmd` fails our own check (400) rather than serde's (which
/// would report a less specific message); a missing `cmd` field still fails
/// to deserialize (no `Default`), which is also a 400.
#[derive(serde::Deserialize)]
struct CallRequestBody {
    cmd: Value,
    #[serde(default)]
    args: Option<Value>,
}

async fn handle_connection(
    mut stream: TcpStream,
    state: Arc<AppState>,
    instance_id: String,
    token: Arc<str>,
) {
    if let Err(error) = handle_connection_inner(&mut stream, state, &instance_id, &token).await {
        debug!(%error, "web dashboard connection ended with error");
    }
}

pub(super) async fn handle_connection_inner(
    stream: &mut TcpStream,
    state: Arc<AppState>,
    instance_id: &str,
    token: &str,
) -> io::Result<()> {
    let peer = stream.peer_addr()?;
    let mut caller = Caller::http_from(peer);
    let (head, leftover) =
        match tokio::time::timeout(HEAD_READ_TIMEOUT, read_request_head(stream)).await {
            Ok(Ok(Some(pair))) => pair,
            Ok(Ok(None)) => return Ok(()),
            // Too slow: just drop the connection.
            Err(_) => return Ok(()),
            Ok(Err(_)) => {
                return write_error(stream, 400, "Bad Request", "malformed request").await;
            }
        };

    // The backend dial can finish after accept. Keep any remote classification
    // already observed, and check again once request bytes have arrived.
    if caller == (Caller::Http { remote: false }) {
        caller = Caller::http_from(peer);
    }
    let method = head.method.to_ascii_uppercase();
    let path = head.path.split('?').next().unwrap_or("").to_string();

    if !state.network.permitted() && caller == (Caller::Http { remote: true }) {
        return write_error(stream, 403, "Forbidden", "external connections are OFF").await;
    }
    // The Service API is bearer-only: no session cookie or instance header.
    // DNS rebinding cannot authorize a request without the token; skipping
    // the Host guard also allows TLS reverse proxies.
    if path == "/service/v1" || path.starts_with("/service/v1/") {
        return super::service_api::handle(stream, &head, leftover, state).await;
    }
    let local_addr = stream.local_addr()?;
    if !host_is_allowed(head.header("host").unwrap_or(""), &local_addr) {
        warn!(
            path = %head.path,
            host = head.header("host").unwrap_or(""),
            bound = %local_addr,
            "refused a dashboard request whose Host is not loopback or the bound address (DNS-rebinding guard)"
        );
        return write_error(stream, 403, "Forbidden", "forbidden").await;
    }
    // Session gate: only the favicon and the token exchange are public.
    let is_root = method == "GET" && (path == "/" || path == "/index.html");
    if is_root {
        let query = head.path.split_once('?').map(|(_, q)| q).unwrap_or("");
        if let Some(candidate) = super::auth::query_token(query)
            && super::auth::ct_eq(candidate.as_bytes(), token.as_bytes())
        {
            return write_login_redirect(stream, token, local_addr.port()).await;
        }
    }
    let is_public = method == "GET" && path == "/favicon.png";
    if !is_public && !is_authorized(&head, token, local_addr.port()) {
        if is_root {
            return write_html_response(stream, 401, "Unauthorized", super::auth::LOCKED_HTML)
                .await;
        }
        return write_error(stream, 401, "Unauthorized", "dashboard session required").await;
    }
    // Bind every mutation to the page's actual build/instance. A stale tab cannot
    // operate a different daemon which happens to reuse the same port.
    if matches!(method.as_str(), "POST" | "PUT" | "DELETE")
        && head.header("x-mistl-instance") != Some(page_identity().as_str())
    {
        return write_error(stream, 409, "Conflict", "daemon changed; reload this page").await;
    }

    let transfers = ["/api/store/", "/api/escrow/", "/api/ai/media/"];
    let _work = (transfers.iter().any(|prefix| path.starts_with(prefix))
        || path.starts_with(super::web_upload::ROUTE_PREFIX))
    .then(|| crate::daemon::activity::begin(crate::daemon::activity::TRANSFER));

    match (method.as_str(), path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => {
            // Page load: a strong signal the dashboard tab is open, used by
            // `web::autoreopen` to avoid reopening a duplicate after a
            // restart (and to decide what to persist at shutdown).
            state.note_dashboard_activity();
            let html = index_html_body().replacen(
                "<head>",
                &format!(
                    "<head><script>window.mistlRunId={};</script>",
                    json!(instance_id)
                ),
                1,
            );
            write_html_response(stream, 200, "OK", &html).await
        }
        ("GET", "/favicon.png") => {
            write_binary_response(stream, 200, "OK", "image/png", super::FAVICON_PNG).await
        }
        ("GET", path) if path.starts_with("/assets/") => match super::assets::feature_asset(path) {
            Some((content_type, body)) => write_feature_response(stream, content_type, &body).await,
            None => write_error(stream, 404, "Not Found", "not found").await,
        },
        ("GET", "/api/dev/instance") => {
            #[cfg(debug_assertions)]
            let data = json!({"instance": instance_id, "assets": super::assets::fingerprint()});
            #[cfg(not(debug_assertions))]
            let data = json!({"instance": instance_id});
            write_json_response(stream, 200, "OK", &json!({"ok": true, "data": data})).await
        }
        ("POST", "/api/call") => {
            // The dashboard polls this every 5s while a tab is open (status
            // refresh), so it doubles as a liveness signal -- see the `GET
            // /` comment above.
            state.note_dashboard_activity();
            handle_api_call(stream, &head, leftover, state, caller).await
        }
        ("POST", "/api/store/upload") => handle_store_upload(stream, &head, leftover, state).await,
        ("GET", "/api/store/download") => handle_store_download(stream, &head, state).await,
        ("GET", path) if path.starts_with("/api/ai/media/") => {
            let dir = match crate::config::data_dir() {
                Ok(dir) => dir.join("ai-media"),
                Err(_) => {
                    return write_error(
                        stream,
                        500,
                        "Internal Server Error",
                        "media directory unavailable",
                    )
                    .await;
                }
            };
            handle_media_download(stream, &head.path, &dir).await
        }
        ("GET", "/api/escrow/export") => handle_escrow_export(stream, &head, state).await,
        ("POST", "/api/escrow/import") => {
            handle_escrow_import(stream, &head, leftover, state).await
        }
        ("POST", "/api/store/sandbox-upload") => {
            handle_store_sandbox_upload(stream, &head, leftover, state).await
        }
        ("GET", "/api/store/sandbox-download") => {
            handle_store_sandbox_download(stream, &head, state).await
        }
        (m @ ("POST" | "PUT" | "DELETE"), p) if p.starts_with(super::web_upload::ROUTE_PREFIX) => {
            super::web_upload::handle(stream, m, p, &head, leftover, state, caller).await
        }
        // Never send CORS headers/allow preflights: any OPTIONS is refused.
        ("OPTIONS", _) => write_error(stream, 403, "Forbidden", "forbidden").await,
        _ => write_error(stream, 404, "Not Found", "not found").await,
    }
}

/// Whether the request carries the valid session cookie for this port.
fn is_authorized(head: &RequestHead, token: &str, port: u16) -> bool {
    super::auth::cookie_authorized(head.header("cookie"), token, port)
}

fn page_identity() -> String {
    format!(
        "{}/{}",
        crate::runtime::registration_name(),
        crate::runtime::BUILD_ID
    )
}

async fn handle_api_call(
    stream: &mut TcpStream,
    head: &RequestHead,
    leftover: Vec<u8>,
    state: Arc<AppState>,
    caller: Caller,
) -> io::Result<()> {
    // CSRF guard (browsers can't attach a custom header cross-origin without
    // a preflight, and we never answer preflights successfully) plus the
    // DNS-rebinding Host guard -- both logged by `is_guard_denied`.
    let local_addr = stream.local_addr()?;
    if is_guard_denied(head, &local_addr, true) {
        return write_error(stream, 403, "Forbidden", "forbidden").await;
    }

    let content_length: usize = match head.header("content-length") {
        Some(v) => match v.trim().parse() {
            Ok(n) => n,
            Err(_) => {
                return write_error(stream, 400, "Bad Request", "invalid Content-Length").await;
            }
        },
        None => {
            return write_error(stream, 411, "Length Required", "Content-Length required").await;
        }
    };
    if content_length > MAX_MEDIA_CALL_BYTES {
        return write_error(stream, 413, "Payload Too Large", "request body too large").await;
    }
    // Keep the usual 1 MiB cap for all other calls and limit the number of
    // larger bodies held in memory before we know which command they contain.
    let _large_slot = if content_length > MAX_BODY_BYTES {
        match LARGE_CALL_SLOTS.try_acquire() {
            Ok(permit) => Some(permit),
            Err(_) => {
                return write_error(
                    stream,
                    503,
                    "Service Unavailable",
                    "too many large requests",
                )
                .await;
            }
        }
    } else {
        None
    };
    let body = match read_body(stream, leftover, content_length).await {
        Ok(b) => b,
        Err(_) => return write_error(stream, 400, "Bad Request", "incomplete request body").await,
    };

    let parsed: CallRequestBody = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(error) => {
            return write_error(
                stream,
                400,
                "Bad Request",
                &format!("invalid request body: {error}"),
            )
            .await;
        }
    };
    drop(body);
    let Some(cmd) = parsed.cmd.as_str() else {
        return write_error(stream, 400, "Bad Request", "cmd must be a string").await;
    };
    if content_length > MAX_BODY_BYTES && cmd != "ai.media.generate" {
        return write_error(stream, 413, "Payload Too Large", "request body too large").await;
    }
    let args = parsed.args.unwrap_or_else(|| json!({}));
    if cmd == "lm.search" {
        // This is a dashboard-only resource probe, not a new IPC or service API capability.
        if caller != (Caller::Http { remote: false }) {
            return write_error(stream, 403, "Forbidden", "model search is local only").await;
        }
        if content_length > 4096 {
            return write_error(
                stream,
                413,
                "Payload Too Large",
                "search request body too large",
            )
            .await;
        }
        return handle_lm_search(stream, args).await;
    }

    // The frontend always gets HTTP 200 for a well-formed call and switches
    // on the `ok` field; only malformed/forbidden requests get non-2xx.
    // Dispatch runs to completion before we write to the connection.
    match crate::daemon::dispatch_as(caller, cmd, args, &state).await {
        Ok(data) => {
            write_json_response(stream, 200, "OK", &json!({"ok": true, "data": data})).await
        }
        Err(error) => {
            write_json_response(
                stream,
                200,
                "OK",
                &json!({"ok": false, "error": format!("{error:#}")}),
            )
            .await
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LmSearchArgs {
    query: Option<String>,
    #[serde(default)]
    filters: mistlm::LocalSearchFilters,
}

async fn handle_lm_search(stream: &mut TcpStream, args: Value) -> io::Result<()> {
    let Ok(args) = serde_json::from_value::<LmSearchArgs>(args) else {
        return write_error(stream, 400, "Bad Request", "invalid model search options").await;
    };
    let query = args
        .query
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    if query.is_some_and(|v| v.chars().count() > 128 || v.chars().any(char::is_control))
        || args
            .filters
            .task
            .as_deref()
            .is_some_and(|v| v.chars().count() > 64 || v.chars().any(char::is_control))
        || (args.filters.fit && args.filters.all)
        || (args.filters.best && args.filters.fastest)
    {
        return write_error(stream, 400, "Bad Request", "invalid model search options").await;
    }
    let Ok(permit) = LM_SEARCH_SLOT.try_acquire() else {
        return write_error(
            stream,
            503,
            "Service Unavailable",
            "model search is already running",
        )
        .await;
    };
    let query = query.map(str::to_owned);
    let job = tokio::task::spawn_blocking(move || {
        // Hold the slot until the local probe finishes, even if the request times out.
        let _permit = permit;
        mistlm::local_search_report_filtered(
            query.as_deref(),
            None,
            mistlm::DEFAULT_CONTEXT_TOKENS,
            &args.filters,
        )
    });
    match tokio::time::timeout(Duration::from_secs(15), job).await {
        Ok(Ok(Ok(data))) => {
            write_json_response(stream, 200, "OK", &json!({"ok": true, "data": data})).await
        }
        _ => {
            write_error(
                stream,
                503,
                "Service Unavailable",
                "local model search unavailable",
            )
            .await
        }
    }
}

async fn handle_media_download(stream: &mut TcpStream, path: &str, dir: &Path) -> io::Result<()> {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let found = || -> Option<(&str, usize)> {
        let (id, index) = path.strip_prefix("/api/ai/media/")?.split_once('/')?;
        let suffix = id.strip_prefix("media_")?;
        if suffix.len() != 32
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return None;
        }
        Some((id, index.parse().ok()?))
    };
    let Some((id, index)) = found() else {
        return write_error(stream, 404, "Not Found", "media file not found").await;
    };
    // The media store publishes only completed files in its atomically
    // replaced index. Read that snapshot, never a path supplied by a peer.
    let jobs: Value = match crate::statefile::read(dir, "index.json") {
        Ok(jobs) => jobs,
        Err(_) => {
            return write_error(
                stream,
                500,
                "Internal Server Error",
                "media index unavailable",
            )
            .await;
        }
    };
    let metadata = jobs["jobs"].as_array().and_then(|jobs| {
        let job = jobs
            .iter()
            .find(|j| j["id"] == id && j["status"] == "completed")?;
        job["files"]
            .as_array()?
            .iter()
            .find(|f| f["index"].as_u64() == Some(index as u64))
    });
    let Some((name, mime)) = metadata.and_then(|f| {
        let name = f["name"].as_str()?;
        let ext = name.strip_prefix(&format!("{index}."))?;
        if ext.is_empty()
            || ext.len() > 5
            || !ext
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        {
            return None;
        }
        let mime = f["mime"].as_str()?;
        // The job store emits passive types only; also keep header values
        // safe if a locally edited index contains invalid metadata.
        let mime = if mime.len() <= 100
            && !mime.is_empty()
            && mime
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'+'))
        {
            mime
        } else {
            "application/octet-stream"
        };
        Some((name, mime))
    }) else {
        return write_error(stream, 404, "Not Found", "media file not found").await;
    };
    let mut file = match File::open(dir.join(id).join(name)).await {
        Ok(file) => file,
        Err(_) => return write_error(stream, 404, "Not Found", "media file not found").await,
    };
    let len = match file.metadata().await {
        Ok(m) if m.is_file() => m.len(),
        _ => return write_error(stream, 404, "Not Found", "media file not found").await,
    };
    let disposition = if parse_query_param(query, "inline").as_deref() == Some("1") {
        String::new()
    } else {
        // `id` is validated hex and `name` is `<index>.<ext>`: header-safe.
        let short = &id["media_".len()..][..8];
        format!("Content-Disposition: attachment; filename=\"mistl-{short}-{name}\"\r\n")
    };
    let headers = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {len}\r\n{disposition}X-Content-Type-Options: nosniff\r\nContent-Security-Policy: sandbox\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(headers.as_bytes()).await?;
    tokio::io::copy(&mut file, stream).await?;
    stream.flush().await
}

fn escrow_room_filter(path: &str) -> Option<Option<Vec<String>>> {
    let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
    let mut rooms = Vec::new();
    for part in query.split('&') {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        if key == "room" {
            let room = percent_decode(value)?;
            if room.is_empty() {
                return None;
            }
            rooms.push(room);
        }
    }
    Some((!rooms.is_empty()).then_some(rooms))
}

/// Room IDs may contain `/` and `:`; keep download names portable.
fn file_safe(room: &str) -> String {
    room.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Path-free download, using the same Host guard as store downloads.
async fn handle_escrow_export(
    stream: &mut TcpStream,
    head: &RequestHead,
    state: Arc<AppState>,
) -> io::Result<()> {
    if is_guard_denied(head, &stream.local_addr()?, false) {
        return write_error(stream, 403, "Forbidden", "forbidden").await;
    }
    let Some(rooms) = escrow_room_filter(&head.path) else {
        return write_error(stream, 400, "Bad Request", "invalid room query parameter").await;
    };
    let dir = std::env::temp_dir().join(format!(
        "mistl-escrow-export-{:016x}",
        rand::random::<u64>()
    ));
    if let Err(error) = tokio::fs::create_dir(&dir).await {
        warn!(%error, "creating escrow export temp dir failed");
        return write_error(
            stream,
            500,
            "Internal Server Error",
            "failed to create temp directory",
        )
        .await;
    }
    let path = dir.join("export.mistl-escrow");
    let result = async {
        if let Err(error) = crate::daemon::dispatch(
            "escrow.export",
            json!({"path": path.to_string_lossy(), "rooms": rooms}),
            &state,
        )
        .await
        {
            return write_error(stream, 500, "Internal Server Error", &format!("{error:#}")).await;
        }
        let mut file = match File::open(&path).await {
            Ok(file) => file,
            Err(error) => {
                return write_error(stream, 500, "Internal Server Error", &format!("{error:#}"))
                    .await;
            }
        };
        let len = match file.metadata().await {
            Ok(metadata) => metadata.len(),
            Err(error) => {
                return write_error(stream, 500, "Internal Server Error", &format!("{error:#}"))
                    .await;
            }
        };
        let unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let filename = match rooms.as_deref() {
            Some([room]) => format!("mistl-escrow-{}-{unix}.mistl-escrow", file_safe(room)),
            _ => format!("mistl-escrow-{unix}.mistl-escrow"),
        };
        stream
            .write_all(download_response_head(len, &filename).as_bytes())
            .await?;
        let mut chunk = [0u8; STREAM_CHUNK_BYTES];
        loop {
            let n = file.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            stream.write_all(&chunk[..n]).await?;
        }
        stream.flush().await
    }
    .await;
    if let Err(error) = tokio::fs::remove_dir_all(&dir).await {
        debug!(%error, "removing escrow export temp dir failed");
    }
    result
}

/// Path-free import; no browser-supplied filename or local path is used.
async fn handle_escrow_import(
    stream: &mut TcpStream,
    head: &RequestHead,
    leftover: Vec<u8>,
    state: Arc<AppState>,
) -> io::Result<()> {
    if is_guard_denied(head, &stream.local_addr()?, true) {
        return write_error(stream, 403, "Forbidden", "forbidden").await;
    }
    let Some(rooms) = escrow_room_filter(&head.path) else {
        return write_error(stream, 400, "Bad Request", "invalid room query parameter").await;
    };
    let Ok(_slot) = UPLOAD_SLOTS.try_acquire() else {
        return write_error(
            stream,
            503,
            "Service Unavailable",
            "too many uploads in progress",
        )
        .await;
    };
    let content_length: u64 = match head.header("content-length") {
        Some(value) => match value.trim().parse() {
            Ok(n) => n,
            Err(_) => {
                return write_error(stream, 400, "Bad Request", "invalid Content-Length").await;
            }
        },
        None => {
            return write_error(stream, 411, "Length Required", "Content-Length required").await;
        }
    };
    if content_length > MAX_UPLOAD_BYTES {
        return write_error(stream, 413, "Payload Too Large", "upload too large").await;
    }
    let dir = std::env::temp_dir().join(format!(
        "mistl-escrow-import-{:016x}",
        rand::random::<u64>()
    ));
    if let Err(error) = tokio::fs::create_dir(&dir).await {
        warn!(%error, "creating escrow import temp dir failed");
        return write_error(
            stream,
            500,
            "Internal Server Error",
            "failed to create temp directory",
        )
        .await;
    }
    let path = dir.join("import.mistl-escrow");
    let result = async {
        let mut file = match File::create(&path).await {
            Ok(file) => file,
            Err(error) => {
                return write_error(stream, 500, "Internal Server Error", &format!("{error:#}"))
                    .await;
            }
        };
        if let Err(error) = read_body_to_file(stream, leftover, content_length, &mut file).await {
            debug!(%error, "reading escrow import body failed");
            return write_error(stream, 400, "Bad Request", "incomplete request body").await;
        }
        drop(file);
        let response = match crate::daemon::dispatch(
            "escrow.import",
            json!({"path": path.to_string_lossy(), "rooms": rooms}),
            &state,
        )
        .await
        {
            Ok(data) => json!({"ok": true, "data": data}),
            Err(error) => json!({"ok": false, "error": format!("{error:#}")}),
        };
        write_json_response(stream, 200, "OK", &response).await
    }
    .await;
    if let Err(error) = tokio::fs::remove_dir_all(&dir).await {
        debug!(%error, "removing escrow import temp dir failed");
    }
    result
}

/// `POST /api/store/upload`: body is the raw file bytes, name carried in
/// the `x-file-name` header. Streams the body to a fresh temp directory
/// (never buffered fully in memory), then hands it to `store.put`.
async fn handle_store_upload(
    stream: &mut TcpStream,
    head: &RequestHead,
    leftover: Vec<u8>,
    state: Arc<AppState>,
) -> io::Result<()> {
    // Same guards as /api/call: CSRF (custom header) + DNS-rebinding (Host).
    let local_addr = stream.local_addr()?;
    if is_guard_denied(head, &local_addr, true) {
        return write_error(stream, 403, "Forbidden", "forbidden").await;
    }

    let Ok(_slot) = UPLOAD_SLOTS.try_acquire() else {
        return write_error(
            stream,
            503,
            "Service Unavailable",
            "too many uploads in progress",
        )
        .await;
    };

    let Some(raw_name) = head.header("x-file-name") else {
        return write_error(stream, 400, "Bad Request", "x-file-name header required").await;
    };
    let Some(file_name) = percent_decode(raw_name) else {
        return write_error(
            stream,
            400,
            "Bad Request",
            "x-file-name is not validly percent-encoded UTF-8",
        )
        .await;
    };
    if let Err(reason) = validate_upload_filename(&file_name) {
        return write_error(stream, 400, "Bad Request", reason).await;
    }

    let content_length: u64 = match head.header("content-length") {
        Some(v) => match v.trim().parse() {
            Ok(n) => n,
            Err(_) => {
                return write_error(stream, 400, "Bad Request", "invalid Content-Length").await;
            }
        },
        None => {
            return write_error(stream, 411, "Length Required", "Content-Length required").await;
        }
    };
    if content_length > MAX_UPLOAD_BYTES {
        return write_error(stream, 413, "Payload Too Large", "upload too large").await;
    }

    let dir = std::env::temp_dir().join(format!("mistl-upload-{:016x}", rand::random::<u64>()));
    if let Err(error) = tokio::fs::create_dir_all(&dir).await {
        warn!(%error, dir = %dir.display(), "creating upload temp dir failed");
        return write_error(
            stream,
            500,
            "Internal Server Error",
            "failed to create temp directory",
        )
        .await;
    }
    let file_path = dir.join(&file_name);

    let result =
        handle_store_upload_body(stream, leftover, content_length, &file_path, &state).await;

    // Best-effort cleanup: the store already copied/hashed the bytes it
    // needs, the temp copy is not useful afterward either way.
    if let Err(error) = tokio::fs::remove_dir_all(&dir).await {
        debug!(%error, dir = %dir.display(), "removing upload temp dir failed");
    }
    result
}

async fn handle_store_upload_body(
    stream: &mut TcpStream,
    leftover: Vec<u8>,
    content_length: u64,
    file_path: &Path,
    state: &Arc<AppState>,
) -> io::Result<()> {
    let mut file = match File::create(file_path).await {
        Ok(f) => f,
        Err(error) => {
            warn!(%error, path = %file_path.display(), "creating upload file failed");
            return write_error(
                stream,
                500,
                "Internal Server Error",
                "failed to create upload file",
            )
            .await;
        }
    };
    if let Err(error) = read_body_to_file(stream, leftover, content_length, &mut file).await {
        debug!(%error, "reading upload body failed");
        return write_error(stream, 400, "Bad Request", "incomplete request body").await;
    }
    drop(file);

    match crate::daemon::dispatch(
        "store.put",
        json!({"path": file_path.to_string_lossy()}),
        state,
    )
    .await
    {
        Ok(data) => {
            write_json_response(stream, 200, "OK", &json!({"ok": true, "data": data})).await
        }
        Err(error) => {
            write_json_response(
                stream,
                200,
                "OK",
                &json!({"ok": false, "error": format!("{error:#}")}),
            )
            .await
        }
    }
}

/// `GET /api/store/download?cid=<percent-encoded cid>`.
///
/// Unlike the POST routes, this does **not** require `x-mistl-ui`. Browsers
/// never attach custom headers to a plain navigation (`<a download>`,
/// `location.href = ...`), so requiring one would make the download button
/// itself unusable; the CSRF guard on POST routes exists to stop a hostile
/// page from *driving* the daemon (side effects), but a GET download has no
/// side effect beyond reading a file that already exists in the store, and
/// this server never sends `Access-Control-Allow-Origin`, so a hostile
/// cross-origin page that triggers the navigation still cannot read the
/// response bytes back into its own JavaScript. Only the Host allowlist
/// (DNS-rebinding guard) applies here.
async fn handle_store_download(
    stream: &mut TcpStream,
    head: &RequestHead,
    state: Arc<AppState>,
) -> io::Result<()> {
    let local_addr = stream.local_addr()?;
    if is_guard_denied(head, &local_addr, false) {
        return write_error(stream, 403, "Forbidden", "forbidden").await;
    }

    let query = head.path.split_once('?').map(|(_, q)| q).unwrap_or("");
    let cid = match parse_query_param(query, "cid") {
        Some(cid) if !cid.is_empty() => cid,
        _ => return write_error(stream, 400, "Bad Request", "cid query parameter required").await,
    };

    let dir = std::env::temp_dir().join(format!("mistl-download-{:016x}", rand::random::<u64>()));
    if let Err(error) = tokio::fs::create_dir_all(&dir).await {
        warn!(%error, dir = %dir.display(), "creating download temp dir failed");
        return write_error(
            stream,
            500,
            "Internal Server Error",
            "failed to create temp directory",
        )
        .await;
    }
    let output_path = dir.join("payload");

    let result = handle_store_download_inner(stream, &cid, &output_path, &state).await;
    if let Err(error) = tokio::fs::remove_dir_all(&dir).await {
        debug!(%error, dir = %dir.display(), "removing download temp dir failed");
    }
    result
}

async fn handle_store_download_inner(
    stream: &mut TcpStream,
    cid: &str,
    output_path: &Path,
    state: &Arc<AppState>,
) -> io::Result<()> {
    let data = match crate::daemon::dispatch(
        "store.get",
        json!({"id": cid, "output": output_path.to_string_lossy()}),
        state,
    )
    .await
    {
        Ok(data) => data,
        Err(error) => return write_error(stream, 404, "Not Found", &format!("{error:#}")).await,
    };
    let name = data
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("download");

    let mut file = match File::open(output_path).await {
        Ok(f) => f,
        Err(error) => {
            warn!(%error, path = %output_path.display(), "opening downloaded file failed");
            return write_error(
                stream,
                500,
                "Internal Server Error",
                "failed to read downloaded file",
            )
            .await;
        }
    };
    let content_length = match file.metadata().await {
        Ok(m) => m.len(),
        Err(error) => {
            warn!(%error, path = %output_path.display(), "stat of downloaded file failed");
            return write_error(
                stream,
                500,
                "Internal Server Error",
                "failed to stat downloaded file",
            )
            .await;
        }
    };

    let head = download_response_head(content_length, name);
    stream.write_all(head.as_bytes()).await?;
    let mut chunk = [0u8; STREAM_CHUNK_BYTES];
    loop {
        let n = file.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        stream.write_all(&chunk[..n]).await?;
    }
    stream.flush().await
}

/// `POST /api/store/sandbox-upload`: identical protocol to
/// `/api/store/upload` (body is the raw file bytes, name carried in the
/// `x-file-name` header, same size cap, same streamed-to-temp-file
/// approach), except the file lands in the path-jailed content sandbox via
/// `store.sandbox.import` instead of the content store via `store.put`.
async fn handle_store_sandbox_upload(
    stream: &mut TcpStream,
    head: &RequestHead,
    leftover: Vec<u8>,
    state: Arc<AppState>,
) -> io::Result<()> {
    // Same guards as /api/call: CSRF (custom header) + DNS-rebinding (Host).
    let local_addr = stream.local_addr()?;
    if is_guard_denied(head, &local_addr, true) {
        return write_error(stream, 403, "Forbidden", "forbidden").await;
    }

    let Ok(_slot) = UPLOAD_SLOTS.try_acquire() else {
        return write_error(
            stream,
            503,
            "Service Unavailable",
            "too many uploads in progress",
        )
        .await;
    };

    let Some(raw_name) = head.header("x-file-name") else {
        return write_error(stream, 400, "Bad Request", "x-file-name header required").await;
    };
    let Some(file_name) = percent_decode(raw_name) else {
        return write_error(
            stream,
            400,
            "Bad Request",
            "x-file-name is not validly percent-encoded UTF-8",
        )
        .await;
    };
    if let Err(reason) = validate_upload_filename(&file_name) {
        return write_error(stream, 400, "Bad Request", reason).await;
    }

    let content_length: u64 = match head.header("content-length") {
        Some(v) => match v.trim().parse() {
            Ok(n) => n,
            Err(_) => {
                return write_error(stream, 400, "Bad Request", "invalid Content-Length").await;
            }
        },
        None => {
            return write_error(stream, 411, "Length Required", "Content-Length required").await;
        }
    };
    if content_length > MAX_UPLOAD_BYTES {
        return write_error(stream, 413, "Payload Too Large", "upload too large").await;
    }

    let dir = std::env::temp_dir().join(format!(
        "mistl-sandbox-upload-{:016x}",
        rand::random::<u64>()
    ));
    if let Err(error) = tokio::fs::create_dir_all(&dir).await {
        warn!(%error, dir = %dir.display(), "creating upload temp dir failed");
        return write_error(
            stream,
            500,
            "Internal Server Error",
            "failed to create temp directory",
        )
        .await;
    }
    // `store.sandbox.import` names the imported sandbox entry after this
    // path's basename, so the temp file's basename must be the (sanitized)
    // client-supplied name, not a random temp name.
    let file_path = dir.join(&file_name);

    let result =
        handle_store_sandbox_upload_body(stream, leftover, content_length, &file_path, &state)
            .await;

    // Best-effort cleanup: the sandbox already copied the bytes it needs,
    // the temp copy is not useful afterward either way.
    if let Err(error) = tokio::fs::remove_dir_all(&dir).await {
        debug!(%error, dir = %dir.display(), "removing upload temp dir failed");
    }
    result
}

async fn handle_store_sandbox_upload_body(
    stream: &mut TcpStream,
    leftover: Vec<u8>,
    content_length: u64,
    file_path: &Path,
    state: &Arc<AppState>,
) -> io::Result<()> {
    let mut file = match File::create(file_path).await {
        Ok(f) => f,
        Err(error) => {
            warn!(%error, path = %file_path.display(), "creating upload file failed");
            return write_error(
                stream,
                500,
                "Internal Server Error",
                "failed to create upload file",
            )
            .await;
        }
    };
    if let Err(error) = read_body_to_file(stream, leftover, content_length, &mut file).await {
        debug!(%error, "reading upload body failed");
        return write_error(stream, 400, "Bad Request", "incomplete request body").await;
    }
    drop(file);

    match crate::daemon::dispatch(
        "store.sandbox.import",
        json!({"path": file_path.to_string_lossy()}),
        state,
    )
    .await
    {
        Ok(data) => {
            write_json_response(stream, 200, "OK", &json!({"ok": true, "data": data})).await
        }
        Err(error) => {
            write_json_response(
                stream,
                200,
                "OK",
                &json!({"ok": false, "error": format!("{error:#}")}),
            )
            .await
        }
    }
}

/// `GET /api/store/sandbox-download?path=<percent-encoded sandbox-relative path>`.
///
/// Mirrors `/api/store/download`: deliberately skips the `x-mistl-ui`
/// check. The same reasoning applies — a plain navigation (`<a download>`,
/// `location.href = ...`) can't attach a custom header so requiring one
/// would make the download button itself unusable; a GET here has no side
/// effect beyond reading a file that already exists in the sandbox; and
/// this server never sends `Access-Control-Allow-Origin`, so a hostile
/// cross-origin page that triggers the navigation still cannot read the
/// response bytes back into its own JavaScript. Sandbox files are
/// equivalent in sensitivity to store contents, so the same argument holds.
/// Only the Host allowlist (DNS-rebinding guard) applies here.
async fn handle_store_sandbox_download(
    stream: &mut TcpStream,
    head: &RequestHead,
    state: Arc<AppState>,
) -> io::Result<()> {
    let local_addr = stream.local_addr()?;
    if is_guard_denied(head, &local_addr, false) {
        return write_error(stream, 403, "Forbidden", "forbidden").await;
    }

    let query = head.path.split_once('?').map(|(_, q)| q).unwrap_or("");
    let path = match parse_query_param(query, "path") {
        Some(path) if !path.is_empty() => path,
        _ => return write_error(stream, 400, "Bad Request", "path query parameter required").await,
    };

    let dir = std::env::temp_dir().join(format!(
        "mistl-sandbox-download-{:016x}",
        rand::random::<u64>()
    ));
    if let Err(error) = tokio::fs::create_dir_all(&dir).await {
        warn!(%error, dir = %dir.display(), "creating download temp dir failed");
        return write_error(
            stream,
            500,
            "Internal Server Error",
            "failed to create temp directory",
        )
        .await;
    }
    let output_path = dir.join("payload");

    let result = handle_store_sandbox_download_inner(stream, &path, &output_path, &state).await;
    if let Err(error) = tokio::fs::remove_dir_all(&dir).await {
        debug!(%error, dir = %dir.display(), "removing download temp dir failed");
    }
    result
}

async fn handle_store_sandbox_download_inner(
    stream: &mut TcpStream,
    path: &str,
    output_path: &Path,
    state: &Arc<AppState>,
) -> io::Result<()> {
    let data = match crate::daemon::dispatch(
        "store.sandbox.export",
        json!({"path": path, "output": output_path.to_string_lossy()}),
        state,
    )
    .await
    {
        Ok(data) => data,
        Err(error) => return write_error(stream, 404, "Not Found", &format!("{error:#}")).await,
    };
    let name = data
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("download");

    let mut file = match File::open(output_path).await {
        Ok(f) => f,
        Err(error) => {
            warn!(%error, path = %output_path.display(), "opening downloaded file failed");
            return write_error(
                stream,
                500,
                "Internal Server Error",
                "failed to read downloaded file",
            )
            .await;
        }
    };
    let content_length = match file.metadata().await {
        Ok(m) => m.len(),
        Err(error) => {
            warn!(%error, path = %output_path.display(), "stat of downloaded file failed");
            return write_error(
                stream,
                500,
                "Internal Server Error",
                "failed to stat downloaded file",
            )
            .await;
        }
    };

    let head = download_response_head(content_length, name);
    stream.write_all(head.as_bytes()).await?;
    let mut chunk = [0u8; STREAM_CHUNK_BYTES];
    loop {
        let n = file.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        stream.write_all(&chunk[..n]).await?;
    }
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    // -- find_header_end --------------------------------------------------

    #[test]
    fn find_header_end_crlf() {
        let buf = b"GET / HTTP/1.1\r\nHost: x\r\n\r\nbody";
        let pos = find_header_end(buf).expect("terminator found");
        assert_eq!(&buf[pos..], b"body");
    }

    #[test]
    fn find_header_end_bare_lf() {
        let buf = b"GET / HTTP/1.1\nHost: x\n\nbody";
        let pos = find_header_end(buf).expect("terminator found");
        assert_eq!(&buf[pos..], b"body");
    }

    #[test]
    fn find_header_end_missing_terminator_is_none() {
        let buf = b"GET / HTTP/1.1\r\nHost: x\r\n";
        assert_eq!(find_header_end(buf), None);
    }

    // -- parse_head ---------------------------------------------------------

    #[test]
    fn parse_head_basic() {
        let head =
            parse_head(b"POST /api/call HTTP/1.1\r\nHost: localhost\r\nContent-Length: 3\r\n\r\n")
                .unwrap();
        assert_eq!(head.method, "POST");
        assert_eq!(head.path, "/api/call");
        assert_eq!(head.header("host"), Some("localhost"));
        assert_eq!(head.header("content-length"), Some("3"));
    }

    #[test]
    fn parse_head_header_lookup_is_case_insensitive() {
        let head = parse_head(b"POST /api/call HTTP/1.1\r\nX-Mistl-UI: 1\r\n\r\n").unwrap();
        assert_eq!(head.header("x-mistl-ui"), Some("1"));
        assert_eq!(head.header("X-MISTL-UI"), Some("1"));
    }

    #[test]
    fn parse_head_rejects_empty_request_line() {
        assert!(parse_head(b"\r\n\r\n").is_none());
    }

    // -- host_is_allowed ------------------------------------------------------

    fn addr(s: &str) -> std::net::SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn host_allows_loopback_v4_with_and_without_port() {
        let local = addr("127.0.0.1:6480");
        assert!(host_is_allowed("127.0.0.1", &local));
        assert!(host_is_allowed("127.0.0.1:8080", &local));
    }

    #[test]
    fn host_allows_localhost_case_insensitive_with_port() {
        let local = addr("127.0.0.1:6480");
        assert!(host_is_allowed("localhost", &local));
        assert!(host_is_allowed("LOCALHOST:3000", &local));
    }

    #[test]
    fn host_allows_ipv6_loopback_with_and_without_port() {
        let local = addr("127.0.0.1:6480");
        assert!(host_is_allowed("[::1]", &local));
        assert!(host_is_allowed("[::1]:8080", &local));
    }

    #[test]
    fn host_rejects_non_loopback_names() {
        let local = addr("127.0.0.1:6480");
        assert!(!host_is_allowed("evil.com", &local));
        assert!(!host_is_allowed("127.0.0.1.evil.com", &local));
        assert!(!host_is_allowed("[::2]", &local));
        assert!(!host_is_allowed("", &local));
    }

    #[test]
    fn host_allows_literal_match_of_local_addr_for_lan_binds() {
        // `ui.listen`/`--host` bound to 0.0.0.0 (or a specific LAN IP): the
        // accepted connection's local_addr is the concrete interface IP a
        // client actually reached, and a Host header naming that same IP
        // (with or without the matching port) is accepted.
        let local = addr("192.168.1.50:6480");
        assert!(host_is_allowed("192.168.1.50:6480", &local));
        assert!(host_is_allowed("192.168.1.50", &local));
    }

    #[test]
    fn host_rejects_mismatched_ip_or_port_against_local_addr() {
        let local = addr("192.168.1.50:6480");
        assert!(!host_is_allowed("10.0.0.5:6480", &local));
        assert!(!host_is_allowed("192.168.1.50:9999", &local));
    }

    // -- is_guard_denied ------------------------------------------------------

    fn head_with(headers: &[(&str, &str)]) -> RequestHead {
        RequestHead {
            method: "POST".into(),
            path: "/api/call".into(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
                .collect(),
        }
    }

    #[test]
    fn guard_passes_a_well_formed_dashboard_call() {
        let head = head_with(&[("x-mistl-ui", "1"), ("host", "127.0.0.1:6480")]);
        assert!(!is_guard_denied(&head, &addr("127.0.0.1:6480"), true));
    }

    #[test]
    fn guard_denies_a_call_without_the_csrf_header() {
        let head = head_with(&[("host", "127.0.0.1:6480")]);
        assert!(is_guard_denied(&head, &addr("127.0.0.1:6480"), true));
    }

    #[test]
    fn guard_denies_a_call_from_a_disallowed_host() {
        let head = head_with(&[("x-mistl-ui", "1"), ("host", "evil.com")]);
        assert!(is_guard_denied(&head, &addr("127.0.0.1:6480"), true));
    }

    #[test]
    fn guard_without_the_header_requirement_still_enforces_host() {
        // The download endpoints skip the CSRF header on purpose (a plain
        // navigation can't attach one) but must keep the Host allowlist.
        let head = head_with(&[("host", "127.0.0.1:6480")]);
        assert!(!is_guard_denied(&head, &addr("127.0.0.1:6480"), false));
        let head = head_with(&[("host", "evil.com")]);
        assert!(is_guard_denied(&head, &addr("127.0.0.1:6480"), false));
    }

    #[test]
    fn escrow_download_names_are_portable() {
        assert_eq!(file_safe("tce-ab.c_d"), "tce-ab.c_d");
        assert_eq!(file_safe("app/room:1"), "app_room_1");
    }

    #[test]
    fn escrow_export_query_preserves_repeated_rooms() {
        assert_eq!(escrow_room_filter("/api/escrow/export"), Some(None));
        assert_eq!(escrow_room_filter("/api/escrow/export?other=x"), Some(None));
        assert_eq!(
            escrow_room_filter("/api/escrow/export?room=a%20b&room=c%2Fd"),
            Some(Some(vec!["a b".into(), "c/d".into()]))
        );
        for query in ["room=bad%zz", "room=", "room", "room=ok&room=%ff"] {
            assert_eq!(
                escrow_room_filter(&format!("/api/escrow/export?{query}")),
                None
            );
        }
    }

    #[tokio::test]
    async fn escrow_transfer_routes_enforce_guards_and_upload_limits() {
        for (export, ui, host, length, status) in [
            (false, false, "localhost", None, 403),
            (false, true, "evil.com", None, 403),
            (false, true, "localhost", None, 411),
            (false, true, "localhost", Some("invalid".to_string()), 400),
            (
                false,
                true,
                "localhost",
                Some((MAX_UPLOAD_BYTES + 1).to_string()),
                413,
            ),
            (true, false, "evil.com", None, 403),
            (true, false, "localhost", None, 400),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let mut head = head_with(&[("host", host)]);
            head.path = if export {
                "/api/escrow/export?room=%zz"
            } else {
                "/api/escrow/import"
            }
            .into();
            if ui {
                head.headers.push(("x-mistl-ui".into(), "1".into()));
            }
            if let Some(length) = length {
                head.headers.push(("content-length".into(), length));
            }
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let state = AppState::for_test();
                if export {
                    handle_escrow_export(&mut socket, &head, state)
                        .await
                        .unwrap();
                } else {
                    handle_escrow_import(&mut socket, &head, Vec::new(), state)
                        .await
                        .unwrap();
                }
            });
            let mut client = TcpStream::connect(address).await.unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            server.await.unwrap();
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status} ")),
                "{response}"
            );
        }
    }

    #[tokio::test]
    async fn local_model_search_requires_direct_authenticated_browser_and_valid_options() {
        for (cookie, ui, current, tunneled, args, status) in [
            (false, true, true, false, json!({}), 401),
            (true, false, true, false, json!({}), 403),
            (true, true, false, false, json!({}), 409),
            (true, true, true, true, json!({}), 403),
            (
                true,
                true,
                true,
                false,
                json!({"query": "x".repeat(129)}),
                400,
            ),
            (
                true,
                true,
                true,
                false,
                json!({"filters":{"fit":true,"all":true}}),
                400,
            ),
            (
                true,
                true,
                true,
                false,
                json!({"query":"qwen","filters":{"fastest":true}}),
                200,
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                handle_connection_inner(
                    &mut socket,
                    AppState::for_test(),
                    "test-instance",
                    "token",
                )
                .await
                .unwrap();
            });
            let mut client = TcpStream::connect(addr).await.unwrap();
            let _origin =
                tunneled.then(|| crate::tunnel::origin::register(client.local_addr().unwrap()));
            let body = serde_json::to_string(&json!({"cmd":"lm.search","args":args})).unwrap();
            let cookie = if cookie {
                format!("Cookie: mistl_session_{}=token\r\n", addr.port())
            } else {
                String::new()
            };
            let ui = if ui { "X-Mistl-UI: 1\r\n" } else { "" };
            let page = if current {
                page_identity()
            } else {
                "other".into()
            };
            client.write_all(format!(
                "POST /api/call HTTP/1.1\r\nHost: localhost\r\n{cookie}{ui}X-Mistl-Instance: {page}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ).as_bytes()).await.unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            server.await.unwrap();
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status} ")),
                "{response}"
            );
            if status == 200 {
                let result: Value =
                    serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
                assert_eq!(result["ok"], true);
                assert_eq!(result["data"]["query"], "qwen");
                assert!(result["data"]["hardware"]["gpus"].is_array());
                let rows = result["data"]["recommendation"]["candidates"]
                    .as_array()
                    .unwrap();
                assert!(!rows.is_empty());
                assert!(
                    rows.iter()
                        .all(|row| row["model"].as_str().unwrap().starts_with("qwen"))
                );
            }
        }
    }

    // -- response framing -----------------------------------------------------

    #[test]
    fn response_head_has_expected_framing() {
        let head = response_head(200, "OK", "application/json", 5);
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(head.contains("Content-Type: application/json\r\n"));
        assert!(head.contains("Content-Length: 5\r\n"));
        assert!(head.contains("Connection: close\r\n"));
        assert!(head.ends_with("\r\n\r\n"));
    }

    // -- socket-level requests and responses ----------------------------------

    async fn dashboard_request(path: &str, authorized: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            handle_connection_inner(&mut socket, AppState::for_test(), "test-instance", "token")
                .await
                .unwrap();
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        let cookie = if authorized {
            format!("Cookie: mistl_session_{}=token\r\n", addr.port())
        } else {
            String::new()
        };
        client
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n{cookie}\r\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        server.await.unwrap();
        response
    }

    #[tokio::test]
    async fn media_download_requires_session() {
        let response = dashboard_request(
            "/api/ai/media/media_00000000000000000000000000000000/0",
            false,
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 401 "), "{response}");
    }

    #[tokio::test]
    async fn media_download_attachment_inline_and_not_found() {
        let dir =
            std::env::temp_dir().join(format!("mistl-media-web-test-{}", uuid::Uuid::new_v4()));
        let id = "media_1234567890abcdef1234567890abcdef";
        std::fs::create_dir_all(dir.join(id)).unwrap();
        std::fs::write(dir.join(id).join("0.mp4"), b"video").unwrap();
        crate::statefile::write(&dir, "index.json", &json!({"jobs":[{
            "id":id, "status":"completed", "files":[{"index":0,"name":"0.mp4","mime":"video/mp4","bytes":5}]
        }]})).unwrap();
        for (path, status, inline) in [
            (format!("/api/ai/media/{id}/0"), 200, false),
            (format!("/api/ai/media/{id}/0?inline=1"), 200, true),
            (format!("/api/ai/media/{id}/1"), 404, false),
            (
                "/api/ai/media/media_00000000000000000000000000000000/0".into(),
                404,
                false,
            ),
            ("/api/ai/media/../0".into(), 404, false),
            (format!("/api/ai/media/{id}/../index.json"), 404, false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let download_dir = dir.clone();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                handle_media_download(&mut socket, &path, &download_dir)
                    .await
                    .unwrap();
            });
            let mut client = TcpStream::connect(addr).await.unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            server.await.unwrap();
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status} ")),
                "{response}"
            );
            let (headers, body) = response.split_once("\r\n\r\n").unwrap();
            if status == 200 {
                assert!(headers.contains("Content-Type: video/mp4\r\n"), "{headers}");
                assert!(headers.contains("Content-Length: 5\r\n"), "{headers}");
                assert_eq!(
                    headers.contains(
                        "Content-Disposition: attachment; filename=\"mistl-12345678-0.mp4\"\r\n"
                    ),
                    !inline
                );
                assert_eq!(body, "video");
            } else {
                assert!(headers.contains("Content-Type: application/json\r\n"));
                assert_eq!(serde_json::from_str::<Value>(body).unwrap()["ok"], false);
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn dashboard_api_uses_tunnel_origin_for_vm_authorization() {
        for tunneled in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                handle_connection_inner(
                    &mut socket,
                    AppState::for_test(),
                    "test-instance",
                    "token",
                )
                .await
                .unwrap();
            });
            let mut client = TcpStream::connect(addr).await.unwrap();
            let _origin =
                tunneled.then(|| crate::tunnel::origin::register(client.local_addr().unwrap()));
            let body = r#"{"cmd":"vm.stop"}"#;
            let request = format!(
                "POST /api/call HTTP/1.1\r\nHost: localhost\r\nCookie: mistl_session_{}=token\r\n\
                 X-Mistl-UI: 1\r\nX-Mistl-Instance: {}\r\nContent-Length: {}\r\n\r\n{body}",
                addr.port(),
                page_identity(),
                body.len(),
            );
            client.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            server.await.unwrap();

            assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
            let data: Value =
                serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(data["ok"], false);
            let error = data["error"].as_str().unwrap();
            let expected = if tunneled {
                "remote dashboard session"
            } else {
                "requires a server id"
            };
            assert!(error.contains(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn dashboard_assets_and_fingerprint_require_a_session() {
        for path in ["/", "/assets/features/authz.js", "/api/dev/instance"] {
            let response = dashboard_request(path, false).await;
            assert!(response.starts_with("HTTP/1.1 401 "), "{path}");
        }
        for path in [
            "/assets/features/../../.env",
            "/assets/samples/first-run/desk-garden.md",
            "/assets/index.html",
        ] {
            let response = dashboard_request(path, true).await;
            assert!(response.starts_with("HTTP/1.1 404 "), "{path}");
        }

        let html = dashboard_request("/", true).await;
        assert!(html.starts_with("HTTP/1.1 200 "));
        assert!(html.contains("Cache-Control: no-cache\r\n"));
        assert!(html.contains(&format!("Content-Security-Policy: {CSP}\r\n")));
        assert!(html.contains("X-Content-Type-Options: nosniff\r\n"));
        assert_eq!(
            html.contains("window.mistlAssetFingerprint="),
            cfg!(debug_assertions)
        );
        assert_eq!(html.contains("/api/dev/instance"), cfg!(debug_assertions));

        let feature = dashboard_request("/assets/features/authz.js", true).await;
        assert!(feature.starts_with("HTTP/1.1 200 "));
        assert!(feature.contains("Content-Type: text/javascript; charset=utf-8\r\n"));
        assert!(feature.contains("Cache-Control: no-cache\r\n"));
        assert!(feature.contains("X-Content-Type-Options: nosniff\r\n"));

        let response = dashboard_request("/api/dev/instance", true).await;
        let body = response.split_once("\r\n\r\n").unwrap().1;
        let json: Value = serde_json::from_str(body).unwrap();
        assert_eq!(json["data"]["instance"], "test-instance");
        assert_eq!(json["data"]["assets"].is_string(), cfg!(debug_assertions));
    }

    #[tokio::test]
    async fn feature_response_revalidates_scripts_with_exact_length() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            write_feature_response(&mut socket, "text/javascript; charset=utf-8", b"/* UI */")
                .await
                .unwrap();
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        server.await.unwrap();
        assert!(response.contains("Content-Type: text/javascript; charset=utf-8\r\n"));
        assert!(response.contains("Content-Length: 8\r\n"));
        assert!(response.contains("Cache-Control: no-cache\r\n"));
        assert!(response.contains("X-Content-Type-Options: nosniff\r\n"));
        assert!(response.ends_with("\r\n\r\n/* UI */"));
    }

    #[tokio::test]
    async fn read_request_head_splits_leftover_body_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request_head(&mut socket).await
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"POST /api/call HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello")
            .await
            .unwrap();

        let (head, leftover) = server.await.unwrap().unwrap().unwrap();
        assert_eq!(head.method, "POST");
        assert_eq!(head.path, "/api/call");
        assert_eq!(leftover, b"hello");
    }

    #[tokio::test]
    async fn read_request_head_rejects_oversized_header_section() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request_head(&mut socket).await
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        // No blank-line terminator anywhere, so the cap must trip.
        let junk = vec![b'a'; MAX_HEADER_BYTES + 1];
        client.write_all(&junk).await.unwrap();

        let result = server.await.unwrap();
        assert!(result.is_err());
    }

    // -- percent_decode ------------------------------------------------------

    #[test]
    fn percent_decode_roundtrip_ascii() {
        assert_eq!(
            percent_decode("hello%20world").as_deref(),
            Some("hello world")
        );
    }

    #[test]
    fn percent_decode_roundtrip_multibyte_utf8() {
        // "caf\u{e9} \u{1F600}.txt" percent-encoded (UTF-8 bytes escaped).
        let encoded = "caf%C3%A9%20%F0%9F%98%80.txt";
        assert_eq!(
            percent_decode(encoded).as_deref(),
            Some("caf\u{e9} \u{1f600}.txt")
        );
    }

    #[test]
    fn percent_decode_rejects_truncated_escape() {
        // A trailing `%` with fewer than two hex digits after it must fail,
        // not silently pass the `%` through.
        assert_eq!(percent_decode("bad%2"), None);
        assert_eq!(percent_decode("bad%"), None);
    }

    #[test]
    fn percent_decode_rejects_non_hex_escape() {
        assert_eq!(percent_decode("bad%zz"), None);
    }

    // -- validate_upload_filename ---------------------------------------------

    #[test]
    fn validate_upload_filename_accept_reject_table() {
        let accept = [
            "report.pdf",
            "photo (1).jpg",
            "\u{e9}t\u{e9}.txt",
            "no-extension",
            "COM0.txt",
            "COM10",
            "console.txt",
            "aux2",
        ];
        for name in accept {
            assert!(
                validate_upload_filename(name).is_ok(),
                "expected {name:?} to be accepted"
            );
        }

        let reject = [
            "",
            "..",
            "../escape.txt",
            "a/b.txt",
            "a\\b.txt",
            "..\\escape.txt",
            "weird<name.txt",
            "weird>name.txt",
            "weird:name.txt",
            "weird\"name.txt",
            "weird|name.txt",
            "weird?name.txt",
            "weird*name.txt",
            "with\ncontrol.txt",
            "with\0nul.txt",
            "CON",
            "con.txt",
            "Nul.tar.gz",
            "COM1",
            "lpt9.log",
            "aux .txt",
            "trailing.",
            "trailing ",
        ];
        for name in reject {
            assert!(
                validate_upload_filename(name).is_err(),
                "expected {name:?} to be rejected"
            );
        }
    }

    #[test]
    fn validate_upload_filename_rejects_overlong_names() {
        assert!(validate_upload_filename(&"a".repeat(255)).is_ok());
        assert!(validate_upload_filename(&"a".repeat(256)).is_err());
    }

    // -- is_authorized ---------------------------------------------------------

    #[test]
    fn is_authorized_needs_the_session_cookie() {
        let ok = head_with(&[("cookie", "x=1; mistl_session_6480=tok")]);
        assert!(is_authorized(&ok, "tok", 6480));
        assert!(!is_authorized(&ok, "other", 6480));
        assert!(!is_authorized(&ok, "tok", 6481));
        assert!(!is_authorized(&head_with(&[]), "tok", 6480));
        // The token must not be accepted from a header or the wrong cookie.
        assert!(!is_authorized(
            &head_with(&[("cookie", "session=tok")]),
            "tok",
            6480
        ));
        assert!(!is_authorized(
            &head_with(&[("x-mistl-session", "tok")]),
            "tok",
            6480
        ));
    }

    #[test]
    fn html_response_carries_security_headers() {
        assert!(CSP.contains("frame-ancestors 'none'"));
        assert!(CSP.contains("connect-src 'self'"));
    }

    // -- parse_query_param -----------------------------------------------------

    #[test]
    fn parse_query_param_finds_and_decodes_value() {
        assert_eq!(
            parse_query_param("cid=abc%20def&x=1", "cid").as_deref(),
            Some("abc def")
        );
    }

    #[test]
    fn parse_query_param_is_none_for_a_missing_key_or_an_empty_query() {
        assert_eq!(parse_query_param("x=1&y=2", "cid"), None);
        assert_eq!(parse_query_param("", "cid"), None);
    }

    #[test]
    fn parse_query_param_malformed_value_is_none() {
        assert_eq!(parse_query_param("cid=bad%zz", "cid"), None);
    }

    // -- download_response_head -------------------------------------------------

    #[test]
    fn download_response_head_has_expected_framing_and_disposition() {
        let head = download_response_head(42, "r\u{e9}sum\u{e9}.pdf");
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(head.contains("Content-Type: application/octet-stream\r\n"));
        assert!(head.contains("Content-Length: 42\r\n"));
        assert!(head.contains("filename=\"download\""));
        assert!(head.contains("filename*=UTF-8''r%C3%A9sum%C3%A9.pdf"));
        assert!(head.ends_with("\r\n\r\n"));
    }
}
