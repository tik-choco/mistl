//! `mistl network status` names the reason for each signaling relay that cannot
//! be reached, and a room that is not joined is not sent to. A real daemon with
//! the real mistlib, loopback only: the reasons are read from mistlib's log lines.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

struct Daemon(Child);

impl Daemon {
    fn assert_running(&mut self, log: &dyn Fn() -> String) {
        if let Some(exit) = self.0.try_wait().unwrap() {
            panic!("the test's daemon exited: {exit}\n{}", log());
        }
    }

    /// Waits until this very process answers. Most commands start a daemon when
    /// none answers, which would then compete with this one for the instance;
    /// `daemon status` never does.
    fn wait_ready(&mut self, root: &Path, log: &dyn Fn() -> String) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            self.assert_running(log);
            let output = command(root).args(["daemon", "status"]).output().unwrap();
            if output.status.success() {
                let status: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(status["pid"], self.0.id(), "another daemon: {status}");
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the daemon did not become ready: {}\n{}",
                String::from_utf8_lossy(&output.stderr),
                log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mistl"));
    command
        .arg("--state-dir")
        .arg(root)
        .args(["--instance", "relays", "--no-tray"])
        .env("HOME", root)
        .env_remove("RUST_LOG")
        .stdin(Stdio::null());
    command
}

/// Answers every connection with `reply` and returns the port.
fn serve(reply: &'static [u8]) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.read(&mut [0; 4096]);
            let _ = stream.write_all(reply);
        }
    });
    port
}

#[test]
fn network_status_gives_the_reason_for_each_relay() {
    if env!("MISTL_CHANNEL") != "dev" {
        return eprintln!("SKIPPED: needs a dev-channel build");
    }
    let root = std::env::temp_dir().join(format!("mistl-relays-{}", uuid::Uuid::new_v4().simple()));
    let base = root.join("dev/relays");
    for dir in ["config", "data"] {
        std::fs::create_dir_all(base.join(dir)).unwrap();
    }
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let forbidden = serve(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
    let not_tls = serve(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
    let expected = [
        (format!("ws://127.0.0.1:{closed}"), "refused"),
        (format!("ws://127.0.0.1:{forbidden}"), "http"),
        (format!("wss://127.0.0.1:{not_tls}"), "tls"),
        ("ws://relay.invalid:9".to_string(), "dns"),
    ];
    let urls: Vec<_> = expected
        .iter()
        .map(|(relay, _)| format!("\"{relay}/dummy-path\""))
        .collect();
    std::fs::write(
        base.join("config/config.toml"),
        format!(
            "[update]\nauto_check = false\nauto_apply = false\n[ui]\nenabled = false\n\
             [web]\nenabled = false\n[ai]\napi_listen = \"127.0.0.1:0\"\n\
             [network]\nice_servers = []\nsignaling_relays = [{}]\n",
            urls.join(", ")
        ),
    )
    .unwrap();
    std::fs::write(
        base.join("data/network-state.json"),
        r#"{"schema":1,"enabled":true}"#,
    )
    .unwrap();
    let log_path = root.join("log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut daemon = Daemon(
        command(&root)
            .args(["daemon", "run"])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let read_log = || String::from_utf8_lossy(&std::fs::read(&log_path).unwrap()).into_owned();
    daemon.wait_ready(&root, &read_log);

    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        daemon.assert_running(&read_log);
        let output = command(&root).args(["network", "status"]).output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let status: Value = serde_json::from_str(&text).unwrap_or_default();
        let failed = |relays: &Vec<Value>| {
            relays.len() == expected.len() && relays.iter().all(|r| r["state"] == "failed")
        };
        if status["relays"].as_array().is_some_and(failed)
            && status["join_errors"]
                .as_array()
                .is_some_and(|e| !e.is_empty())
        {
            break status;
        }
        assert!(Instant::now() < deadline, "{text}\n{}", read_log());
        std::thread::sleep(Duration::from_millis(200));
    };
    for (relay, reason) in &expected {
        let entry = status["relays"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["relay"] == relay.as_str())
            .unwrap_or_else(|| panic!("{relay}: {status}"));
        assert_eq!(entry["reason"], *reason, "{status}");
        let join_error = status["join_errors"][0]["error"].as_str().unwrap();
        assert!(join_error.contains(relay.as_str()), "{join_error}");
    }
    assert!(!status.to_string().contains("dummy-path"), "{status}");

    // Several of the MCP hello's 2 s intervals.
    std::thread::sleep(Duration::from_secs(7));
    let log = read_log();
    assert!(!log.contains("is not joined"), "{log}");
    assert!(log.contains("could not join the room"), "{log}");

    drop(daemon);
    let _ = std::fs::remove_dir_all(&root);
}
