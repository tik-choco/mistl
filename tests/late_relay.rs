//! A tunnel whose signaling relay is missing when the daemon starts has to join
//! its room by itself once the relay is there. Real daemons, loopback only: the
//! relay is the embedded Nostr relay of a second one. Traffic between two nodes
//! needs a network interface and is covered by `scripts/test-tunnel-reconnect.mjs`.

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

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

    /// Waits until `tunnel status` satisfies `wanted`.
    fn tunnel(&self, what: &str, wanted: impl Fn(&Value) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut last = String::new();
        while Instant::now() < deadline {
            let output = command(&self.root, self.name)
                .args(["tunnel", "status"])
                .output()
                .unwrap();
            last = String::from_utf8_lossy(&output.stdout).into_owned();
            if serde_json::from_str(&last).is_ok_and(|status| wanted(&status)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let log = std::fs::read(self.root.join(format!("{}.log", self.name))).unwrap_or_default();
        panic!("{what}: {last}\n{}", String::from_utf8_lossy(&log));
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn command(root: &Path, name: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mistl"));
    command
        .arg("--state-dir")
        .arg(root)
        .args(["--instance", name, "--no-tray"])
        .env("HOME", root)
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
    let port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };

    let node = Daemon::start(
        &root,
        "node",
        &node_config(&format!("ws://127.0.0.1:{port}")),
    );
    // No route at all: the attempt fails before anyone can see it begin. The
    // tunnel has to run and wait all the same.
    let unroutable = Daemon::start(&root, "unroutable", &node_config("ws://255.255.255.255:9"));
    for daemon in [&node, &unroutable] {
        daemon.tunnel("waiting without a relay", |status| {
            status["running"] == true
                && status["join_state"] == "waiting"
                && status["join_error"].is_string()
        });
    }

    let relay = Daemon::start(
        &root,
        "relay",
        &format!(
            "[ai]\napi_listen = \"127.0.0.1:0\"\n[nostr]\nenabled = true\n\
             listen = \"127.0.0.1:{port}\"\nrooms = []\nupstreams = []\nsignaling_bridge = false\n\
             [network]\nice_servers = []\nsignaling_relays = [\"ws://127.0.0.1:{port}\"]\n"
        ),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "the relay did not start");
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut node = node;
    node.tunnel("joined without a restart", |status| {
        status["join_state"] == "joined" && status["join_error"].is_null()
    });

    // The failures before are not shown any more.
    let output = command(&root, "node")
        .args(["network", "status"])
        .output()
        .unwrap();
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(status["relays"][0]["state"], "connected", "{status}");
    assert_eq!(status["relays"][0]["error"], Value::Null, "{status}");

    // The CLI would have started another daemon in its place.
    assert!(node.child.try_wait().unwrap().is_none(), "the node exited");

    drop((node, unroutable, relay));
    let _ = std::fs::remove_dir_all(&root);
}
