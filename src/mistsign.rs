//! Bridge to mistsign, the separate file-signature CLI (formerly tc-sign).
//!
//! mistl does not implement file signatures itself. `mistl sign` / `mistl
//! verify` run `mistsign sign` / `mistsign verify` with the same arguments,
//! and `mistl key link-mistsign` connects the two identities: mistsign keeps
//! its own key, and this identity issues it a root -> leaf delegation
//! (`key.delegate`), which mistsign attaches to every signature so verifiers
//! attribute it to this DID.
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Overrides the mistsign executable (a path).
const ENV_BIN: &str = "MISTL_MISTSIGN";
/// Executable names tried on PATH, newest first. `tc-sign` is the old name.
const NAMES: [&str; 2] = ["mistsign", "tc-sign"];

/// Installs a mistsign that links with this mistl. Pinned, not `@latest`: which
/// delegation form mistsign reads depends on its commit, and mistl issues only
/// grants. Before changing the commit run `just test-mistsign-e2e` with it, then
/// change `mistl sign --help` and the docs too (a test compares them).
macro_rules! install_command {
    () => {
        "go install github.com/tik-choco/tc-sign/cmd/mistsign@489c12a126e9"
    };
}

pub const INSTALL_HINT: &str = concat!(
    "mistsign (file signatures for mistl) is not installed.
Install the build that works with this mistl, with Go 1.26 or later (https://go.dev/dl/):
  ",
    install_command!(),
    "
then make sure $(go env GOPATH)/bin is on PATH, or set MISTL_MISTSIGN to its path.
Other mistl versions: https://github.com/tik-choco/mistl/blob/develop/docs/identity.md#which-mistsign-to-install"
);

/// Locate the mistsign executable: `$MISTL_MISTSIGN`, else `mistsign` or
/// `tc-sign` on PATH.
pub fn find() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(ENV_BIN).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    find_in(std::env::var_os("PATH").as_deref()?)
}

fn find_in(path_var: &OsStr) -> Option<PathBuf> {
    NAMES.iter().find_map(|name| {
        let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        std::env::split_paths(path_var)
            .map(|dir| dir.join(&file))
            .find(|candidate| candidate.is_file())
    })
}

fn require() -> Result<PathBuf> {
    find().context(INSTALL_HINT)
}

/// `mistl <sub> ARGS...` -> `mistsign <sub> ARGS...` with inherited stdio;
/// exits with mistsign's exit code (verify: 0 valid, 2 invalid, 1 error).
pub fn run(sub: &str, args: &[OsString]) -> Result<()> {
    let bin = require()?;
    let status = Command::new(&bin)
        .arg(sub)
        .args(args)
        .status()
        .with_context(|| format!("run {}", bin.display()))?;
    match status.code() {
        Some(0) => Ok(()),
        Some(code) => std::process::exit(code),
        None => bail!("{} {sub} was terminated", bin.display()),
    }
}

/// `mistl sign`: warn when the mistsign key is not linked to a root
/// identity (its signatures would not verify as this DID), then sign.
pub fn sign(args: &[OsString]) -> Result<()> {
    let bin = require()?;
    if !args
        .iter()
        .any(|a| a.to_string_lossy().starts_with("--keystore"))
    {
        if let Some(hint) = link_hint(&bin) {
            eprintln!("{hint}");
        }
    }
    run("sign", args)
}

fn link_hint(bin: &Path) -> Option<String> {
    let out = Command::new(bin)
        .args(["key", "show", "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return Some(
            "hint: mistsign has no key yet. Create one with `mistsign key generate`, \
             then run `mistl key link-mistsign` to sign as your mistl identity."
                .to_string(),
        );
    }
    let shown: Value = serde_json::from_slice(&out.stdout).ok()?;
    hint_for(&shown, crate::identity::stored_did().as_deref())
}

/// What `mistl sign` should warn about, given `mistsign key show --json` and
/// this machine's mistl DID: no delegation, or a delegation from another
/// root, so that signatures would verify as someone else (for example after
/// `mistl key import` replaced the identity, or a mistsign key linked on
/// another machine). Only mistl knows its own DID; expiry and other checks
/// of the delegation are mistsign's.
fn hint_for(shown: &Value, own_did: Option<&str>) -> Option<String> {
    // Display only: a Grant-aware mistsign shows a grant, older ones the
    // delegation.
    let root = shown
        .pointer("/grant/iss")
        .or_else(|| shown.pointer("/delegation/root"))
        .and_then(Value::as_str)
        .filter(|root| !root.is_empty());
    let Some(root) = root else {
        return Some(
            "hint: this mistsign key is not linked to your mistl identity; signatures \
             will name only the mistsign key. Run `mistl key link-mistsign` to link it."
                .to_string(),
        );
    };
    let own = own_did.filter(|own| *own != root)?;
    Some(format!(
        "warning: this mistsign key signs for {root}, not for this mistl identity \
         ({own}). Run `mistl key link-mistsign` to sign as {own}, or pass --keystore \
         to use another mistsign key."
    ))
}

