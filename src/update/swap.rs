//! Puts a verified release binary in place without losing the working one.
//!
//! 1. The running version is copied to `<data_dir>/update-backup/` and that copy
//!    is run once with `--version`. Without it an automatic update stops here.
//! 2. The candidate is written next to the executable, synced, and run the same
//!    way. A binary that cannot start here (wrong libc, damaged, wrong version)
//!    or cannot read the instance's data is dropped before anything is replaced.
//! 3. The candidate replaces the executable with a rename.
//! 4. On restart the copy from step 1 supervises the first start of the new
//!    version ([`watch`]), with a snapshot of small state files to restore if
//!    that daemon crashes.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use super::state_format;

const TEMP_PREFIX: &str = ".mistl-update-";
/// Generous: a virus scanner may inspect the new file before its first run.
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
/// A new daemon still running after this long is kept.
const WATCH: Duration = Duration::from_secs(60);
/// [`WATCH`] as seen by the watched daemon, with room for a slow supervisor.
const WATCH_OVER: Duration = Duration::from_secs(70);
const LOCK_WAIT: Duration = Duration::from_secs(60);
const STATE_FILE: &str = "update-state.json";

#[derive(Default, Serialize, Deserialize)]
struct State {
    rejected: Option<Rejected>,
}

/// A release that failed on this machine. Automatic updates skip it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Rejected {
    pub version: String,
    pub reason: String,
    pub at: String,
}

pub(super) fn rejected(data_dir: &Path) -> Option<Rejected> {
    match crate::statefile::read::<State>(data_dir, STATE_FILE) {
        Ok(state) => state.rejected,
        Err(error) => {
            warn!("update: ignoring unreadable state: {error:#}");
            None
        }
    }
}

pub(super) fn set_rejected(data_dir: &Path, version: &str, reason: &str) {
    let rejected = Some(Rejected {
        version: version.into(),
        reason: reason.into(),
        at: chrono::Utc::now().to_rfc3339(),
    });
    if let Err(error) = crate::statefile::write(data_dir, STATE_FILE, &State { rejected }) {
        warn!("update: could not record the failed version: {error:#}");
    }
}

pub(super) fn clear_rejected(data_dir: &Path) {
    let _ = std::fs::remove_file(data_dir.join(STATE_FILE));
}

/// The candidate ran and is unusable here, as opposed to a check that could
/// not be completed (no space, timeout), which may succeed next time.
#[derive(Debug)]
pub(super) struct BadCandidate(String);

impl std::fmt::Display for BadCandidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadCandidate {}

