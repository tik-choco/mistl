//! Return from a failed update with real processes, on every platform CI runs:
//! a copy of the executable plays the kept old version (`update-backup/`) and
//! has to notice that the new one is broken, put itself back and start. The
//! daemon is an isolated offline instance; an installed one is never addressed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine;
use ed25519_dalek::pkcs8::DecodePrivateKey;
use ed25519_dalek::{Signer, SigningKey};
use mist_auth::did;
use mist_auth::state::{
    self, Device, DeviceKind, Revocations, StateChanges, StateSnapshot, StateStore,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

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
    fn command(&self, exe: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(exe);
        command
            .args(["--instance", &self.instance, "--no-tray", "--state-dir"])
            .arg(&self.root)
            .args(args)
            .env("HOME", self.root.join("home"))
            .env("MISTL_IDENTITY_PASSPHRASE_FILE", self.root.join("pass.txt"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    fn run(&self, exe: &Path, args: &[&str]) -> bool {
        self.command(exe, args).status().unwrap().success()
    }

    /// Only while the daemon runs, so that this does not start one.
    fn ask(&self, args: &[&str]) -> Output {
        self.command(&self.exe, args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap()
    }

    fn wait_for_daemon(&self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !self.run(&self.exe, &["daemon", "status"]) {
            assert!(Instant::now() < deadline, "no daemon: {}", self.log());
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// The files under `dir` that contain `secret`.
    fn files_with(dir: &Path, secret: &str) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(Self::files_with(&path, secret));
            } else if std::fs::read(&path)
                .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(secret))
            {
                found.push(path);
            }
        }
        found.sort();
        found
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
        self.wait_for_daemon();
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

/// An earlier version may come back during the watch, so the key stays readable
/// for it. Afterwards the snapshot of that update holds no key, and restoring
/// it undoes neither the protection nor the state format.
#[test]
fn the_root_key_is_not_protected_while_an_update_is_watched() {
    let install = Install::new();
    std::fs::write(install.root.join("pass.txt"), "dummy passphrase\n").unwrap();
    std::fs::copy(&install.kept, &install.exe).unwrap();
    let data = install.data();
    let start = || {
        assert!(install.run(&install.exe, &["daemon", "start"]));
        install.wait_for_daemon();
    };
    let stop = || assert!(install.run(&install.exe, &["daemon", "stop"]));
    let format = || install.json("state-format.json").unwrap()["format"].clone();
    let did = || {
        let shown = install.ask(&["key", "list"]);
        assert!(shown.status.success(), "{shown:?}");
        serde_json::from_slice::<Value>(&shown.stdout).unwrap()[0]["did"].clone()
    };
    let protect = || install.ask(&["key", "protect", "--method", "passphrase", "--yes"]);

    start();
    assert!(install.run(&install.exe, &["key", "generate"]));
    let own = did();
    assert!(own.is_string());
    let record = install.json("identity/identity.json").unwrap();
    let secret = record["private_key_pkcs8"].as_str().unwrap();
    let plain = Install::files_with(&data, secret);
    assert_eq!(plain.len(), 2);
    stop();

    // The supervisor runs from the copy the updater keeps.
    let backup = data.join("update-backup");
    let kept = backup.join(install.kept.file_name().unwrap());
    std::fs::create_dir_all(&backup).unwrap();
    std::fs::copy(&install.kept, &kept).unwrap();
    let exe = install.exe.to_str().unwrap();
    let watch = ["daemon", "update-watch", "--release", FAILED, "--exe", exe];
    let mut supervisor = install.command(&kept, &watch).spawn().unwrap();
    install.wait_for_daemon();
    let refused = protect();
    assert!(!refused.status.success());
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(error.contains("may still go back"), "{error}");
    assert!(supervisor.try_wait().unwrap().is_none(), "still watched");
    // Neither changed by the refusal nor copied by the update.
    assert_eq!(Install::files_with(&data, secret), plain);
    assert_eq!(format(), 1);
    stop();
    assert!(supervisor.wait().unwrap().success());
    assert!(backup.join("state/manifest.json").is_file());

    // The same command works without an update to undo.
    let aside = install.root.join("update-backup");
    std::fs::rename(&backup, &aside).unwrap();
    start();
    let done = protect();
    assert!(done.status.success(), "{done:?}");
    assert_eq!(format(), 2);
    stop();
    std::fs::rename(&aside, &backup).unwrap();
    assert!(install.run(&install.exe, &["update", "restore-state"]));
    assert_eq!(format(), 2);
    assert_eq!(Install::files_with(&data, secret), Vec::<PathBuf>::new());
    // The daemon corrects the mark of a key protected without it.
    let old_mark = r#"{"format":1,"written_by":"0.0.0"}"#;
    std::fs::write(data.join("state-format.json"), old_mark).unwrap();
    start();
    assert_eq!(format(), 2);
    assert_eq!(did(), own);
}

/// A device permission changed after the snapshot, and what the snapshot holds
/// must not undo it. The record of `Permissions::new` is old enough for the
/// daemon to sign the next one at once.
struct Permissions {
    install: Install,
    root: String,
    devices: [String; 2],
    /// The files as earlier releases put them into a snapshot.
    before: Vec<(&'static str, Vec<u8>)>,
}

const PERMISSIONS: [&str; 3] = [
    "auth-state/records.json",
    "identity/grants.json",
    "identity/revocations.json",
];
const MINUTE: i64 = 60_000;

#[derive(serde::Serialize)]
struct Payload {
    version: u8,
    signed: StateSnapshot,
    local: BTreeMap<String, Value>,
}

impl Permissions {
    /// Two devices with a grant, listed in a record of `age` milliseconds ago.
    fn new(age: i64) -> Self {
        let install = Install::new();
        std::fs::copy(&install.kept, &install.exe).unwrap();
        let devices = [1, 2].map(|seed| {
            let key = SigningKey::from_bytes(&[seed; 32]);
            did::from_key(&key.verifying_key()).unwrap()
        });
        assert!(install.run(&install.exe, &["daemon", "start"]));
        install.wait_for_daemon();
        assert!(install.run(&install.exe, &["key", "generate"]));
        for device in &devices {
            let delegate = ["key", "delegate", "--use", "tunnel", "--leaf", device];
            assert!(install.run(&install.exe, &delegate));
        }
        assert!(install.run(&install.exe, &["daemon", "stop"]));

        let identity = install.json("identity/identity.json").unwrap();
        let secret = identity["private_key_pkcs8"].as_str().unwrap();
        let secret = base64::engine::general_purpose::STANDARD
            .decode(secret)
            .unwrap();
        let key = SigningKey::from_pkcs8_der(&secret).unwrap();
        let root = did::from_key(&key.verifying_key()).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let mut listed = devices.clone().map(|did| Device {
            did,
            kind: DeviceKind::Browser,
            added: now - age,
        });
        listed.sort_by(|a, b| a.did.cmp(&b.did));
        let record = state::issue(
            None,
            StateChanges {
                root: &root,
                next: None,
                predecessor: None,
                devices: &listed,
                revocations: &Revocations::default(),
            },
            now - age,
            |bytes| key.sign(bytes).to_vec(),
        )
        .unwrap();
        let mut signed = StateStore::default();
        signed
            .ingest(record.to_json().unwrap().as_bytes(), &[&root], now)
            .unwrap();
        let payload = Payload {
            version: 1,
            signed: signed.snapshot().unwrap(),
            local: BTreeMap::new(),
        };
        let checksum = hex::encode(Sha256::digest(serde_json::to_vec(&payload).unwrap()));
        let file = serde_json::json!({ "payload": payload, "checksum": checksum });
        let records = install.data().join(PERMISSIONS[0]);
        std::fs::write(records, serde_json::to_vec(&file).unwrap()).unwrap();
        let mut permissions = Self {
            install,
            root,
            devices,
            before: Vec::new(),
        };
        permissions.before = permissions.files();
        assert_eq!(permissions.before.len(), 2, "records and grants");
        permissions
    }

    fn files(&self) -> Vec<(&'static str, Vec<u8>)> {
        let data = self.install.data();
        PERMISSIONS
            .into_iter()
            .filter_map(|file| Some((file, std::fs::read(data.join(file)).ok()?)))
            .collect()
    }

    /// Start the "new" version, watched by the kept one.
    fn update(&self) -> Child {
        let exe = self.install.exe.to_str().unwrap();
        let watch = ["daemon", "update-watch", "--release", FAILED, "--exe", exe];
        let supervisor = self
            .install
            .command(&self.install.kept, &watch)
            .spawn()
            .unwrap();
        self.install.wait_for_daemon();
        for entry in self.manifest()["files"].as_array().unwrap() {
            assert!(!PERMISSIONS.contains(&entry["path"].as_str().unwrap()));
        }
        supervisor
    }

    fn manifest(&self) -> Value {
        self.install
            .json("update-backup/state/manifest.json")
            .expect("a snapshot")
    }

    /// Turn the snapshot into one of an earlier release, which holds the files.
    fn age_snapshot(&self) {
        let state = self.install.data().join("update-backup/state");
        let path = state.join("manifest.json");
        let hash = |bytes: &[u8]| hex::encode(Sha256::digest(bytes));
        let generation = |bytes: &[u8]| state.join(format!("files-{}", hash(bytes)));
        let old = generation(&std::fs::read(&path).unwrap());
        let mut manifest = self.manifest();
        for (file, bytes) in &self.before {
            let copy = old.join("data").join(file);
            std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
            std::fs::write(copy, bytes).unwrap();
            manifest["files"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "root": "data", "path": file, "size": bytes.len(), "sha256": hash(bytes),
                }));
        }
        let bytes = serde_json::to_vec(&manifest).unwrap();
        std::fs::rename(old, generation(&bytes)).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn restore_by_hand(&self, mut supervisor: Child) {
        let install = &self.install;
        assert!(install.run(&install.exe, &["daemon", "stop"]));
        assert!(supervisor.wait().unwrap().success());
        self.age_snapshot();
        let config = install.base().join("config/config.toml");
        let saved = std::fs::read(&config).unwrap();
        std::fs::write(&config, "damaged").unwrap();
        let files = self.files();
        assert!(install.run(&install.exe, &["update", "restore-state"]));
        assert_eq!(std::fs::read(&config).unwrap(), saved);
        assert!(self.files() == files, "restore changed the permissions");
        assert!(install.run(&install.exe, &["daemon", "start"]));
        install.wait_for_daemon();
    }

    fn own(&self) -> Value {
        let shown = self.install.ask(&["key", "state", "--json"]);
        assert!(shown.status.success(), "{shown:?}");
        serde_json::from_slice::<Value>(&shown.stdout).unwrap()["own"].clone()
    }

    fn wait_for_sequence(&self, sequence: i64) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.own()["seq"] != sequence {
            assert!(Instant::now() < deadline, "{}", self.own());
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Hand every record of the daemon to `peer`, as the network would.
    fn publish(&self, peer: &mut StateStore) {
        let file = self.install.json(PERMISSIONS[0]).unwrap();
        let snapshot = serde_json::from_value(file["payload"]["signed"].clone()).unwrap();
        let own = StateStore::restore(snapshot).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        for record in own.root(&self.root).unwrap().records() {
            peer.ingest(record.to_json().unwrap().as_bytes(), &[&self.root], now)
                .unwrap();
        }
    }

    fn assert_revoked(&self, device: &str) {
        let own = self.own();
        let has = |list: &Value| {
            let mut entries = list.as_array().unwrap().iter();
            entries.any(|entry| entry["did"] == device)
        };
        assert!(has(&own["revoked"]["devices"]), "{own}");
        assert!(!has(&own["devices"]), "{own}");
        assert_eq!(own["conflict"], serde_json::json!([]));
        let grants = self.install.json(PERMISSIONS[1]).unwrap();
        let mut grants = grants["grants"].as_array().unwrap().iter();
        let grant = grants.find(|entry| entry["grant"]["aud"] == device);
        assert!(grant.unwrap()["revoked_at"].is_i64());
    }
}

#[test]
fn a_device_revoked_after_the_snapshot_stays_revoked() {
    let test = Permissions::new(2 * MINUTE);
    let supervisor = test.update();
    let mut peer = StateStore::default();
    let revoke = ["key", "revoke-device", &test.devices[0]];
    assert!(test.install.run(&test.install.exe, &revoke));
    test.wait_for_sequence(2);
    test.publish(&mut peer);
    test.restore_by_hand(supervisor);
    test.assert_revoked(&test.devices[0]);
    // The next record follows the published one.
    assert_eq!(test.own()["seq"], 2);
    test.publish(&mut peer);
    let seen = peer.root(&test.root).unwrap();
    assert!(seen.conflict_evidence().is_none());
    assert!(seen.revoked_device_at(&test.devices[0]).is_some());
    assert!(seen.revoked_device_at(&test.devices[1]).is_none());
}

/// `key revoke` also writes a document, which the snapshot does not know yet.
#[test]
fn a_key_revoked_after_the_snapshot_stays_revoked() {
    let test = Permissions::new(2 * MINUTE);
    let supervisor = test.update();
    let mut peer = StateStore::default();
    let revoke = |device| {
        let args = ["key", "revoke", "--leaf", device];
        test.install.run(&test.install.exe, &args)
    };
    assert!(revoke(&test.devices[0]));
    test.wait_for_sequence(2);
    test.publish(&mut peer);
    test.restore_by_hand(supervisor);
    test.assert_revoked(&test.devices[0]);
    // The next document still carries the first key.
    assert!(revoke(&test.devices[1]));
    let document = test.install.json(PERMISSIONS[2]).unwrap();
    assert_eq!(document["revoked"].as_array().unwrap().len(), 2);
    test.assert_revoked(&test.devices[1]);
    test.publish(&mut peer);
    let seen = peer.root(&test.root).unwrap();
    assert!(seen.conflict_evidence().is_none());

    // Left by a newer version in a form this one cannot read: not replaced.
    let path = test.install.data().join(PERMISSIONS[2]);
    let newer = r#"{"type":"tc-sign:revocation","v":2}"#;
    std::fs::write(&path, newer).unwrap();
    assert!(!revoke(&test.devices[1]));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);
}

/// The new version signs a record as soon as it starts, takes a revocation and
/// then crashes: the old version must build on both.
#[test]
fn a_crashing_new_version_leaves_its_records_to_the_old_one() {
    let test = Permissions::new(7 * 60 * MINUTE);
    let mut supervisor = test.update();
    let mut peer = StateStore::default();
    test.wait_for_sequence(2);
    let revoke = ["key", "revoke-device", &test.devices[0]];
    assert!(test.install.run(&test.install.exe, &revoke));
    test.publish(&mut peer);
    let status = test.install.ask(&["daemon", "status"]);
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    let pid = status["pid"].to_string();
    // SIGKILL would count as the user stopping it.
    let kill = if cfg!(windows) {
        Command::new("taskkill").args(["/F", "/PID", &pid]).output()
    } else {
        Command::new("kill").args(["-ABRT", &pid]).output()
    };
    assert!(kill.unwrap().status.success());
    assert!(supervisor.wait().unwrap().success());
    let recorded = test.install.json("update-state.json").unwrap();
    assert_eq!(recorded["rejected"]["version"], FAILED);
    test.install.wait_for_daemon();
    // Long enough for the check that signs an overdue record.
    std::thread::sleep(Duration::from_secs(3));
    test.assert_revoked(&test.devices[0]);
    assert_eq!(test.own()["seq"], 2);
    test.publish(&mut peer);
    let seen = peer.root(&test.root).unwrap();
    assert!(seen.conflict_evidence().is_none());
}

#[test]
#[ignore = "helper process of the test above"]
fn waits_for_its_stdin() {
    let _ = std::io::stdin().read_line(&mut String::new());
}