/// `mistl key link-mistsign`: grant file-sign (and optionally agreement) to
/// the local mistsign key and install each grant with `mistsign key link -`.
pub fn link(ttl: Option<&str>, agreement: bool, keystore: Option<&Path>) -> Result<()> {
    let bin = require()?;
    let store_args = |cmd: &mut Command| {
        if let Some(dir) = keystore {
            cmd.arg("--keystore").arg(dir);
        }
    };

    let mut did_cmd = Command::new(&bin);
    did_cmd.args(["key", "did"]);
    store_args(&mut did_cmd);
    let out = did_cmd
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("run {} key did", bin.display()))?;
    if !out.status.success() {
        bail!(
            "mistsign has no key to link ({}). Create one with `mistsign key generate` and retry",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let leaf = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !leaf.starts_with("did:key:") {
        bail!("unexpected output from mistsign key did: {leaf}");
    }

    let mut uses = vec![("file-sign", ttl)];
    if agreement {
        uses.push(("agreement", None));
    }
    for (purpose, ttl) in uses {
        let response = crate::cli::request(
            "key.delegate",
            json!({ "leaf": leaf, "uses": [purpose], "ttl": ttl, "kind": "native" }),
        )?;
        let grant = response
            .pointer("/grants/0")
            .context("the daemon returned no grant")?;
        install(&bin, keystore, grant)?;
        let root = grant["iss"].as_str().unwrap_or("?");
        let exp = grant["exp"]
            .as_i64()
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map_or_else(|| "?".to_string(), |at| at.to_rfc3339());
        println!(
            "linked mistsign key {leaf} ({purpose})\n  signs as {root} until {exp}\n  \
             verify with: mistl verify --expect {root} <file>"
        );
    }
    Ok(())
}

fn install(bin: &Path, keystore: Option<&Path>, grant: &Value) -> Result<()> {
    let mut link_cmd = Command::new(bin);
    link_cmd.args(["key", "link"]);
    if let Some(dir) = keystore {
        link_cmd.arg("--keystore").arg(dir);
    }
    let mut child = link_cmd
        .arg("-")
        .stdin(Stdio::piped())
        .spawn()
        .with_context(|| format!("run {} key link", bin.display()))?;
    child
        .stdin
        .take()
        .context("mistsign stdin")?
        .write_all(serde_json::to_string(grant)?.as_bytes())?;
    let status = child.wait()?;
    if !status.success() {
        bail!(
            "mistsign key link failed ({status}). If mistsign rejected the delegation, it does \
             not match this mistl. Install the matching build and retry:\n  {}",
            install_command!()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_hint_checks_the_linked_root() {
        let shown = |root: &str| json!({"did":"did:key:zLeaf","delegation":{"root":root,"exp":"2027-01-01T00:00:00.000Z"}});
        assert!(hint_for(&json!({"did":"did:key:zLeaf"}), Some("did:key:zMe")).is_some());
        assert_eq!(hint_for(&shown("did:key:zMe"), Some("did:key:zMe")), None);
        // No local identity to compare with: nothing to warn about.
        assert_eq!(hint_for(&shown("did:key:zOther"), None), None);
        let granted = json!({"did":"did:key:zLeaf","grant":{"iss":"did:key:zMe"}});
        assert_eq!(hint_for(&granted, Some("did:key:zMe")), None);
        let other = hint_for(&shown("did:key:zOther"), Some("did:key:zMe")).unwrap();
        assert!(other.contains("did:key:zOther") && other.contains("did:key:zMe"));
    }

    /// The help text and the docs name the same pinned commit as the hint.
    #[test]
    fn install_guides_name_the_pinned_mistsign() {
        let command = install_command!();
        assert!(INSTALL_HINT.contains(command));
        let mut cli = <crate::cli::Cli as clap::CommandFactory>::command();
        let help = cli
            .find_subcommand_mut("sign")
            .unwrap()
            .render_long_help()
            .to_string();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(help.contains(command), "{help}");
        assert!(include_str!("../docs/cli.md").contains(command));
        let identity = include_str!("../docs/identity.md");
        let row = format!("| v0.4.0-beta.4 and later | grant | `{command}` |");
        assert!(identity.contains(&row));
    }

    fn touch(dir: &Path, name: &str) {
        let file = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(file, b"").unwrap();
    }

    #[test]
    fn prefers_mistsign_then_old_name() {
        let base = std::env::temp_dir().join(format!("mistl-mistsign-{}", std::process::id()));
        let (a, b) = (base.join("a"), base.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();

        assert_eq!(find_in(&path), None);
        touch(&a, "tc-sign");
        assert_eq!(find_in(&path).unwrap().parent(), Some(a.as_path()));
        touch(&b, "mistsign");
        let found = find_in(&path).unwrap();
        assert_eq!(found.parent(), Some(b.as_path()));
        assert!(
            found
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("mistsign")
        );
        std::fs::remove_dir_all(&base).unwrap();
    }
}
