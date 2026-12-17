//! Return from a failed update with real processes, on every platform CI runs:
//! a copy of the executable plays the kept old version (`update-backup/`) and
//! has to notice that the new one is broken, put itself back and start. The
//! daemon is an isolated offline instance; an installed one is never addressed.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;

const FAILED: &str = "99.0.0";

/// Held by each test. A process forked by one test while the other copies an
/// executable inherits the open file, and starting the copy then fails with
/// "Text file busy".
static ALONE: Mutex<()> = Mutex::new(());

struct Install {
    root: PathBuf,
    instance: String,
    /// What an update replaces.
    exe: PathBuf,
    /// The old version's copy of itself.
    kept: PathBuf,
    /// Released after `drop` below has stopped the daemon.
    _alone: MutexGuard<'static, ()>,
}

impl Install {
    fn new() -> Self {
        let alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
        let instance = format!("watch-{}", uuid::Uuid::new_v4().simple());
        let root = std::env::temp_dir().join(&instance);
        let file = format!("mistl{}", std::env::consts::EXE_SUFFIX);
        let install = Self {
            exe: root.join("bin").join(&file),
            kept: root.join("kept").join(&file),
            root,
            instance,
            _alone: alone,
        };
        let config = install.base().join("config");
        for dir in [&config, &install.data(), &install.root.join("home")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(
            config.join("config.toml"),
            "[ui]\nenabled = false\n[web]\nenabled = false\n",
        )
        .unwrap();
        // A stable build would otherwise register itself to start at login.
        std::fs::write(install.data().join("autostart-decided"), "").unwrap();
        for path in [&install.exe, &install.kept] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        std::fs::copy(env!("CARGO_BIN_EXE_mistl"), &install.kept).unwrap();
        install
    }

    fn base(&self) -> PathBuf {
        self.root.join(env!("MISTL_CHANNEL")).join(&self.instance)
    }

    fn data(&self) -> PathBuf {
        self.base().join("data")
    }

    // No pipes: the daemon may inherit them and keep them open.
    fn run(&self, exe: &Path, args: &[&str]) -> bool {
        Command::new(exe)
            .args(["--instance", &self.instance, "--no-tray", "--state-dir"])
            .arg(&self.root)
            .args(args)
            .env("HOME", self.root.join("home"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    fn json(&self, file: &str) -> Option<Value> {
        serde_json::from_slice(&std::fs::read(self.data().join(file)).ok()?).ok()
    }

    /// Hand over to the kept version and expect it back in place and running.
    fn recovers(&self) {
        let exe = self.exe.to_str().unwrap();
        let watch = ["daemon", "update-watch", "--release", FAILED, "--exe", exe];
        assert!(self.run(&self.kept, &watch), "{}", self.log());
        assert!(
            std::fs::read(&self.exe).unwrap() == std::fs::read(&self.kept).unwrap(),
            "the old version is not back: {}",
            self.log()
        );
        let state = self.json("update-state.json").expect("recorded failure");
        assert_eq!(state["rejected"]["version"], FAILED);
        // Asked through the restored executable itself.
        let deadline = Instant::now() + Duration::from_secs(60);
        while !self.run(&self.exe, &["daemon", "status"]) {
            assert!(Instant::now() < deadline, "no daemon: {}", self.log());
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.data().join("daemon.log")).unwrap_or_default()
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        self.run(&self.kept, &["daemon", "stop"]);
        // Windows keeps the files of a running program.
        let deadline = Instant::now() + Duration::from_secs(40);
        while std::fs::remove_dir_all(&self.root).is_err() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

#[test]
fn a_new_version_that_cannot_be_executed_is_undone() {
    let install = Install::new();
    std::fs::write(&install.exe, "not a program").unwrap();
    install.recovers();
}

/// This test program stands in for the broken version: it runs, but exits with
/// an error when it is told to be a daemon.
#[test]
fn a_new_version_that_exits_is_undone_while_its_file_is_in_use() {
    let install = Install::new();
    std::fs::copy(std::env::current_exe().unwrap(), &install.exe).unwrap();
    // Like a CLI still running from the new file. Windows then refuses to
    // overwrite it, so it has to be moved aside.
    let mut in_use = Command::new(&install.exe)
        .args(["--ignored", "--exact", "waits_for_its_stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert!(in_use.try_wait().unwrap().is_none());
    install.recovers();
    assert!(in_use.try_wait().unwrap().is_none());
    drop(in_use.stdin.take());
    in_use.wait().unwrap();
}

#[test]
#[ignore = "helper process of the test above"]
fn waits_for_its_stdin() {
    let _ = std::io::stdin().read_line(&mut String::new());
}
