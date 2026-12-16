//! Unpacks the binary from a release archive, in memory.
//!
//! Nothing here is trusted: the caller checks the archive's SHA-256 first and
//! the unpacked binary's SHA-256 afterwards, both against the signed
//! `SHA256SUMS.txt`. Entry names are only compared, never used as paths.

use std::io::{Cursor, Read};

use anyhow::{Context, Result, ensure};

/// `mistl-v{version}-{target}.zip` for Windows, `.tar.gz` elsewhere.
pub(super) fn name(version: &str, target: &str) -> String {
    let ext = if target.contains("windows") {
        "zip"
    } else {
        "tar.gz"
    };
    format!("mistl-v{version}-{target}.{ext}")
}

/// The `mistl` / `mistl.exe` file at the top of `archive`, at most `max` bytes.
pub(super) fn extract(archive: &[u8], target: &str, max: u64) -> Result<Vec<u8>> {
    if target.contains("windows") {
        let mut zip = zip::ZipArchive::new(Cursor::new(archive)).context("opening zip")?;
        let entry = zip.by_name("mistl.exe").context("finding mistl.exe")?;
        ensure!(entry.is_file(), "mistl.exe is not a file");
        read_limited(entry, max)
    } else {
        // Bounds the skipped entries as well as the wanted one.
        let gz = flate2::read::GzDecoder::new(archive).take(max.saturating_mul(2));
        let mut tar = tar::Archive::new(gz);
        for entry in tar.entries().context("opening tar")? {
            let entry = entry.context("reading tar entry")?;
            if entry.path_bytes().as_ref() == b"mistl" {
                ensure!(entry.header().entry_type().is_file(), "mistl is not a file");
                let size = entry.size();
                let bytes = read_limited(entry, max)?;
                ensure!(bytes.len() as u64 == size, "mistl is cut short");
                return Ok(bytes);
            }
        }
        anyhow::bail!("the archive has no mistl file")
    }
}

fn read_limited(reader: impl Read, max: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(max + 1)
        .read_to_end(&mut bytes)
        .context("unpacking")?;
    ensure!(bytes.len() as u64 <= max, "unpacks to over {max} bytes");
    Ok(bytes)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::io::Write;

    const LINUX: &str = "x86_64-unknown-linux-gnu";
    const WINDOWS: &str = "x86_64-pc-windows-msvc";

    pub(in crate::update) fn pack(target: &str, name: &str, data: &[u8]) -> Vec<u8> {
        if target.contains("windows") {
            let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("README.md", options).unwrap();
            zip.write_all(b"dummy").unwrap();
            zip.start_file(name, options).unwrap();
            zip.write_all(data).unwrap();
            zip.finish().unwrap().into_inner()
        } else {
            let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            let mut tar = tar::Builder::new(gz);
            for (name, data) in [("README.md", &b"dummy"[..]), (name, data)] {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o755);
                tar.append_data(&mut header, name, data).unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap()
        }
    }

    #[test]
    fn extracts_only_the_binary_for_every_platform() {
        for (target, name) in [(LINUX, "mistl"), (WINDOWS, "mistl.exe")] {
            let archive = pack(target, name, b"dummy binary");
            assert_eq!(extract(&archive, target, 1024).unwrap(), b"dummy binary");
            let other = pack(target, "nested/mistl", b"dummy binary");
            assert!(extract(&other, target, 1024).is_err());
        }
    }

    #[test]
    fn rejects_bombs_truncation_and_garbage() {
        for (target, name) in [(LINUX, "mistl"), (WINDOWS, "mistl.exe")] {
            let archive = pack(target, name, &[0; 4096]);
            let error = extract(&archive, target, 1000).unwrap_err();
            assert!(extract(&archive, target, 4096).is_ok());
            assert!(!format!("{error:#}").is_empty());
            assert!(extract(&archive[..archive.len() / 2], target, 4096).is_err());
            assert!(extract(b"garbage", target, 4096).is_err());
        }
    }

    #[test]
    fn a_link_named_like_the_binary_is_refused() {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        tar.append_link(&mut header, "mistl", "/dev/null").unwrap();
        let archive = tar.into_inner().unwrap().finish().unwrap();
        assert!(extract(&archive, LINUX, 1024).is_err());
    }
}