/// An executable file that is deleted unless it was renamed into place.
struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Temp {
    /// `create_new` (O_EXCL) with an unpredictable name: never follows or
    /// clobbers a pre-planted file/symlink in the target directory.
    fn write(dir: &Path, source: &mut dyn std::io::Read) -> Result<Self> {
        let path = dir.join(format!(
            "{TEMP_PREFIX}{}-{:016x}.tmp{}",
            std::process::id(),
            rand::random::<u64>(),
            std::env::consts::EXE_SUFFIX
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o755);
        }
        let mut file = options
            .open(&path)
            .with_context(|| format!("update: creating {}", path.display()))?;
        let temp = Self(path);
        std::io::copy(source, &mut file)
            .and_then(|_| file.sync_all())
            .with_context(|| format!("update: writing {}", temp.0.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o755))
                .with_context(|| format!("update: marking {} executable", temp.0.display()))?;
        }
        Ok(temp)
    }

    fn rename(self, to: &Path) -> Result<()> {
        std::fs::rename(&self.0, to)
            .with_context(|| format!("update: replacing {}", to.display()))?;
        std::mem::forget(self);
        // Make the rename itself survive a power loss.
        #[cfg(unix)]
        if let Some(dir) = to.parent()
            && let Ok(dir) = std::fs::File::open(dir)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

/// Remove files an interrupted update left behind. Recent ones may belong to
/// another instance that shares this executable.
fn sweep(dir: &Path) {
    let stale = |entry: &std::fs::DirEntry| {
        entry.file_name().to_string_lossy().starts_with(TEMP_PREFIX)
            && entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|at| SystemTime::now().duration_since(at).ok())
                .is_some_and(|age| age > Duration::from_secs(3600))
    };
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if stale(&entry) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Run `exe --version` and require it to report `version`.
fn probe(exe: &Path, version: &str, timeout: Duration) -> Result<()> {
    let bad = |why: String| anyhow::Error::new(BadCandidate(why));
    let mut command = Command::new(exe);
    command.arg("--version").stderr(Stdio::null());
    let started = Instant::now();
    let mut child = spawn_probe(command, version, started)?;
    let status = loop {
        if let Some(status) = child.try_wait().context("update: waiting for --version")? {
            break status;
        }
        if started.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("update: v{version} did not answer --version in time");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut output = String::new();
    if let Some(stdout) = child.stdout.take() {
        let _ = stdout.take(4096).read_to_string(&mut output);
    }
    if !status.success() {
        return Err(bad(format!("v{version} cannot run here ({status})")));
    }
    // "mistl 1.2.3 stable", then the build id.
    let mut words = output.split_whitespace();
    if (words.next(), words.next()) != (Some("mistl"), Some(version)) {
        let first = output.lines().next().unwrap_or_default();
        return Err(bad(format!(
            "the v{version} binary reports itself as {first:?}"
        )));
    }
    Ok(())
}

fn spawn_probe(mut command: Command, version: &str, started: Instant) -> Result<Child> {
    command.stdin(Stdio::null()).stdout(Stdio::piped());
    hide_window(&mut command);
    loop {
        match command.spawn() {
            Ok(child) => return Ok(child),
            // Another thread forked while the file was open for writing.
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && started.elapsed() < Duration::from_secs(5) =>
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => {
                return Err(BadCandidate(format!("v{version} cannot run here: {error}")).into());
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum StateCheck {
    Compatible,
    Unsupported,
    Incompatible(Vec<String>),
    Failed,
}

fn state_check_outcome(code: Option<i32>, stdout: &[u8], stderr: &[u8]) -> StateCheck {
    #[derive(Deserialize)]
    struct Report {
        problems: Vec<String>,
    }

    match code {
        Some(0) => StateCheck::Compatible,
        Some(3) => serde_json::from_slice::<Report>(stdout).map_or(StateCheck::Failed, |report| {
            StateCheck::Incompatible(report.problems)
        }),
        Some(2) if String::from_utf8_lossy(stderr).contains("unrecognized subcommand") => {
            StateCheck::Unsupported
        }
        _ => StateCheck::Failed,
    }
}

fn collect_output(
    mut pipe: impl Read + Send + 'static,
) -> mpsc::Receiver<std::io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = pipe.read_to_end(&mut bytes).map(|_| bytes);
        let _ = sender.send(result);
    });
    receiver
}

/// `format` is the state format recorded for this instance.
fn check_candidate_state(exe: &Path, version: &str, format: u32, timeout: Duration) -> Result<()> {
    let mut command = Command::new(exe);
    crate::runtime::child_args(&mut command);
    command
        .args(["daemon", "state-check"])
        .stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = spawn_probe(command, version, started)?;
    // Both pipes must be drained while the child runs. A long problem list
    // can fill the stdout pipe before the child exits.
    let stdout = collect_output(child.stdout.take().expect("piped stdout"));
    let stderr = collect_output(child.stderr.take().expect("piped stderr"));
    let timed_out = || anyhow::anyhow!("update: v{version} did not answer state-check in time");
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(20))
            }
            result => {
                let _ = child.kill();
                let _ = child.wait();
                result.context("update: waiting for state-check")?;
                return Err(timed_out());
            }
        }
    };
    let read = |rx: mpsc::Receiver<std::io::Result<Vec<u8>>>| -> Result<Vec<u8>> {
        rx.recv_timeout(timeout.saturating_sub(started.elapsed()))
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => timed_out(),
                mpsc::RecvTimeoutError::Disconnected => {
                    anyhow::anyhow!("update: state-check output unavailable")
                }
            })?
            .context("update: reading state-check output")
    };
    match state_check_outcome(status.code(), &read(stdout)?, &read(stderr)?) {
        StateCheck::Compatible => Ok(()),
        StateCheck::Unsupported if format > state_format::BASE => Err(BadCandidate(format!(
            "v{version} cannot use this instance's data: it does not know state format \
             {format}{}",
            protected_hint(format)
        ))
        .into()),
        StateCheck::Unsupported => {
            info!(version, "update: candidate does not support state-check");
            Ok(())
        }
        StateCheck::Incompatible(problems) => Err(BadCandidate(format!(
            "v{version} cannot use this instance's data: {}{}",
            problems.join("; "),
            protected_hint(format)
        ))
        .into()),
        StateCheck::Failed => {
            Err(BadCandidate(format!("v{version} state-check failed ({status})")).into())
        }
    }
}

