//! Offline compatibility checks against what published releases left behind.
//! No daemon, no network: the executable reads saved state and its own help.
//!
//! - `tests/compat/fixtures/<tag>/` holds the config and small state files a
//!   release wrote for a fresh instance. This version must accept them with
//!   `daemon state-check` (the check the updater runs before an update) and
//!   must not change them while checking.
//! - `tests/compat/cli-v0.4.0-beta.1.txt` lists every command and long option
//!   of the published releases. Scripts written against them must keep
//!   working, so none may disappear. Deprecate instead, see docs/compatibility.md.
//!
//! The live cross-version run (old CLI, HTTP and MCP clients against a new
//! daemon, P2P between versions, upgrade and downgrade) is
//! `just test-compat-e2e`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const CHANNEL: &str = env!("MISTL_CHANNEL");
const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/compat/fixtures");
const CLI_SURFACE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/compat/cli-v0.4.0-beta.1.txt"
);

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(name: &str) -> Scratch {
    Scratch(std::env::temp_dir().join(format!(
        "mistl-compat-{name}-{}",
        uuid::Uuid::new_v4().simple()
    )))
}

fn mistl(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mistl"));
    cmd.args(["--instance", "compat", "--no-tray", "--state-dir"])
        .arg(root)
        .stdin(Stdio::null());
    cmd
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn contents(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
        if entry.file_type().unwrap().is_dir() {
            contents(&entry.path(), &format!("{name}/"), out);
        } else {
            out.insert(name, std::fs::read(entry.path()).unwrap());
        }
    }
}

/// An instance of this build's channel holding the state `tag` wrote.
fn instance_from(tag: &str, root: &Path) -> PathBuf {
    let base = root.join(CHANNEL).join("compat");
    copy_tree(&Path::new(FIXTURES).join(tag), &base);
    let marker = serde_json::json!({"schema": 1, "channel": CHANNEL, "instance": "compat"});
    std::fs::write(
        base.join("data/instance.json"),
        serde_json::to_vec(&marker).unwrap(),
    )
    .unwrap();
    base
}

fn state_check(root: &Path) -> (Output, serde_json::Value) {
    let output = mistl(root)
        .args(["daemon", "state-check"])
        .output()
        .unwrap();
    let report = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "state-check printed no JSON ({error}): {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output, report)
}

fn fixture_tags() -> Vec<String> {
    let mut tags: Vec<_> = std::fs::read_dir(FIXTURES)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    tags.sort();
    assert!(!tags.is_empty(), "no fixtures in {FIXTURES}");
    tags
}

#[test]
fn state_written_by_published_releases_passes_the_pre_update_check_unchanged() {
    for tag in fixture_tags() {
        let root = scratch("state");
        let base = instance_from(&tag, &root.0);
        let mut before = BTreeMap::new();
        contents(&base, "", &mut before);
        let (output, report) = state_check(&root.0);
        assert!(
            output.status.success() && report["ok"] == true,
            "{tag}: {report}"
        );
        let mut after = BTreeMap::new();
        contents(&base, "", &mut after);
        // Creating nothing but what the check is allowed to: no file at all.
        assert_eq!(
            before.keys().collect::<Vec<_>>(),
            after.keys().collect::<Vec<_>>(),
            "{tag}: state-check added or removed files"
        );
        for (name, bytes) in &before {
            assert!(after[name] == *bytes, "{tag}: state-check changed {name}");
        }
    }
}

#[test]
fn state_from_a_newer_format_or_a_damaged_file_is_refused() {
    let root = scratch("refuse");
    let base = instance_from("v0.4.0-beta.1", &root.0);
    std::fs::write(
        base.join("data/state-format.json"),
        br#"{"format":99,"written_by":"99.0.0"}"#,
    )
    .unwrap();
    std::fs::write(base.join("data/ui-state.json"), b"{not json").unwrap();
    let (output, report) = state_check(&root.0);
    assert_eq!(output.status.code(), Some(3), "{report}");
    assert_eq!(report["ok"], false);
    let problems = report["problems"].to_string();
    assert!(problems.contains("state format 99"), "{problems}");
    assert!(problems.contains("ui-state.json"), "{problems}");
}

#[test]
fn every_command_and_option_of_published_releases_still_exists() {
    let mut options: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for line in std::fs::read_to_string(CLI_SURFACE).unwrap().lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (path, option) = match line.rsplit_once(' ') {
            Some((path, option)) if option.starts_with("--") => (path, Some(option)),
            _ => (line, None),
        };
        let entry = options.entry(path.to_owned()).or_default();
        if let Some(option) = option {
            entry.insert(option.to_owned());
        }
    }
    let root = scratch("cli");
    let mut missing = Vec::new();
    for (path, wanted) in &options {
        let mut cmd = mistl(&root.0);
        if path != "<root>" {
            cmd.args(path.split(' '));
        }
        let output = cmd.arg("--help").output().unwrap();
        if !output.status.success() {
            missing.push(format!("command `{path}`"));
            continue;
        }
        let help = String::from_utf8_lossy(&output.stdout);
        for option in wanted {
            let listed = help.lines().any(|line| {
                line.split([' ', ',', '='])
                    .any(|word| word == option || word.starts_with(&format!("{option}[")))
            });
            if !listed {
                missing.push(format!("option `{path} {option}`"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "removed from the CLI of published releases (keep them listed and mark them deprecated in their help, see docs/compatibility.md):\n{}",
        missing.join("\n")
    );
}
