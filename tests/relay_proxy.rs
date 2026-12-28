//! The embedded relay reaches external relays through `HTTPS_PROXY`, except
//! those in `NO_PROXY`, in a daemon that a client command started by itself:
//! the daemon must get the variables from that command and keep them when it
//! restarts. Real daemon, loopback only.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

const TIMEOUT: Duration = Duration::from_secs(60);
const VARIABLES: [&str; 8] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

struct Node(PathBuf);

impl Node {
    /// A command from a shell without any proxy variables.
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mistl"));
        command
            .arg("--state-dir")
            .arg(&self.0)
            .args(["--instance", "proxy", "--no-tray"])
            .env("HOME", &self.0)
            .env_remove("RUST_LOG")
            .stdin(Stdio::null());
        for name in VARIABLES {
            command.env_remove(name);
        }
        command
    }

    fn log(&self) -> String {
        std::fs::read(self.0.join("dev/proxy/data/daemon.log"))
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    }

    fn check(&self, output: Output) -> String {
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stderr),
            self.log()
        );
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        // The daemon is not a child of this test. `daemon stop` never starts one.
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            match self.command().args(["daemon", "stop"]).output() {
                Ok(output)
                    if !String::from_utf8_lossy(&output.stderr)
                        .contains("daemon is not running") =>
                {
                    std::thread::sleep(Duration::from_millis(100));
                }
                _ => break,
            }
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A proxy that refuses every request and reports its first line.
fn proxy() -> (u16, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            let Some(Ok(request)) = lines.next() else {
                continue;
            };
            for line in lines {
                if line.is_ok_and(|line| !line.is_empty()) {
                    continue;
                }
                break;
            }
            let _ = tx.send(request);
            let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
        }
    });
    (port, rx)
}

fn write_state(base: &Path, closed: u16) {
    for dir in ["config", "data"] {
        std::fs::create_dir_all(base.join(dir)).unwrap();
    }
    std::fs::write(
        base.join("config/config.toml"),
        format!(
            "[update]\nauto_check = false\nauto_apply = false\n[ui]\nenabled = false\n\
             [web]\nenabled = false\n[ai]\napi_listen = \"127.0.0.1:0\"\n\
             [network]\nice_servers = []\nsignaling_relays = [\"ws://127.0.0.1:{closed}\"]\n\
             [nostr]\nenabled = true\nlisten = \"127.0.0.1:0\"\nrooms = []\n\
             signaling_bridge = false\n\
             upstreams = [\"wss://relay.proxied.invalid\", \"wss://relay.direct.invalid\"]\n"
        ),
    )
    .unwrap();
    std::fs::write(
        base.join("data/network-state.json"),
        r#"{"schema":1,"enabled":true}"#,
    )
    .unwrap();
}

#[test]
fn an_auto_started_daemon_reaches_external_relays_through_the_proxy() {
    if env!("MISTL_CHANNEL") != "dev" {
        return eprintln!("SKIPPED: needs a dev-channel build");
    }
    let root = std::env::temp_dir().join(format!("mistl-proxy-{}", uuid::Uuid::new_v4().simple()));
    let node = Node(root);
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    write_state(&node.0.join("dev/proxy"), closed);
    let (port, requests) = proxy();
    let expected = "CONNECT relay.proxied.invalid:443 HTTP/1.1";

    // No daemon runs yet, so this command starts one.
    node.check(
        node.command()
            .args(["nostr", "status", "--json"])
            .env("HTTPS_PROXY", format!("http://127.0.0.1:{port}"))
            .env("NO_PROXY", "direct.invalid")
            .output()
            .unwrap(),
    );
    let request = requests.recv_timeout(TIMEOUT);
    assert_eq!(request.as_deref(), Ok(expected), "{}", node.log());

    let deadline = Instant::now() + TIMEOUT;
    let errors = loop {
        let output = node
            .command()
            .args(["nostr", "status", "--json"])
            .output()
            .unwrap();
        let status: Value = serde_json::from_str(&node.check(output)).unwrap();
        let relays = status["upstreams"]["relays"].as_array().cloned();
        let errors: Vec<_> = relays
            .unwrap_or_default()
            .iter()
            .filter_map(|relay| relay["error"].as_str().map(str::to_owned))
            .collect();
        if errors.len() == 2 {
            break errors;
        }
        assert!(Instant::now() < deadline, "{status}\n{}", node.log());
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(
        errors[0].starts_with("proxy http://127.0.0.1"),
        "{errors:?}"
    );
    assert!(!errors[1].contains("proxy"), "{errors:?}");

    // A restart keeps the daemon's variables, not those of the command.
    node.check(node.command().args(["daemon", "restart"]).output().unwrap());
    while requests.try_recv().is_ok() {}
    let request = requests.recv_timeout(TIMEOUT);
    assert_eq!(request.as_deref(), Ok(expected), "{}", node.log());
    assert!(requests.try_iter().all(|request| request == expected));
}