fn protected_hint(format: u32) -> &'static str {
    if format == state_format::PROTECTED_KEY {
        ". The root key is protected; run `mistl key unprotect --yes` before going back to a \
         release that cannot read it"
    } else {
        ""
    }
}

fn hide_window(_command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        _command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
}

/// How long a daemon up for `uptime` may still be undone by [`watch`]. The
/// supervisor is often an earlier release that leaves no sign of itself, but it
/// always runs from the kept copy.
pub(super) fn watch_left(data_dir: &Path, uptime: Duration) -> Option<Duration> {
    let kept = std::fs::symlink_metadata(backup_path(data_dir));
    let never = kept.is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
    WATCH_OVER
        .checked_sub(uptime)
        .filter(|left| !never && !left.is_zero())
}

fn backup_path(data_dir: &Path) -> PathBuf {
    data_dir
        .join("update-backup")
        .join(format!("mistl{}", std::env::consts::EXE_SUFFIX))
}

/// The kept copy does not run as the current version, so it could neither
/// supervise a restart nor be restored.
#[derive(Debug)]
pub(super) struct NoRollback;

impl std::fmt::Display for NoRollback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no working copy of the running version can be kept")
    }
}

impl std::error::Error for NoRollback {}

/// A copy of the running version that was just seen to run. `existing` is one
/// made earlier by this process; it is checked again, not trusted for being
/// there. `image` is the running version's file.
pub(super) fn ensure_backup(
    existing: Option<&Path>,
    image: &Path,
    current: &str,
    data_dir: &Path,
) -> Result<PathBuf> {
    if let Some(path) = existing {
        match verify_backup(path, current) {
            Ok(()) => return Ok(path.into()),
            Err(error) => warn!("update: making a new backup: {error:#}"),
        }
    }
    let path = backup_path(data_dir);
    let dir = path.parent().expect("backup directory");
    std::fs::create_dir_all(dir).with_context(|| format!("update: creating {}", dir.display()))?;
    sweep(dir);
    let mut source = std::fs::File::open(image).context("update: opening the running version")?;
    let temp = Temp::write(dir, &mut source)?;
    // Off Linux this reads the file on disk, which another instance sharing
    // the executable may already have replaced.
    verify_backup(&temp.0, current)?;
    temp.rename(&path)?;
    Ok(path)
}

pub(super) fn verify_backup(path: &Path, current: &str) -> Result<()> {
    // Not a `BadCandidate` to the caller: the new release is not to blame.
    probe(path, current, PROBE_TIMEOUT)
        .map_err(|error| anyhow::Error::new(NoRollback).context(format!("{error:#}")))
}

/// Replace `exe` with `bytes`, if that version can read state `format`. On any error `exe` is untouched.
pub(super) fn install(bytes: &[u8], version: &str, format: u32, exe: &Path) -> Result<()> {
    let dir = exe
        .parent()
        .context("update: current executable has no parent directory")?;
    sweep(dir);
    let temp = Temp::write(dir, &mut &bytes[..])?;
    probe(&temp.0, version, PROBE_TIMEOUT)?;
    check_candidate_state(&temp.0, version, format, PROBE_TIMEOUT)?;
    // On Unix rename directly: `self_replace` there resolves
    // `std::env::current_exe`, which Linux reports as `mistl (deleted)` once an
    // earlier staged update replaced the file.
    #[cfg(unix)]
    temp.rename(exe)?;
    #[cfg(not(unix))]
    self_replace::self_replace(&temp.0)
        .with_context(|| format!("update: replacing {}", exe.display()))?;
    Ok(())
}

