use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::{config::Config, runtime, statefile};

/// The highest format this version can read. Bump only in a release that writes
/// state previous releases cannot read. Older binaries then report the higher
/// format and refuse it in their pre-update check.
const SUPPORTED: u32 = 2;
/// What every release can read, including those without a state check.
pub(super) const BASE: u32 = 1;
/// The root key is protected (`mistl key protect`). Recorded only while it is,
/// so that everyone else can still go back to an earlier release.
pub(super) const PROTECTED_KEY: u32 = 2;
const FILE: &str = "state-format.json";

#[derive(Deserialize, Serialize)]
struct Format {
    format: u32,
    written_by: String,
}

fn read(data: &Path) -> Result<Option<Format>> {
    statefile::read_optional_json(&data.join(FILE))
}

fn write(data: &Path, format: u32) -> Result<()> {
    let marker = Format {
        format,
        written_by: super::CURRENT_VERSION.into(),
    };
    statefile::write_private(&data.join(FILE), &serde_json::to_vec(&marker)?)
        .with_context(|| format!("writing {FILE}"))
}

/// Called with the daemon lock held, before the daemon loads its state.
pub(crate) fn record() {
    let result = (|| -> Result<()> {
        let data = runtime::dirs(false)?;
        let format = settle(&data)?;
        if format > SUPPORTED {
            warn!("this daemon supports state formats up to {SUPPORTED}, not {format}");
        }
        if read(&data)?.is_none() {
            write(&data, format)?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        warn!("could not update {FILE}: {error:#}");
    }
}

/// Make the recorded format match how the root key is stored, and return it.
/// A format written by a newer release is left alone.
pub(crate) fn settle(data: &Path) -> Result<u32> {
    let recorded = read(data)?.map_or(BASE, |marker| marker.format);
    if recorded > SUPPORTED {
        return Ok(recorded);
    }
    let needed = if crate::identity::key_is_protected(data)? {
        PROTECTED_KEY
    } else {
        BASE
    };
    if recorded != needed {
        write(data, needed)?;
    }
    Ok(needed)
}

/// Called before the first protected file is written: an interruption must not
/// leave a protected key that earlier releases take for readable.
pub(crate) fn require_protected_key(data: &Path) -> Result<()> {
    if read(data)?.is_none_or(|marker| marker.format < PROTECTED_KEY) {
        write(data, PROTECTED_KEY)?;
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("instance state failed the compatibility check")]
pub(crate) struct InvalidState;

fn check_format(dir: &Path) -> Result<()> {
    if let Some(marker) = read(dir)? {
        ensure!(
            marker.format <= SUPPORTED,
            "{FILE}: state format {} was written by v{}; this version supports {}",
            marker.format,
            marker.written_by,
            SUPPORTED
        );
    }
    Ok(())
}

fn check_config(dir: &Path) -> Result<()> {
    let path = dir.join("config.toml");
    if let Some(config) = Config::read_only(&path)? {
        config
            .validate_network()
            .with_context(|| format!("validating {}", path.display()))?;
    }
    Ok(())
}

fn report_problem<T>(problems: &mut Vec<String>, result: Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            problems.push(format!("{error:#}"));
            None
        }
    }
}

fn check_data(dir: &Path, problems: &mut Vec<String>) -> Result<()> {
    report_problem(problems, runtime::missing_instance_marker(dir));
    report_problem(problems, check_format(dir));
    let mut entries: Vec<_> = std::fs::read_dir(dir)?
        .filter_map(|entry| {
            report_problem(
                problems,
                entry.with_context(|| format!("reading an entry in {}", dir.display())),
            )
        })
        .collect();
    entries.sort_unstable_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let path = entry.path();
        if name.as_encoded_bytes().ends_with(b".json")
            && name != "instance.json"
            && name != FILE
            && name != "daemon.json"
            && report_problem(
                problems,
                entry
                    .file_type()
                    .with_context(|| format!("reading {}", path.display())),
            )
            .is_some_and(|kind| !kind.is_dir())
        {
            report_problem(
                problems,
                statefile::read_optional_json::<serde_json::Value>(&path),
            );
        }
    }
    Ok(())
}

pub(crate) fn cmd_check() -> Result<()> {
    let mut problems = Vec::new();
    let config = report_problem(
        &mut problems,
        runtime::dirs(true).context("opening config directory"),
    );
    let data = report_problem(
        &mut problems,
        runtime::dirs(false).context("opening data directory"),
    );
    let mut internal_error = config.is_none() || data.is_none();
    if let Some(config) = config {
        report_problem(&mut problems, check_config(&config));
    }
    if let Some(data) = data {
        let checked = check_data(&data, &mut problems);
        internal_error |= report_problem(
            &mut problems,
            checked.with_context(|| format!("listing {}", data.display())),
        )
        .is_none();
    }
    print_report(problems, internal_error)
}

pub(crate) fn print_report(problems: Vec<String>, internal_error: bool) -> Result<()> {
    let ok = problems.is_empty();
    writeln!(
        std::io::stdout().lock(),
        "{}",
        serde_json::json!({
            "ok": ok,
            "version": super::CURRENT_VERSION,
            "state_format": SUPPORTED,
            "problems": problems,
        })
    )?;
    ensure!(
        !internal_error,
        "could not complete the instance state check"
    );
    if !ok {
        return Err(InvalidState.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_protected_key_raises_the_format_and_newer_formats_stay() {
        let data =
            std::env::temp_dir().join(format!("mistl-format-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&data).unwrap();
        let recorded = || read(&data).unwrap().map(|marker| marker.format);
        assert_eq!(settle(&data).unwrap(), BASE);
        assert_eq!(recorded(), None);
        require_protected_key(&data).unwrap();
        assert_eq!(recorded(), Some(PROTECTED_KEY));
        check_format(&data).unwrap();
        // Interrupted before the key was protected.
        assert_eq!(settle(&data).unwrap(), BASE);
        assert_eq!(recorded(), Some(BASE));
        write(&data, SUPPORTED + 1).unwrap();
        require_protected_key(&data).unwrap();
        assert_eq!(settle(&data).unwrap(), SUPPORTED + 1);
        assert_eq!(recorded(), Some(SUPPORTED + 1));
        assert!(check_format(&data).is_err());
        std::fs::remove_dir_all(&data).unwrap();
    }
}
