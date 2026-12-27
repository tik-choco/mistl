//! Offline compatibility checks against what published releases left behind.
//! No daemon, no network: the executable reads saved state and its own help.
//!
//! - `tests/compat/fixtures/<tag>/` holds the config and small state files a
//!   release wrote for a fresh instance. This version must accept them with
//!   `daemon state-check` (the check the updater runs before an update) and
//!   must not change them while checking.
//! - `tests/compat/cli-<tag>.txt` lists every command and long option of a
//!   published release. Scripts written against them must keep
//!   working, so none may disappear. Deprecate instead, see docs/compatibility.md.
//!
//! - The release workflow must not publish unless the cross-version run
//!   passed: `release` needs the `compat` job, without a condition that would
//!   let it run after a failure. It also needs `dist-smoke`, which starts the
//!   packaged Linux files in stock containers. Only a tag push publishes, never
//!   a run started by hand, such as the dry run of the Linux files.
//!
//! The live cross-version run (old CLI, HTTP and MCP clients against a new
//! daemon, P2P between versions, upgrade and downgrade) is
//! `just test-compat-e2e`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const CHANNEL: &str = env!("MISTL_CHANNEL");
const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/compat/fixtures");
const COMPAT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/compat");
/// v0.3.0 has the commands of v0.4.0-beta.1, v0.4.0-beta.2 those of v0.4.0-beta.3.
const CLI_SURFACES: [&str; 3] = [
    "cli-v0.4.0-beta.1.txt",
    "cli-v0.4.0-beta.3.txt",
    "cli-v0.4.0-beta.4.txt",
];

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

