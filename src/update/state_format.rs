use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::{config::Config, runtime, statefile};

/// Bump only in a release that writes state previous releases cannot read.
/// Older binaries then report the higher format and refuse it in their
/// pre-update check.
pub const STATE_FORMAT: u32 = 1;
const FILE: &str = "state-format.json";

#[derive(Deserialize, Serialize)]
struct Format {
    format: u32,
    written_by: String,
}

/// Called with the daemon lock held, before the daemon loads its state.
pub(crate) fn record() {
    let result = (|| -> Result<()> {
        let dir = runtime::dirs(false)?;
        let path = dir.join(FILE);
        let existing = statefile::read_optional_json::<Format>(&path)?;
        if let Some(existing) = existing
            && existing.format >= STATE_FORMAT
        {
            if existing.format > STATE_FORMAT {
                warn!(
                    "state format {} was written by v{}; this daemon supports {}",
                    existing.format, existing.written_by, STATE_FORMAT
                );
            }
            return Ok(());
        }
        let marker = Format {
            format: STATE_FORMAT,
            written_by: super::CURRENT_VERSION.into(),
        };
        statefile::write_private(&path, &serde_json::to_vec(&marker)?)
    })();
    if let Err(error) = result {
        warn!("could not update {FILE}: {error:#}");
    }
}

#[derive(Debug, thiserror::Error)]
#[error("instance state failed the compatibility check")]
pub(crate) struct InvalidState;

fn check_format(dir: &Path) -> Result<()> {
    if let Some(marker) = statefile::read_optional_json::<Format>(&dir.join(FILE))? {
        ensure!(
            marker.format <= STATE_FORMAT,
            "{FILE}: state format {} was written by v{}; this version supports {}",
            marker.format,
            marker.written_by,
            STATE_FORMAT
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
            "state_format": STATE_FORMAT,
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
