//! What the executable says and does while another daemon of the instance
//! starts or stops. Uses only an isolated offline instance.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = mistl(&self.0).args(["daemon", "stop"]).output();
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn mistl(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mistl"));
    cmd.args(["--instance", "ready", "--no-tray", "--state-dir"])
        .arg(root)
        .stdin(Stdio::null());
    cmd
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn start_waits_for_a_daemon_on_its_way_down_and_status_tells_it_apart() {
    // Stable startup may configure login autostart.
    if env!("MISTL_CHANNEL") != "dev" {
        return;
    }
    let root = Scratch(
        std::env::temp_dir().join(format!("mistl-ready-{}", uuid::Uuid::new_v4().simple())),
    );
    let base = root.0.join("dev/ready");
    let data = base.join("data");
    std::fs::create_dir_all(base.join("config")).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(
        base.join("config/config.toml"),
        "[ui]\nenabled = false\n[web]\nenabled = false\n",
    )
    .unwrap();
    let status = || mistl(&root.0).args(["daemon", "status"]).output().unwrap();
    assert!(stderr(&status()).contains("daemon is not running"));

    // This test stands in for the other daemon: it holds the lock and no port.
    let lock = std::fs::File::create(data.join("daemon.lock")).unwrap();
    lock.try_lock().unwrap();
    std::fs::write(data.join("daemon.log"), "log of the other daemon").unwrap();
    let between = status();
    assert!(!between.status.success());
    assert!(stderr(&between).contains("daemon is starting or stopping"));

    let start = mistl(&root.0)
        .args(["daemon", "start"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(
        std::fs::read_to_string(data.join("daemon.log")).unwrap(),
        "log of the other daemon"
    );
    lock.unlock().unwrap();
    let started = start.wait_with_output().unwrap();
    assert!(started.status.success(), "{}", stderr(&started));
    assert!(status().status.success());
}