/// A release pinned for the cross-version run also needs its state here.
#[test]
fn every_pinned_release_has_a_state_fixture() {
    let pins = std::fs::read(Path::new(COMPAT).join("releases.json")).unwrap();
    let pins: serde_json::Value = serde_json::from_slice(&pins).unwrap();
    let mut pinned: Vec<_> = pins["releases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|release| release["tag"].as_str().unwrap().to_owned())
        .collect();
    pinned.sort();
    assert_eq!(pinned, fixture_tags());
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
    let surfaces =
        CLI_SURFACES.map(|file| std::fs::read_to_string(Path::new(COMPAT).join(file)).unwrap());
    for line in surfaces.iter().flat_map(|surface| surface.lines()) {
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

/// The lines of job `name` under `jobs:` (two-space indent), without the
/// header line.
fn job(workflow: &str, name: &str) -> Vec<String> {
    let mut lines = workflow.lines().skip_while(|line| *line != "jobs:");
    let header = format!("  {name}:");
    assert!(
        lines.any(|line| line == header),
        "job {name} missing from the workflow"
    );
    lines
        .take_while(|line| {
            line.is_empty() || line.starts_with("   ") || line.trim_start().starts_with('#')
        })
        .map(str::to_owned)
        .collect()
}

/// The workflow `name` in `dir`. Git for Windows checks these files out with
/// CRLF; YAML reads both line endings alike, so the checks see LF only.
fn workflow(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name))
        .unwrap()
        .replace("\r\n", "\n")
}

/// Run `check` on the workflows as checked out with LF and with CRLF, so that
/// a check that depends on the line ending fails on every platform.
fn with_both_line_endings(check: impl Fn(&Path)) {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    let root = scratch("workflows");
    for (label, ending) in [("lf", "\n"), ("crlf", "\r\n")] {
        let dir = root.0.join(label);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["release.yml", "compat.yml"] {
            let text = workflow(&source, name).replace('\n', ending);
            std::fs::write(dir.join(name), text).unwrap();
        }
        println!("workflows with {label} line endings");
        check(&dir);
    }
}

/// A run started by hand can choose a tag as its ref, so `ref_type` alone would
/// let it publish.
const TAG_PUSH: &str = "if: github.event_name == 'push' && github.ref_type == 'tag'";

#[test]
fn only_a_tag_push_can_publish() {
    with_both_line_endings(check_only_a_tag_push_can_publish);
}

fn check_only_a_tag_push_can_publish(workflows: &Path) {
    let release = workflow(workflows, "release.yml");
    let publish = job(&release, "release");
    // The job's own condition, not one of its steps.
    let conditions: Vec<_> = publish
        .iter()
        .filter(|line| line.starts_with("    if:"))
        .map(|line| line.trim())
        .collect();
    assert_eq!(conditions, [TAG_PUSH]);

    // Only that job can write to the repository, sees the signing keys or
    // creates a release.
    let count = |lines: &str, text: &str| lines.matches(text).count();
    let publish = publish.join("\n");
    for text in [
        ": write",
        "secrets.MINISIGN",
        "secrets.SLHDSA",
        "action-gh-release",
    ] {
        assert!(count(&publish, text) > 0, "{text} not in the release job");
        assert_eq!(count(&release, text), count(&publish, text), "{text}");
    }
    assert!(
        release.contains("\npermissions:\n  contents: read\n"),
        "the workflow's default permission is not read-only"
    );
    assert!(!release.contains("write-all"));

    // Packaging without publishing is off unless asked for.
    let input = release
        .split_once("\n      dist:\n")
        .expect("dry-run input")
        .1;
    let input: Vec<_> = input
        .lines()
        .take_while(|line| line.starts_with("        "))
        .map(str::trim)
        .collect();
    assert!(input.contains(&"default: false"), "{input:?}");
}

#[test]
fn a_release_is_published_only_after_the_cross_version_check_passed() {
    with_both_line_endings(check_release_waits_for_the_checks);
}

fn check_release_waits_for_the_checks(workflows: &Path) {
    let release = workflow(workflows, "release.yml");
    let compat = job(&release, "compat");
    let has = |lines: &[String], text: &str| lines.iter().any(|line| line.trim() == text);
    assert!(
        has(&compat, "uses: ./.github/workflows/compat.yml"),
        "{compat:#?}"
    );
    assert!(has(&compat, TAG_PUSH), "{compat:#?}");
    let publish = job(&release, "release");
    let needs = publish
        .iter()
        .find_map(|line| line.trim().strip_prefix("needs:"))
        .expect("release job needs");
    assert!(
        needs.contains("compat") && needs.contains("build"),
        "release needs {needs}"
    );
    // Signed, checked against the keys installs trust, and only then uploaded.
    assert!(needs.contains("release-signing"), "release needs {needs}");
    let step = |text: &str| {
        let found: Vec<_> = (0..publish.len())
            .filter(|&line| publish[line].contains(text))
            .collect();
        assert_eq!(found.len(), 1, "{text}");
        found[0]
    };
    let verify = step("run: sh scripts/verify-release.sh dist");
    assert!(step("sh scripts/sign-release.sh dist") < verify);
    assert!(verify < step("uses: softprops/action-gh-release"));
    assert!(
        !publish
            .iter()
            .any(|line| line.contains("continue-on-error") || line.contains("|| true")),
        "a failed check must stop the release"
    );
    // The packaged Linux files are started in stock containers first.
    assert!(needs.contains("dist-smoke"), "release needs {needs}");
    let smoke = job(&release, "dist-smoke");
    assert!(
        smoke
            .iter()
            .any(|line| line.contains("scripts/test-linux-dist.mjs dist")),
        "{smoke:#?}"
    );
    assert!(
        !smoke
            .iter()
            .any(|line| line.contains("continue-on-error") || line.contains("|| true")),
        "a failure in dist-smoke must fail the job"
    );
    // GitHub skips a job whose needed job failed or was skipped, unless its
    // condition uses a status function.
    for line in &publish {
        let line = line.trim();
        if line.starts_with("if:") {
            assert!(
                !["always()", "failure()", "cancelled()"]
                    .iter()
                    .any(|function| line.contains(function)),
                "release job runs after a failed check: {line}"
            );
        }
    }

    let called = workflow(workflows, "compat.yml");
    assert!(
        called.contains("\n  workflow_call:"),
        "compat.yml is not callable"
    );
    assert!(
        !called.contains("continue-on-error"),
        "a failure in compat.yml must fail the job"
    );
    let matrix = job(&called, "matrix");
    let run = matrix
        .iter()
        .position(|line| line.contains("scripts/test-compat-e2e.mjs"))
        .expect("compat.yml runs scripts/test-compat-e2e.mjs");
    assert!(
        !matrix[run].contains("||"),
        "the matrix result is ignored: {}",
        matrix[run]
    );
    assert!(
        !matrix[..run]
            .iter()
            .rev()
            .take_while(|line| !line.trim_start().starts_with("- "))
            .chain(
                matrix[..run]
                    .iter()
                    .rev()
                    .find(|line| line.trim_start().starts_with("- "))
            )
            .any(|line| line.trim() == "if: always()"),
        "the matrix step has a condition that hides its result"
    );
}