/// Start `backup` as the supervisor of the first start of `version`.
pub(super) fn spawn_watch(
    backup: &Path,
    exe: &Path,
    version: &str,
    host: Option<&str>,
    log: std::fs::File,
) -> Result<()> {
    let mut command = Command::new(backup);
    crate::runtime::child_args(&mut command);
    command
        .args(["daemon", "update-watch", "--release", version, "--exe"])
        .arg(exe);
    if let Some(host) = host {
        command.args(["--host", host]);
    }
    crate::daemon::detach(&mut command, log);
    command.spawn().context("starting the update supervisor")?;
    Ok(())
}

/// `mistl daemon update-watch`: start the new daemon from `exe`; if it crashes
/// within [`WATCH`], restore this binary over `exe` and start that instead.
/// A daemon that stays up but misbehaves is left alone.
pub fn watch(exe: &Path, version: &str, host: Option<&str>) -> Result<()> {
    let data_dir = crate::config::data_dir()?;
    let idle = crate::runtime::lock_daemon_idle(&data_dir, LOCK_WAIT)?
        .with_context(|| format!("another daemon is running; not starting v{version}"))?;
    let snapshot = crate::config::config_dir().and_then(|config| {
        let generation =
            super::state::snapshot(&config, &data_dir, super::CURRENT_VERSION, version)?;
        Ok((config, generation))
    });
    if let Err(error) = &snapshot {
        warn!(snapshot = false, reason = %format_args!("{error:#}"), "update: could not save instance state");
    }
    drop(idle);
    let failure = match crate::daemon::spawn_daemon_from(exe, host) {
        Err(error) => format!("did not start: {error:#}"),
        Ok(mut child) => match wait_for_crash(&mut child, WATCH)? {
            None => {
                info!(version, "update: new version is running");
                return Ok(());
            }
            Some(status) => format!("crashed while starting ({status})"),
        },
    };
    // It may have failed only because another daemon holds the instance.
    let idle = crate::runtime::lock_daemon_idle(&data_dir, Duration::from_secs(1))?.with_context(
        || format!("v{version} {failure}, but another daemon is running; nothing restored"),
    )?;
    warn!(
        version,
        "update: new version {failure}; restoring v{}",
        super::CURRENT_VERSION
    );
    if let Ok((config, generation)) = snapshot {
        match super::state::restore(&config, &data_dir, Some(&generation)) {
            Ok(summary) => summary.log(),
            Err(error) => warn!("update: could not restore instance state: {error:#}"),
        }
    }
    set_rejected(&data_dir, version, &failure);
    let restored = restore(
        &crate::runtime::running_image()?,
        exe,
        super::CURRENT_VERSION,
    );
    drop(idle);
    if let Err(error) = restored {
        // Better the old version from its backup location than no daemon.
        warn!("update: could not put the old version back: {error:#}");
        crate::daemon::spawn_daemon_from(&std::env::current_exe()?, host)?;
        return Ok(());
    }
    crate::daemon::spawn_daemon_from(exe, host)?;
    Ok(())
}

/// Put `image`, which must run as `version`, back over `exe`.
pub(super) fn restore(image: &Path, exe: &Path, version: &str) -> Result<()> {
    let dir = exe
        .parent()
        .context("update: executable has no directory")?;
    let mut source = std::fs::File::open(image).context("update: opening the backup")?;
    let temp = Temp::write(dir, &mut source)?;
    verify_backup(&temp.0, version)?;
    // A CLI may still be running from it: Windows allows renaming, not replacing.
    #[cfg(windows)]
    {
        let aside = dir.join(format!("{TEMP_PREFIX}{:016x}.old", rand::random::<u64>()));
        let moved = std::fs::rename(exe, &aside).is_ok();
        let result = temp.rename(exe);
        if moved && result.is_err() {
            let _ = std::fs::rename(&aside, exe);
        }
        let _ = std::fs::remove_file(&aside);
        result
    }
    #[cfg(not(windows))]
    temp.rename(exe)
}

