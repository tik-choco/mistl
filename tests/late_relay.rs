//! A tunnel whose signaling relay is missing when the daemon starts has to join
//! its room by itself once the relay is there. Real daemons, loopback only: the
//! relay is the embedded Nostr relay of a second one. Traffic between two nodes
//! needs a network interface and is covered by `scripts/test-tunnel-reconnect.mjs`.

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

/// The state directory of this test, removed on failure too. Declared before the
/// daemons, so it is dropped after them.
struct Root(PathBuf);

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Daemon {
    root: PathBuf,
    name: &'static str,
    child: Child,
}

impl Daemon {
    /// Starts a daemon with external connections on and `config` added.
    fn start(root: &Path, name: &'static str, config: &str) -> Self {
        let base = root.join("dev").join(name);
        for dir in ["config", "data"] {
            std::fs::create_dir_all(base.join(dir)).unwrap();
        }
        let common = "[update]\nauto_check = false\nauto_apply = false\n\
                      [ui]\nenabled = false\n[web]\nenabled = false\n";
        std::fs::write(base.join("config/config.toml"), format!("{common}{config}")).unwrap();
        std::fs::write(
            base.join("data/network-state.json"),
            r#"{"schema":1,"enabled":true}"#,
        )
        .unwrap();
        let log = std::fs::File::create(root.join(format!("{name}.log"))).unwrap();
        let child = command(root, name)
            .args(["daemon", "run"])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        Self {
            root: root.to_path_buf(),
            name,
            child,
        }
    }

    fn log(&self) -> String {
        let log = std::fs::read(self.root.join(format!("{}.log", self.name))).unwrap_or_default();
        String::from_utf8_lossy(&log).into_owned()
    }

    /// Runs a command against this daemon.
    fn ask(&self, args: &[&str]) -> Output {
        command(&self.root, self.name).args(args).output().unwrap()
    }

    fn assert_running(&mut self) {
        if let Some(exit) = self.child.try_wait().unwrap() {
            panic!("{} exited: {exit}\n{}", self.name, self.log());
        }
    }

    /// Waits until this very process answers. Most commands start a daemon when
    /// none answers, which would then compete with this one for the instance;
    /// `daemon status` never does.
    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            self.assert_running();
            let output = self.ask(&["daemon", "status"]);
            if output.status.success() {
                let status: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(
                    status["pid"],
                    self.child.id(),
                    "another daemon answers for {}: {status}\n{}",
                    self.name,
                    self.log()
                );
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{} did not become ready: {}\n{}",
                self.name,
                String::from_utf8_lossy(&output.stderr),
                self.log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Waits until `tunnel status` satisfies `wanted`. Call `wait_ready` first:
    /// from then on this process holds the instance for as long as it runs, so
    /// the answer is its own if it still runs afterwards.
    fn tunnel(&mut self, what: &str, wanted: impl Fn(&Value) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            self.assert_running();
            let output = self.ask(&["tunnel", "status"]);
            self.assert_running();
            if serde_json::from_slice(&output.stdout).is_ok_and(|status| wanted(&status)) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{}: {what}: {}{}\n{}",
                self.name,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
                self.log()
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // If the process died during a command, that command may have started
        // another daemon. The state directory is this test's own, so whatever
        // still answers there is too. `daemon stop` never starts one.
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            match command(&self.root, self.name)
                .args(["daemon", "stop"])
                .output()
            {
                Ok(output)
                    if !String::from_utf8_lossy(&output.stderr)
                        .contains("daemon is not running") =>
                {
                    std::thread::sleep(Duration::from_millis(100));
                }
                _ => return,
            }
        }
        eprintln!("a daemon of {} may be left behind", self.name);
    }
}

fn command(root: &Path, name: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mistl"));
    command
        .arg("--state-dir")
        .arg(root)
        .args(["--instance", name, "--no-tray"])
        .env("HOME", root)
        .env_remove("RUST_LOG")
        .stdin(Stdio::null());
    command
}

fn node_config(relay: &str) -> String {
    format!(
        "[ai]\napi_listen = \"127.0.0.1:0\"\n[tunnel]\nenabled = true\nroom_id = \"late-relay\"\n\
         [network]\nice_servers = []\nsignaling_relays = [\"{relay}\"]\n"
    )
}

#[test]
fn a_tunnel_started_without_its_relay_joins_once_the_relay_is_there() {
    if env!("MISTL_CHANNEL") != "dev" {
        return eprintln!("SKIPPED: needs a dev-channel build");
    }
    let root = std::env::temp_dir().join(format!("mistl-late-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&root).unwrap();
    let _cleanup = Root(root.clone());
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };

    let mut node = Daemon::start(
        &root,
        "node",
        &node_config(&format!("ws://127.0.0.1:{port}")),
    );
    // No route at all: the attempt fails before anyone can see it begin. The
    // tunnel has to run and wait all the same.
    let mut unroutable = Daemon::start(&root, "unroutable", &node_config("ws://255.255.255.255:9"));
    for daemon in [&mut node, &mut unroutable] {
        daemon.wait_ready();
        daemon.tunnel("waiting without a relay", |status| {
            status["running"] == true
                && status["join_state"] == "waiting"
                && status["join_error"].is_string()
        });
    }

    let mut relay = Daemon::start(
        &root,
        "relay",
        &format!(
            "[ai]\napi_listen = \"127.0.0.1:0\"\n[nostr]\nenabled = true\n\
             listen = \"127.0.0.1:{port}\"\nrooms = []\nupstreams = []\nsignaling_bridge = false\n\
             [network]\nice_servers = []\nsignaling_relays = [\"ws://127.0.0.1:{port}\"]\n"
        ),
    );
    relay.wait_ready();
    let deadline = Instant::now() + Duration::from_secs(60);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        relay.assert_running();
        assert!(
            Instant::now() < deadline,
            "the relay did not start\n{}",
            relay.log()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    node.tunnel("joined without a restart", |status| {
        status["join_state"] == "joined" && status["join_error"].is_null()
    });

    // The failures before are not shown any more.
    let output = node.ask(&["network", "status"]);
    let status: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "network status: {error}: {}\n{}",
            String::from_utf8_lossy(&output.stderr),
            node.log()
        )
    });
    assert_eq!(status["relays"][0]["state"], "connected", "{status}");
    assert_eq!(status["relays"][0]["error"], Value::Null, "{status}");

    // Still the process started before the relay, and still the one answering.
    node.wait_ready();
}
