//! Exercise the executable and the real IPC attach protocol, using only an
//! isolated offline daemon instance. Never address an installed daemon.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn command(root: &Path, instance: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mistl"));
    cmd.args(["--instance", instance, "--no-tray", "--state-dir"])
        .arg(root);
    cmd
}

#[test]
fn cli_attaches_to_daemon_and_stdout_is_only_mcp_json() {
    // Stable startup may configure login autostart. Keep this test strictly
    // on the development channel, even for a release-profile test run.
    if env!("MISTL_CHANNEL") != "dev" {
        return;
    }
    let instance = format!("mcp-test-{}", uuid::Uuid::new_v4().simple());
    let root = Scratch(std::env::temp_dir().join(&instance));
    let base = root.0.join(env!("MISTL_CHANNEL")).join(&instance);
    let config = base.join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        "[ui]\nenabled = false\n[web]\nenabled = false\n",
    )
    .unwrap();
    let missing = command(&root.0, &instance)
        .arg("mcp")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(missing.stdout.is_empty());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("daemon is not running"));

    let mut daemon = Process(
        command(&root.0, &instance)
            .args(["daemon", "run"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while !base.join("data/daemon.json").exists() {
        assert!(
            daemon.0.try_wait().unwrap().is_none(),
            "isolated daemon exited"
        );
        assert!(
            Instant::now() < deadline,
            "daemon did not publish IPC discovery"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut cli = Process(
        command(&root.0, &instance)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut input = cli.0.stdin.take().unwrap();
    let output = cli.0.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let mut send = |message: Value| {
        writeln!(input, "{message}").unwrap();
        input.flush().unwrap();
    };
    let recv = || -> Value {
        let line = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("no MCP response");
        serde_json::from_str(&line).expect("stdout contains non-MCP output")
    };
    send(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","clientInfo":{"name":"test","version":"1"},"capabilities":{}}}),
    );
    let response = recv();
    assert_eq!(response["id"], 1);
    assert_eq!(response["result"]["protocolVersion"], "2025-11-25");
    send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
    assert_eq!(
        recv(),
        json!({"jsonrpc":"2.0","id":2,"result":{"tools":[]}})
    );
    drop(input);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = cli.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(Instant::now() < deadline, "MCP CLI did not exit on EOF");
        std::thread::sleep(Duration::from_millis(20));
    }
    reader.join().unwrap();
    assert!(rx.try_recv().is_err(), "unexpected extra stdout");
    assert!(
        daemon.0.try_wait().unwrap().is_none(),
        "Agent EOF stopped the daemon"
    );
}
