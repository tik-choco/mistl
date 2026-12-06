//! Append-only agreement snapshots, with one rotated generation retained.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, ensure};

use super::agreement::Record;

const FILE: &str = "agentnet-agreements.jsonl";
const PREVIOUS: &str = "agentnet-agreements.previous.jsonl";
const MAX_ENTRIES: usize = 10_000;
const MAX_BYTES: usize = 16 * 1024 * 1024;

pub(super) const DEFAULT_LIMIT: usize = 20;
pub(super) const MAX_LIMIT: usize = 100;

#[derive(Default)]
struct Position {
    entries: usize,
    bytes: usize,
}

pub(super) struct Journal {
    dir: PathBuf,
    max_entries: usize,
    max_bytes: usize,
    position: Mutex<Option<Position>>,
}

impl Journal {
    pub fn open(dir: PathBuf) -> Result<Self> {
        Self::with_limits(dir, MAX_ENTRIES, MAX_BYTES)
    }

    pub(super) fn with_limits(dir: PathBuf, max_entries: usize, max_bytes: usize) -> Result<Self> {
        for file in [FILE, PREVIOUS] {
            crate::statefile::restrict_existing(&dir.join(file));
        }
        let position = Self::recover(&dir.join(FILE), max_bytes)?;
        Ok(Self {
            dir,
            max_entries,
            max_bytes,
            position: Mutex::new(Some(position)),
        })
    }

    fn recover(path: &Path, max_bytes: usize) -> Result<Position> {
        let bytes = Self::read_generation(path, max_bytes)?;
        let complete = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |end| end + 1);
        if complete < bytes.len() {
            let file = OpenOptions::new().write(true).open(path)?;
            file.set_len(complete as u64)?;
            file.sync_data()?;
        }
        Ok(Position {
            entries: bytes[..complete]
                .iter()
                .filter(|byte| **byte == b'\n')
                .count(),
            bytes: complete,
        })
    }

    fn read_generation(path: &Path, max_bytes: usize) -> Result<Vec<u8>> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error).with_context(|| format!("opening {}", path.display())),
        };
        let mut bytes = Vec::new();
        file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= max_bytes,
            "agreement journal exceeds its byte limit"
        );
        Ok(bytes)
    }

    pub fn append(&self, record: &Record) -> Result<()> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        ensure!(
            line.len() <= self.max_bytes,
            "agreement record exceeds journal size limit"
        );
        let mut position = self.position.lock().expect("agentnet journal");
        let path = self.dir.join(FILE);
        // Reconcile from disk before the next append if any I/O below fails.
        let mut next = match position.take() {
            Some(position) => position,
            None => Self::recover(&path, self.max_bytes)?,
        };
        let rotate = next.entries >= self.max_entries || next.bytes + line.len() > self.max_bytes;
        if rotate {
            fs::rename(&path, self.dir.join(PREVIOUS)).context("rotating agreement journal")?;
            next = Position::default();
        }
        crate::statefile::create_private_dir(&self.dir)?;
        let mut options = OpenOptions::new();
        options.append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        file.write_all(&line)?;
        file.sync_data()?;
        #[cfg(unix)]
        if next.bytes == 0 {
            File::open(&self.dir)?.sync_all()?;
        }
        next.entries += 1;
        next.bytes += line.len();
        *position = Some(next);
        Ok(())
    }

    pub fn recent(&self, net: Option<&str>, limit: usize) -> Result<Vec<Record>> {
        let _position = self.position.lock().expect("agentnet journal");
        let mut seen = HashSet::new();
        let mut records = Vec::new();
        for file in [FILE, PREVIOUS] {
            let bytes = Self::read_generation(&self.dir.join(file), self.max_bytes)?;
            // A crash may have left a partial final line after the last newline.
            let mut lines = bytes.rsplit(|byte| *byte == b'\n');
            lines.next();
            for line in lines {
                let record: Record = serde_json::from_slice(line)
                    .with_context(|| format!("reading agreement record in {file}"))?;
                if net.is_none_or(|net| net == record.net)
                    && let (Some(provider), Some(id)) =
                        (record.accept["from"].as_str(), record.accept["id"].as_str())
                    && seen.insert((record.net.clone(), provider.to_owned(), id.to_owned()))
                {
                    records.push(record);
                    if records.len() == limit {
                        return Ok(records);
                    }
                }
            }
        }
        Ok(records)
    }
}
