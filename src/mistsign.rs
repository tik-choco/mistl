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

pub const INSTALL_HINT: &str = "mistsign (file signatures for mistl) is not installed.
Install it with Go 1.26 or later (https://go.dev/dl/):
  go install github.com/tik-choco/tc-sign/cmd/mistsign@latest
then make sure $(go env GOPATH)/bin is on PATH, or set MISTL_MISTSIGN to its path.
Details: https://github.com/tik-choco/tc-sign";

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

fn link_hint(bin: &Path) -> Option<&'static str> {
    let out = Command::new(bin)
        .args(["key", "show", "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return Some(
            "hint: mistsign has no key yet. Create one with `mistsign key generate`, \
             then run `mistl key link-mistsign` to sign as your mistl identity.",
        );
    }
    let shown: Value = serde_json::from_slice(&out.stdout).ok()?;
    let linked = shown
        .pointer("/delegation/root")
        .and_then(Value::as_str)
        .is_some_and(|root| !root.is_empty());
    (!linked).then_some(
        "hint: this mistsign key is not linked to your mistl identity; signatures \
         will name only the mistsign key. Run `mistl key link-mistsign` to link it.",
    )
}

/// `mistl key link-mistsign`: delegate this identity to the local mistsign
/// key and install the delegation there with `mistsign key link -`.
pub fn link(ttl: &str, keystore: Option<&Path>) -> Result<()> {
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

    let delegation = crate::cli::request("key.delegate", json!({ "leaf": leaf, "ttl": ttl }))?;

    let mut link_cmd = Command::new(&bin);
    link_cmd.args(["key", "link"]);
    store_args(&mut link_cmd);
    let mut child = link_cmd
        .arg("-")
        .stdin(Stdio::piped())
        .spawn()
        .with_context(|| format!("run {} key link", bin.display()))?;
    child
        .stdin
        .take()
        .context("mistsign stdin")?
        .write_all(serde_json::to_string(&delegation)?.as_bytes())?;
    let status = child.wait()?;
    if !status.success() {
        bail!("mistsign key link failed ({status})");
    }
    let field = |k: &str| delegation.get(k).and_then(Value::as_str).unwrap_or("?");
    println!(
        "linked mistsign key {leaf}\n  signs as {} until {}\n  verify with: mistl verify --expect {} <file>",
        field("root"),
        field("exp"),
        field("root"),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
