//! Public Hugging Face metadata only. Discovery is not an installation source.
use crate::cache;
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use reqwest::{Client, Url, redirect::Policy};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs::OpenOptions,
    io::Read,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const API: &str = "https://huggingface.co/api/models";
const CACHE: &str = "hub-candidates-v1.json";
const MAX_DOCUMENT: usize = 2 * 1024 * 1024;
const MAX_RESULTS: usize = 20;
const MAX_FILES: usize = 24;

#[derive(Args)]
pub(crate) struct DiscoverArgs {
    /// Case-insensitive model name or identifier. With --refresh, sent to the Hub.
    query: Option<String>,
    /// Explicitly fetch public Hub metadata and replace the offline snapshot.
    #[arg(long)]
    refresh: bool,
    /// Only show repositories with the exact publisher tag 'uncensored'.
    #[arg(long)]
    uncensored: bool,
    /// Filter by a Hub task label (for example text-generation or sentence-similarity).
    #[arg(long)]
    task: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HubModel {
    id: String,
    sha: Option<String>,
    last_modified: Option<String>,
    #[serde(rename = "pipeline_tag", alias = "pipelineTag")]
    pipeline_tag: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    gated: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct HubTreeEntry {
    #[serde(rename = "type")]
    kind: String,
    path: String,
    size: Option<u64>,
    lfs: Option<HubLfs>,
}

#[derive(Deserialize)]
struct HubLfs {
    oid: String,
    size: u64,
}

#[derive(Serialize, Deserialize)]
struct CandidateFile {
    path: String,
    size: u64,
    // This is publisher/Hub metadata, not a digest computed by MISTL.
    reported_sha256: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Candidate {
    id: String,
    revision: String,
    last_modified: Option<String>,
    task: Option<String>,
    licenses_reported: Vec<String>,
    uncensored_self_reported: bool,
    files: Vec<CandidateFile>,
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    fetched_at_unix: u64,
    candidates: Vec<Candidate>,
}

#[derive(Serialize)]
struct DiscoveryReport<'a> {
    source: &'static str,
    status: &'static str,
    from_cache: bool,
    fetched_at_unix: u64,
    candidates: Vec<&'a Candidate>,
}

fn ascii_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 96
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
}

fn revision_is_valid(s: &str, length: usize) -> bool {
    s.len() == length && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn repo_is_valid(s: &str) -> bool {
    fn segment(s: &str) -> bool {
        !s.is_empty()
            && s.len() <= 96
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    }
    s.split_once('/')
        .is_some_and(|(owner, name)| segment(owner) && segment(name))
}

fn gguf_path(s: &str) -> bool {
    s.len() <= 512
        && s.to_ascii_lowercase().ends_with(".gguf")
        && s.split('/').all(|s| {
            !s.is_empty()
                && s != "."
                && s != ".."
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_+. ".contains(&b))
        })
}

impl HubModel {
    fn candidate(self) -> Option<Candidate> {
        let revision = self.sha?;
        if !repo_is_valid(&self.id)
            || !revision_is_valid(&revision, 40)
            || self
                .gated
                .is_some_and(|gated| gated != serde_json::Value::Bool(false))
        {
            return None;
        }
        Some(Candidate {
            id: self.id,
            revision,
            last_modified: self
                .last_modified
                .filter(|s| ascii_label(s) && s.ends_with('Z')),
            task: self.pipeline_tag.filter(|s| ascii_label(s)),
            licenses_reported: self
                .tags
                .iter()
                .filter_map(|t| t.strip_prefix("license:"))
                .filter(|s| ascii_label(s))
                .take(8)
                .map(str::to_owned)
                .collect(),
            uncensored_self_reported: self.tags.iter().any(|t| t == "uncensored"),
            files: Vec::new(),
        })
    }
}

impl HubTreeEntry {
    fn file(self) -> Option<CandidateFile> {
        if self.kind != "file" || !gguf_path(&self.path) {
            return None;
        }
        let (size, reported_sha256) = match self.lfs {
            Some(lfs) => (lfs.size, Some(lfs.oid).filter(|s| revision_is_valid(s, 64))),
            None => (self.size?, None),
        };
        (size > 0).then_some(CandidateFile {
            path: self.path,
            size,
            reported_sha256,
        })
    }
}

async fn fetch_json<T: DeserializeOwned>(client: &Client, url: Url) -> Result<T> {
    let mut response = client
        .get(url)
        .send()
        .await
        .context("Reading public Hub metadata")?;
    ensure!(
        response.status().is_success(),
        "Hugging Face Hub returned HTTP {}",
        response.status()
    );
    ensure!(
        response
            .content_length()
            .is_none_or(|n| n <= MAX_DOCUMENT as u64),
        "Hugging Face Hub metadata response too large"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= MAX_DOCUMENT - bytes.len(),
            "Hugging Face Hub metadata response too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).context("Decoding public Hub metadata")
}

async fn refresh(options: &DiscoverArgs) -> Result<Snapshot> {
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(8))
        .build()?;
    let mut url = Url::parse(API)?;
    url.query_pairs_mut()
        .append_pair("filter", "gguf")
        .append_pair("sort", "lastModified")
        .append_pair("direction", "-1")
        .append_pair("limit", "20");
    for field in ["sha", "lastModified", "pipeline_tag", "tags", "gated"] {
        url.query_pairs_mut().append_pair("expand", field);
    }
    if let Some(query) = options.query.as_deref() {
        url.query_pairs_mut().append_pair("search", query);
    }
    if let Some(task) = options.task.as_deref() {
        url.query_pairs_mut().append_pair("pipeline_tag", task);
    }
    if options.uncensored {
        url.query_pairs_mut().append_pair("filter", "uncensored");
    }
    let models: Vec<HubModel> = fetch_json(&client, url).await?;
    let mut candidates = Vec::new();
    for mut candidate in models
        .into_iter()
        .take(MAX_RESULTS)
        .filter_map(HubModel::candidate)
        .filter(|c| options.uncensored == c.uncensored_self_reported)
        .filter(|c| {
            options
                .task
                .as_deref()
                .is_none_or(|task| c.task.as_deref() == Some(task))
        })
        .take(6)
    {
        let mut tree = Url::parse(&format!(
            "{API}/{}/tree/{}",
            candidate.id, candidate.revision
        ))?;
        tree.query_pairs_mut().append_pair("recursive", "true");
        let files: Vec<HubTreeEntry> = fetch_json(&client, tree).await?;
        candidate.files = files
            .into_iter()
            .filter_map(HubTreeEntry::file)
            .take(MAX_FILES)
            .collect();
        if !candidate.files.is_empty() {
            candidates.push(candidate);
        }
    }
    let fetched_at_unix = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    Ok(Snapshot {
        fetched_at_unix,
        candidates,
    })
}

fn read_snapshot(root: &Path) -> Result<Snapshot> {
    let path = root.join(CACHE);
    if cache::regular(&path)?.is_none() {
        bail!(
            "No Hub discovery snapshot. Run 'mistl lm discover --refresh' to fetch public metadata."
        );
    }
    let file = cache::open_file(&path, OpenOptions::new().read(true))?;
    let mut bytes = Vec::new();
    file.take(MAX_DOCUMENT as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_DOCUMENT,
        "Hub discovery snapshot is too large; refresh it."
    );
    let snapshot: Snapshot =
        serde_json::from_slice(&bytes).context("Invalid Hub discovery snapshot; refresh it")?;
    ensure!(
        snapshot.candidates.len() <= MAX_RESULTS
            && snapshot.candidates.iter().all(|c| {
                repo_is_valid(&c.id)
                    && revision_is_valid(&c.revision, 40)
                    && c.task.as_deref().is_none_or(ascii_label)
                    && c.last_modified.as_deref().is_none_or(ascii_label)
                    && c.licenses_reported.iter().all(|l| ascii_label(l))
                    && c.files.len() <= MAX_FILES
                    && c.files.iter().all(|f| {
                        gguf_path(&f.path)
                            && f.size > 0
                            && f.reported_sha256
                                .as_deref()
                                .is_none_or(|s| revision_is_valid(s, 64))
                    })
            }),
        "Invalid Hub discovery metadata; refresh the snapshot."
    );
    Ok(snapshot)
}

/// A snapshot is public publisher metadata, not a model approved for local use.
#[derive(Serialize)]
pub(crate) struct CachedSearch {
    source: &'static str,
    fetched_at_unix: u64,
    candidates: Vec<SearchCandidate>,
}

#[derive(Serialize)]
struct SearchCandidate {
    #[serde(flatten)]
    metadata: Candidate,
    known_fit: Option<bool>,
    speed_tokens_per_second: Option<f64>,
    runnable: bool,
}

pub(crate) fn cached_search(
    root: &Path,
    query: Option<&str>,
    filters: &crate::LocalSearchFilters,
) -> Result<CachedSearch> {
    let snapshot = read_snapshot(root)?;
    let query = query.unwrap_or_default().to_ascii_lowercase();
    let mut candidates: Vec<_> = snapshot
        .candidates
        .into_iter()
        .filter(|c| query.is_empty() || c.id.to_ascii_lowercase().contains(&query))
        .filter(|c| filters.uncensored == c.uncensored_self_reported)
        .filter(|c| {
            filters
                .task
                .as_deref()
                // The profiles of `auto:` are uses of text generation, not Hub labels.
                .map(|task| crate::task_mode(task).map_or(task, |_| "text-generation"))
                .is_none_or(|task| c.task.as_deref() == Some(task))
        })
        .map(|metadata| SearchCandidate {
            metadata,
            known_fit: None,
            speed_tokens_per_second: None,
            runnable: false,
        })
        .collect();
    if filters.latest {
        // "Last modified" is never claimed to be the original release date.
        candidates.sort_by(|a, b| {
            b.metadata
                .last_modified
                .cmp(&a.metadata.last_modified)
                .then_with(|| a.metadata.id.cmp(&b.metadata.id))
        });
    }
    Ok(CachedSearch {
        source: "huggingface-hub-cached-unverified",
        fetched_at_unix: snapshot.fetched_at_unix,
        candidates,
    })
}

impl CachedSearch {
    pub(crate) fn human(&self) -> String {
        let mut text = String::from(
            "Cached Hugging Face metadata only (not runnable; experimental fit and speed are unknown):",
        );
        for c in &self.candidates {
            let c = &c.metadata;
            text.push_str(&format!(
                "\n{} — last modified: {}; task: {}; license tag: {}{}",
                c.id,
                c.last_modified.as_deref().unwrap_or("Unknown"),
                c.task.as_deref().unwrap_or("Unknown"),
                if c.licenses_reported.is_empty() {
                    "Unknown".to_owned()
                } else {
                    c.licenses_reported.join(", ")
                },
                if c.uncensored_self_reported {
                    "; uncensored (publisher tag)"
                } else {
                    ""
                }
            ));
            for file in &c.files {
                text.push_str(&format!("\n  {}: {} reported bytes", file.path, file.size));
            }
        }
        if self.candidates.is_empty() {
            text.push_str(" No matching entries.");
        }
        text
    }
}

pub(crate) async fn run(
    root: &Path,
    options: DiscoverArgs,
    offline: bool,
    machine: bool,
) -> Result<()> {
    ensure!(
        !(offline && options.refresh),
        "--offline cannot be used with --refresh."
    );
    if let Some(query) = options.query.as_deref() {
        ensure!(
            query.len() <= 120 && !query.chars().any(char::is_control),
            "Invalid search query."
        );
    }
    if let Some(task) = options.task.as_deref() {
        ensure!(ascii_label(task), "Invalid Hub task label.");
    }
    let snapshot = if options.refresh {
        let result = tokio::time::timeout(Duration::from_secs(25), refresh(&options))
            .await
            .context("Hub metadata refresh timed out; the previous snapshot was not changed")??;
        cache::make_dir(root, true)?;
        cache::atomic_write(&root.join(CACHE), &serde_json::to_vec(&result)?)?;
        result
    } else {
        read_snapshot(root)?
    };
    let query = options
        .query
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let report = DiscoveryReport {
        source: "huggingface-hub",
        status: "discovered-unverified",
        from_cache: !options.refresh,
        fetched_at_unix: snapshot.fetched_at_unix,
        candidates: snapshot
            .candidates
            .iter()
            .filter(|c| {
                options.refresh || query.is_empty() || c.id.to_ascii_lowercase().contains(&query)
            })
            .filter(|c| options.uncensored == c.uncensored_self_reported)
            .filter(|c| {
                options
                    .task
                    .as_deref()
                    .is_none_or(|task| c.task.as_deref() == Some(task))
            })
            .collect(),
    };
    if machine {
        crate::output(&serde_json::to_string_pretty(&report)?)?;
    } else {
        crate::output(&format!(
            "Hugging Face candidates ({}; unverified, not installed or runnable; snapshot Unix time {})",
            if report.from_cache {
                "cached"
            } else {
                "refreshed"
            },
            report.fetched_at_unix
        ))?;
        for c in &report.candidates {
            crate::output(&format!(
                "{} @ {}  task={}  license={}{}",
                c.id,
                c.revision,
                c.task.as_deref().unwrap_or("unknown"),
                if c.licenses_reported.is_empty() {
                    "unknown".to_owned()
                } else {
                    c.licenses_reported.join(",")
                },
                if c.uncensored_self_reported {
                    "  uncensored (publisher tag)"
                } else {
                    ""
                }
            ))?;
            for f in &c.files {
                crate::output(&format!(
                    "  {}  {} bytes  SHA-256 reported: {}",
                    f.path,
                    f.size,
                    f.reported_sha256.as_deref().unwrap_or("unknown")
                ))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_explicit_tags_count_and_revision_is_immutable() {
        let fixture = |id, sha, tags, gated| {
            serde_json::from_value::<HubModel>(json!({
                "id": id, "sha": sha, "tags": tags, "gated": gated,
                "lastModified": "2026-12-17T00:53:20.000Z", "pipeline_tag": "text-generation"
            }))
            .unwrap()
        };
        let sha = "b2c2d7b6a2f1a6532d7001712673911688abd717";
        assert!(
            !fixture(
                "example/uncensored-gguf",
                sha,
                vec!["gguf", "license:mit"],
                json!(false)
            )
            .candidate()
            .unwrap()
            .uncensored_self_reported
        );
        assert!(
            fixture("example/model", sha, vec!["uncensored"], json!(false))
                .candidate()
                .unwrap()
                .uncensored_self_reported
        );
        assert!(
            fixture("example/model", "main", vec![], json!(false))
                .candidate()
                .is_none()
        );
        assert!(
            fixture("example/model", sha, vec![], json!("manual"))
                .candidate()
                .is_none()
        );
    }

    #[test]
    fn parses_the_hub_task_field_with_public_api_spelling() {
        let meta: HubModel = serde_json::from_value(json!({
            "id":"Qwen/Qwen3-0.6B-GGUF",
            "sha":"a".repeat(40),
            "pipeline_tag":"text-generation",
            "lastModified":"2026-12-17T00:53:20.000Z",
            "gated":false
        }))
        .unwrap();
        assert_eq!(
            meta.candidate().unwrap().task.as_deref(),
            Some("text-generation")
        );
    }

    #[test]
    fn lfs_keeps_publisher_digest_and_real_weight_size_not_pointer_size() {
        let entry: HubTreeEntry = serde_json::from_value(json!({
            "type": "file", "path": "weights/model-Q4_K_M.gguf", "size": 135,
            "lfs": {"oid": "ab".repeat(32), "size": 2_497_280_256u64}
        }))
        .unwrap();
        let file = entry.file().unwrap();
        assert_eq!(file.size, 2_497_280_256);
        assert_eq!(file.reported_sha256.unwrap(), "ab".repeat(32));
        for name in [
            "../unsafe.gguf",
            "weights//bad.gguf",
            "weights/evil.exe",
            "\x1b[0m.gguf",
        ] {
            assert!(!gguf_path(name));
        }
    }

    #[test]
    fn cached_candidates_are_never_runnable_and_uncensored_is_opt_in() {
        let root = cache::test_dir();
        let mk_candidate = |name: &str, uncensored, last_modified: &str| Candidate {
            id: format!("owner/{name}"),
            revision: "a".repeat(40),
            last_modified: Some(last_modified.into()),
            task: Some("text-generation".into()),
            licenses_reported: vec!["mit".into()],
            uncensored_self_reported: uncensored,
            files: vec![CandidateFile {
                path: "model.gguf".into(),
                size: 1024,
                reported_sha256: Some("a".repeat(64)),
            }],
        };
        let fixture = Snapshot {
            fetched_at_unix: 42,
            candidates: vec![
                mk_candidate("old", false, "2026-12-01T00:00:00Z"),
                mk_candidate("new", false, "2026-12-17T00:00:00Z"),
                mk_candidate("restricted", true, "2026-12-17T00:00:00Z"),
            ],
        };
        cache::atomic_write(&root.0.join(CACHE), &serde_json::to_vec(&fixture).unwrap()).unwrap();
        let latest = crate::LocalSearchFilters {
            latest: true,
            ..Default::default()
        };
        let report = cached_search(&root.0, None, &latest).unwrap();
        assert_eq!(report.candidates.len(), 2);
        assert_eq!(report.candidates[0].metadata.id, "owner/new");
        assert!(!report.candidates[0].runnable);
        assert_eq!(report.candidates[0].known_fit, None);
        assert_eq!(report.candidates[0].speed_tokens_per_second, None);
        let uncensored = crate::LocalSearchFilters {
            uncensored: true,
            ..Default::default()
        };
        let report = cached_search(&root.0, None, &uncensored).unwrap();
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].metadata.id, "owner/restricted");
    }

    #[tokio::test]
    async fn offline_refresh_neither_creates_a_cache_nor_sends_a_request() {
        let root = std::env::temp_dir().join(format!("mistlm-discovery-{}", cache::random_id()));
        let options = DiscoverArgs {
            query: None,
            refresh: true,
            uncensored: false,
            task: None,
        };
        assert!(
            run(&root, options, true, true)
                .await
                .unwrap_err()
                .to_string()
                .contains("--offline")
        );
        assert!(!root.exists());
        assert!(
            read_snapshot(&root)
                .err()
                .unwrap()
                .to_string()
                .contains("No Hub discovery snapshot")
        );
    }
}