fn wait_for_crash(child: &mut std::process::Child, window: Duration) -> Result<Option<ExitStatus>> {
    let started = Instant::now();
    while started.elapsed() < window {
        if let Some(status) = child
            .try_wait()
            .context("update: watching the new daemon")?
        {
            return Ok(Some(status).filter(crashed));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(None)
}

/// A normal exit (stop, restart) or a signal sent by the user or the system is
/// not the new version's fault.
fn crashed(status: &ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return !matches!(
                signal,
                libc::SIGTERM | libc::SIGINT | libc::SIGHUP | libc::SIGKILL
            );
        }
    }
    !status.success()
}

#[cfg(test)]
#[test]
fn maps_candidate_state_check_exit_and_output() {
    assert_eq!(
        state_check_outcome(Some(0), b"", b""),
        StateCheck::Compatible
    );
    assert_eq!(
        state_check_outcome(
            Some(3),
            br#"{"ok":false,"problems":["bad config","new format"]}"#,
            b""
        ),
        StateCheck::Incompatible(vec!["bad config".into(), "new format".into()])
    );
    assert_eq!(
        state_check_outcome(
            Some(2),
            b"",
            b"error: unrecognized subcommand 'state-check'"
        ),
        StateCheck::Unsupported
    );
    for (code, output, stderr) in [
        (None, b"".as_slice(), b"".as_slice()),
        (Some(3), b"broken JSON".as_slice(), b"".as_slice()),
        (Some(3), b"{}".as_slice(), b"".as_slice()),
        (Some(2), b"".as_slice(), b"unknown argument".as_slice()),
        (
            Some(1),
            b"".as_slice(),
            b"unrecognized subcommand".as_slice(),
        ),
    ] {
        assert_eq!(
            state_check_outcome(code, output, stderr),
            StateCheck::Failed
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("mistl-swap-{:016x}", rand::random::<u64>()));
            std::fs::create_dir_all(path.join("data")).unwrap();
            let dir = Self(path);
            dir.put("mistl", &script("1.0.0"));
            dir
        }
        fn exe(&self) -> PathBuf {
            self.0.join("mistl")
        }
        fn data(&self) -> PathBuf {
            self.0.join("data")
        }
        fn put(&self, name: &str, text: &str) {
            let path = self.0.join(name);
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        fn install(&self, bytes: &str, version: &str) -> Result<PathBuf> {
            let exe = self.exe();
            let backup = ensure_backup(None, &exe, "1.0.0", &self.data())?;
            install(bytes.as_bytes(), version, state_format::BASE, &exe)?;
            Ok(backup)
        }
        fn leftovers(&self) -> usize {
            [self.0.clone(), self.0.join("data/update-backup")]
                .iter()
                .flat_map(std::fs::read_dir)
                .flatten()
                .filter(|e| {
                    let name = e.as_ref().unwrap().file_name();
                    name.to_string_lossy().starts_with(TEMP_PREFIX)
                })
                .count()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn script(version: &str) -> String {
        format!("#!/bin/sh\necho 'mistl {version} stable'\n")
    }

    #[test]
    fn a_working_candidate_replaces_the_exe_and_keeps_the_old_one() {
        let dir = Dir::new();
        let backup = dir.install(&script("2.0.0"), "2.0.0").unwrap();
        assert_eq!(std::fs::read_to_string(dir.exe()).unwrap(), script("2.0.0"));
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), script("1.0.0"));
        assert_eq!(dir.leftovers(), 0);
        // A second stage before the restart keeps the running version's copy,
        // although the executable is another version by now.
        let exe = dir.exe();
        let again = ensure_backup(Some(&backup), &exe, "1.0.0", &dir.data()).unwrap();
        install(
            script("3.0.0").as_bytes(),
            "3.0.0",
            state_format::BASE,
            &exe,
        )
        .unwrap();
        assert_eq!(again, backup);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), script("1.0.0"));
        restore(&backup, &exe, "1.0.0").unwrap();
        assert_eq!(std::fs::read_to_string(exe).unwrap(), script("1.0.0"));
    }

    #[test]
    fn a_copy_that_does_not_run_as_the_current_version_is_no_backup() {
        let dir = Dir::new();
        let (exe, data) = (dir.exe(), dir.data());
        // The file on disk is another version, or cannot run.
        for image in [script("1.5.0"), "#!/bin/sh\nexit 1\n".into()] {
            dir.put("image", &image);
            let error = ensure_backup(None, &dir.0.join("image"), "1.0.0", &data).unwrap_err();
            assert!(error.is::<NoRollback>(), "{error:#}");
            assert!(!error.is::<BadCandidate>(), "{error:#}");
        }
        assert!(!backup_path(&data).exists());
        assert_eq!(dir.leftovers(), 0);

        // A copy made earlier but damaged since is replaced when possible ...
        let backup = ensure_backup(None, &exe, "1.0.0", &data).unwrap();
        std::fs::write(&backup, "#!/bin/sh\nexit 1\n").unwrap();
        ensure_backup(Some(&backup), &exe, "1.0.0", &data).unwrap();
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), script("1.0.0"));
        // ... and refused when the running version is gone from disk as well.
        std::fs::write(&backup, "#!/bin/sh\nexit 1\n").unwrap();
        dir.put("mistl", &script("2.0.0"));
        assert!(ensure_backup(Some(&backup), &exe, "1.0.0", &data).is_err());
        // Nor is it ever put back over the executable.
        assert!(restore(&backup, &exe, "1.0.0").is_err());
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), script("2.0.0"));
    }

    #[test]
    fn a_broken_candidate_never_replaces_the_exe() {
        let dir = Dir::new();
        for broken in [
            "",
            "\x7fELF garbage",
            "#!/bin/sh\nexit 1\n",
            "#!/bin/sh\nkill -SEGV $$\n",
            "#!/nonexistent/interpreter\n",
            &script("1.9.9"),
        ] {
            let error = dir.install(broken, "2.0.0").unwrap_err();
            assert!(error.is::<BadCandidate>(), "{broken:?}: {error:#}");
            assert_eq!(std::fs::read_to_string(dir.exe()).unwrap(), script("1.0.0"));
        }
        assert_eq!(dir.leftovers(), 0);
    }

    #[test]
    fn a_hanging_candidate_is_stopped_and_may_be_retried() {
        let dir = Dir::new();
        dir.put("hang", "#!/bin/sh\nexec sleep 30\n");
        let error = probe(&dir.0.join("hang"), "2.0.0", Duration::from_millis(200)).unwrap_err();
        assert!(!error.is::<BadCandidate>(), "{error:#}");
        let error =
            check_candidate_state(&dir.0.join("hang"), "2.0.0", 1, Duration::from_millis(200))
                .unwrap_err();
        assert!(!error.is::<BadCandidate>(), "{error:#}");
    }

    #[test]
    fn a_candidate_that_cannot_read_state_leaves_the_executable_in_place() {
        let dir = Dir::new();
        let candidate = r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    echo 'mistl 2.0.0 stable'
    exit 0
fi
echo '{"problems":["bad config","new format"]}'
exit 3
"#;
        let error = dir.install(candidate, "2.0.0").unwrap_err();
        assert!(error.is::<BadCandidate>());
        assert_eq!(
            error.to_string(),
            "v2.0.0 cannot use this instance's data: bad config; new format"
        );
        assert_eq!(std::fs::read_to_string(dir.exe()).unwrap(), script("1.0.0"));
        // While the key is protected, the way back is part of the answer.
        let protected = state_format::PROTECTED_KEY;
        let error = install(candidate.as_bytes(), "2.0.0", protected, &dir.exe()).unwrap_err();
        assert!(error.is::<BadCandidate>());
        assert!(error.to_string().contains("mistl key unprotect --yes"));
        assert_eq!(std::fs::read_to_string(dir.exe()).unwrap(), script("1.0.0"));
    }

    #[test]
    fn a_release_without_the_state_check_is_refused_only_while_the_key_is_protected() {
        let dir = Dir::new();
        let old = r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    echo 'mistl 0.3.0 stable'
    exit 0
fi
echo "error: unrecognized subcommand 'state-check'" >&2
exit 2
"#;
        let stage = |format| install(old.as_bytes(), "0.3.0", format, &dir.exe());
        let error = stage(state_format::PROTECTED_KEY).unwrap_err();
        assert!(error.is::<BadCandidate>());
        assert!(error.to_string().contains("mistl key unprotect --yes"));
        assert_eq!(std::fs::read_to_string(dir.exe()).unwrap(), script("1.0.0"));
        assert_eq!(dir.leftovers(), 0);
        stage(state_format::BASE).unwrap();
        assert_eq!(std::fs::read_to_string(dir.exe()).unwrap(), old);
    }

    #[test]
    fn a_daemon_counts_as_watched_after_any_update_until_the_window_is_over() {
        let dir = Dir::new();
        let left = |secs| watch_left(&dir.data(), Duration::from_secs(secs));
        assert_eq!(left(0), None);
        ensure_backup(None, &dir.exe(), "1.0.0", &dir.data()).unwrap();
        assert_eq!(left(0), Some(WATCH_OVER));
        assert!(left(WATCH.as_secs()).is_some());
        assert_eq!(left(WATCH_OVER.as_secs()), None);
        assert_eq!(left(3600), None);
    }

    #[test]
    fn a_failed_write_keeps_the_exe_and_leaves_nothing() {
        struct Full(usize);
        impl std::io::Read for Full {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.0 == 0 {
                    return Err(std::io::Error::from_raw_os_error(libc::ENOSPC));
                }
                self.0 -= 1;
                Ok(buf.len())
            }
        }
        let dir = Dir::new();
        assert!(Temp::write(&dir.0, &mut Full(3)).is_err());
        assert_eq!(dir.leftovers(), 0);
        // The backup cannot be written: the update stops before the swap.
        std::fs::write(dir.0.join("data/update-backup"), b"dummy").unwrap();
        assert!(dir.install(&script("2.0.0"), "2.0.0").is_err());
        assert_eq!(std::fs::read_to_string(dir.exe()).unwrap(), script("1.0.0"));
    }

    #[test]
    fn only_old_leftovers_are_swept() {
        let dir = Dir::new();
        let (old, new) = (format!("{TEMP_PREFIX}1.tmp"), format!("{TEMP_PREFIX}2.tmp"));
        dir.put(&old, "");
        dir.put(&new, "");
        let past = SystemTime::now() - Duration::from_secs(7200);
        let file = std::fs::File::options()
            .write(true)
            .open(dir.0.join(&old))
            .unwrap();
        file.set_modified(past).unwrap();
        sweep(&dir.0);
        assert!(!dir.0.join(old).exists() && dir.0.join(new).exists() && dir.exe().exists());
    }

    #[test]
    fn only_crashes_count_as_a_failed_start() {
        let run = |script: &str| {
            let mut child = Command::new("sh").args(["-c", script]).spawn().unwrap();
            wait_for_crash(&mut child, Duration::from_secs(10)).unwrap()
        };
        assert!(run("exit 0").is_none());
        assert!(run("kill -TERM $$").is_none());
        assert!(run("kill -KILL $$").is_none());
        assert!(run("exit 1").is_some());
        assert!(run("kill -SEGV $$").is_some());
        let mut alive = Command::new("sleep").arg("30").spawn().unwrap();
        assert!(
            wait_for_crash(&mut alive, Duration::from_millis(200))
                .unwrap()
                .is_none()
        );
        alive.kill().unwrap();
        alive.wait().unwrap();
    }

    #[test]
    fn a_rejected_version_is_remembered_until_cleared() {
        let dir = Dir::new();
        assert_eq!(rejected(&dir.data()), None);
        set_rejected(&dir.data(), "2.0.0", "dummy");
        assert_eq!(rejected(&dir.data()).unwrap().version, "2.0.0");
        std::fs::write(dir.data().join(STATE_FILE), b"{").unwrap();
        assert_eq!(rejected(&dir.data()), None);
        clear_rejected(&dir.data());
        assert!(!dir.data().join(STATE_FILE).exists());
    }
}
