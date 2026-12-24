use sha2::{Digest, Sha256};
use std::{env, fs, path::Path, process::Command};

fn hash_tree(path: &Path, hash: &mut Sha256) {
    if path.is_dir() {
        let mut paths: Vec<_> = fs::read_dir(path)
            .expect("reading build inputs")
            .map(|e| e.expect("build input").path())
            .collect();
        paths.sort();
        for p in paths {
            if matches!(
                p.file_name().and_then(|s| s.to_str()),
                Some(".git" | "target")
            ) {
                continue;
            }
            hash_tree(&p, hash);
        }
    } else if path.is_file() {
        hash.update(path.to_string_lossy().as_bytes());
        hash.update([0]);
        hash.update(fs::read(path).expect("reading build input"));
    }
}

fn git(args: &[&str]) -> String {
    Command::new("git")
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

fn main() {
    let channel = env::var("MISTL_BUILD_CHANNEL").unwrap_or_else(|_| "dev".into());
    assert!(
        matches!(channel.as_str(), "dev" | "preview" | "stable"),
        "invalid MISTL_BUILD_CHANNEL"
    );
    let target = env::var("TARGET").unwrap_or_default();
    let profile = env::var("PROFILE").unwrap_or_default();
    let commit = git(&["rev-parse", "HEAD"]);
    // CI stamps the release version into Cargo.toml before building, which
    // git would report as a local change; it sets MISTL_BUILD_DIRTY instead.
    let dirty = match env::var("MISTL_BUILD_DIRTY") {
        Ok(value) => value == "true",
        Err(_) => !git(&["status", "--porcelain", "--untracked-files=normal"]).is_empty(),
    };
    let mut hash = Sha256::new();
    for input in [
        "src",
        "crates",
        "Cargo.toml",
        "Cargo.lock",
        "build.rs",
        ".cargo/config.toml",
        ".mistlib-src/mistlib-core",
        ".mistlib-src/mistlib-native",
        ".mistlib-consensus-src/mistlib-consensus-core",
        ".mistlib-consensus-src/mistlib-consensus-native",
    ] {
        println!("cargo:rerun-if-changed={input}");
        hash_tree(Path::new(input), &mut hash);
    }
    // Only a mistlib that has the local link exports what `src/peer_relay.rs` uses.
    println!("cargo:rustc-check-cfg=cfg(mistlib_local_link)");
    if Path::new(".mistlib-src/mistlib-core/src/transport/local_link.rs").is_file() {
        println!("cargo:rustc-cfg=mistlib_local_link");
    }
    for input in [
        &channel,
        &target,
        &profile,
        &commit,
        &env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default(),
    ] {
        hash.update(input.as_bytes());
        hash.update([0]);
    }
    // Guides linked from the CLI must match the binary: a release points to its
    // own tag. Other builds, and `just install` (`<tag>+local`), have no tag.
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let docs_ref = if channel == "stable" && !version.contains('+') {
        format!("v{version}")
    } else {
        "main".into()
    };
    let build_id = format!("{:x}", hash.finalize());
    let workspace_id = format!(
        "{:x}",
        Sha256::digest(env::var("CARGO_MANIFEST_DIR").unwrap().as_bytes())
    );
    for (key, value) in [
        ("TARGET", target),
        ("CHANNEL", channel),
        ("DOCS_REF", docs_ref),
        ("PROFILE", profile),
        (
            "DIRTY",
            if commit.is_empty() {
                "unknown".into()
            } else {
                dirty.to_string()
            },
        ),
        ("COMMIT", commit),
        ("BUILD_ID", build_id),
        ("WORKSPACE_ID", workspace_id[..12].to_string()),
    ] {
        println!("cargo:rustc-env=MISTL_{key}={value}");
    }
    println!("cargo:rerun-if-env-changed=MISTL_BUILD_CHANNEL");
    println!("cargo:rerun-if-env-changed=MISTL_BUILD_DIRTY");
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/index");
}
