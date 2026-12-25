//! Read-only inventory and protection report. Never creates a cache or
//! promises that a model unused by the local CLI is unused by applications.

use crate::{
    cache::{self, Cache},
    catalog::{self, MODELS, State},
    session,
};
use anyhow::{Result, ensure};
use serde::Serialize;
use std::{collections::BTreeSet, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Protection {
    CatalogDefault,
    RequestedKeep,
    ActiveSession,
    SessionInventoryUnknown,
    ApplicationUseUnknown,
    LocalCacheIdentityUnknown,
}

#[derive(Serialize)]
pub(crate) struct ModelReport {
    pub model: String,
    /// `gguf` or `mlx`; a model can be cached in both.
    pub format: &'static str,
    pub bytes: Option<u64>,
    pub state: &'static str,
    pub protection: Vec<Protection>,
}

#[derive(Serialize)]
pub(crate) struct Report {
    pub dry_run: bool,
    pub scope: &'static str,
    pub application_references_verified: bool,
    pub cached_models: Vec<ModelReport>,
    pub requested_keep: BTreeSet<String>,
    pub removal_candidates: Vec<String>,
    pub bytes_reclaimable: u64,
}

fn real_dir(path: &Path) -> Result<bool> {
    let Some(info) = cache::metadata(path)? else {
        return Ok(false);
    };
    ensure!(
        info.is_dir() && !cache::is_link(&info),
        "{} must be a real directory.",
        path.display()
    );
    Ok(true)
}

fn inspect_cache(root: &Path) -> Result<Option<Cache>> {
    if !real_dir(root)? {
        return Ok(None);
    }
    let models = root.join("models");
    let run = root.join("run");
    real_dir(&models)?;
    real_dir(&run)?;
    Ok(Some(Cache {
        root: root.to_owned(),
        models,
        run,
        logs: root.join("logs"),
        downloads: root.join("downloads"),
        engines: root.join("engines"),
    }))
}

pub(crate) fn preview(root: &Path, keep: &[String]) -> Result<Report> {
    let requested_keep = keep
        .iter()
        .map(|name| catalog::resolve(name).map(|model| model.alias()))
        .collect::<Result<BTreeSet<_>>>()?;
    let cache = inspect_cache(root)?;
    let mut report = Report {
        dry_run: true,
        scope: "pinned_catalog_only",
        application_references_verified: false,
        cached_models: Vec::new(),
        requested_keep,
        removal_candidates: Vec::new(),
        bytes_reclaimable: 0,
    };
    let Some(cache) = cache else {
        return Ok(report);
    };
    // An old engine may be used by an application without a session in
    // this particular cache. Never infer safety from an idle snapshot.
    let sessions = session::inspect_models(&cache).ok();
    let default = catalog::resolve("qwen3")?.alias();
    for model in MODELS {
        let mut found = Vec::new();
        match model.state(&cache) {
            Ok(State::Missing) => {}
            Ok(state) => found.push(match cache::regular(&model.path(&cache)) {
                Ok(Some(info)) => ("gguf", label(state), Some(info.len())),
                _ => ("gguf", "unknown", None),
            }),
            Err(_) => found.push(("gguf", "unknown", None)),
        }
        if let Some(weights) = model.mlx {
            match weights.state(&cache) {
                Ok(State::Missing) => {}
                // Without a check the files may be incomplete.
                Ok(state) => found.push((
                    "mlx",
                    label(state),
                    (state == State::Verified).then(|| weights.size()),
                )),
                Err(_) => found.push(("mlx", "unknown", None)),
            }
        }
        for (format, state, bytes) in found {
            let model = model.alias();
            let mut protection = vec![Protection::ApplicationUseUnknown];
            if default == model {
                protection.push(Protection::CatalogDefault);
            }
            if report.requested_keep.contains(&model) {
                protection.push(Protection::RequestedKeep);
            }
            if let Some(sessions) = &sessions {
                if sessions.contains(&model) {
                    protection.push(Protection::ActiveSession);
                }
            } else {
                protection.push(Protection::SessionInventoryUnknown);
            }
            if state != "verified" {
                protection.push(Protection::LocalCacheIdentityUnknown);
            }
            report.cached_models.push(ModelReport {
                model,
                format,
                bytes,
                state,
                protection,
            });
        }
    }
    Ok(report)
}

fn label(state: State) -> &'static str {
    if state == State::Verified {
        "verified"
    } else {
        "unverified"
    }
}

impl Protection {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::CatalogDefault => "catalog default",
            Self::RequestedKeep => "requested keep (preview only)",
            Self::ActiveSession => "active local session",
            Self::SessionInventoryUnknown => "local session inventory unknown",
            Self::ApplicationUseUnknown => "application references not verified",
            Self::LocalCacheIdentityUnknown => "cached file identity not verified",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_cache_is_not_created_and_keep_is_normalized() {
        let root = cache::test_dir();
        let missing = root.0.join("not-created");
        let result = preview(&missing, &["qwen3".into(), "qwen3:0.6b".into()]).unwrap();
        assert!(!missing.exists());
        assert_eq!(result.requested_keep, BTreeSet::from(["qwen3:0.6b".into()]));
        assert!(result.cached_models.is_empty() && result.removal_candidates.is_empty());
        assert_eq!(result.bytes_reclaimable, 0);
    }

    #[test]
    fn local_models_are_protected_and_snapshot_never_cleans_stale_sessions() {
        let root = cache::test_dir();
        let cache = Cache::open(&root.0).unwrap();
        let model = catalog::resolve("qwen3").unwrap();
        std::fs::create_dir(model.dir(&cache)).unwrap();
        std::fs::write(model.path(&cache), b"fixture").unwrap();
        let stale = cache.run.join("00000000000000000000000000000000.json");
        std::fs::write(&stale, b"stale").unwrap();
        let active_model = model.alias();
        let mut owner = session::Owner::new(
            &cache,
            cache::random_id(),
            active_model,
            session::Kind::Chat,
        )
        .unwrap();
        // A session can have its lock before its record is written.
        let result = preview(&root.0, &["qwen3".into()]).unwrap();
        let row = &result.cached_models[0];
        assert_eq!(row.bytes, Some(7));
        assert_eq!(row.state, "unverified");
        for reason in [
            Protection::CatalogDefault,
            Protection::RequestedKeep,
            Protection::SessionInventoryUnknown,
            Protection::LocalCacheIdentityUnknown,
            Protection::ApplicationUseUnknown,
        ] {
            assert!(row.protection.contains(&reason), "{reason:?}");
        }
        assert!(result.removal_candidates.is_empty() && stale.exists());
        assert_eq!(std::fs::read(model.path(&cache)).unwrap(), b"fixture");
        owner
            .publish(&crate::Endpoint {
                base_url: "http://127.0.0.1:31001/v1".into(),
                api_key: owner.record.api_key.clone(),
                model: owner.record.model.clone(),
            })
            .unwrap();
        let active = preview(&root.0, &[]).unwrap();
        assert!(
            active.cached_models[0]
                .protection
                .contains(&Protection::ActiveSession)
        );
        assert!(
            !active.cached_models[0]
                .protection
                .contains(&Protection::SessionInventoryUnknown)
        );
        assert!(active.removal_candidates.is_empty() && stale.exists());
        drop(owner);
    }

    #[test]
    fn cli_preview_rejects_apply_and_writes_no_files() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            lm: crate::LmArgs,
        }
        struct NoHostCalls;
        impl crate::Host for NoHostCalls {
            fn relaunch(&self) -> Result<std::process::Command> {
                unreachable!("preview must not launch a process")
            }
            fn register(&self, _: &crate::Endpoint) -> Result<()> {
                unreachable!("preview must not register a model")
            }
            fn unregister(&self) -> Result<()> {
                unreachable!("preview must not unregister a model")
            }
        }
        let root = cache::test_dir();
        let dir = root.0.join("empty");
        let args = Cli::try_parse_from([
            "mistl-lm",
            "--cache-dir",
            dir.to_str().unwrap(),
            "--json",
            "optimize",
            "--dry-run",
            "--keep",
            "qwen3",
        ])
        .unwrap();
        crate::run(args.lm, &NoHostCalls).unwrap();
        assert!(!dir.exists());
        assert!(Cli::try_parse_from(["mistl-lm", "optimize", "--apply"]).is_err());
    }

    #[test]
    fn unknown_keep_is_not_silently_ignored() {
        let root = cache::test_dir();
        assert!(preview(&root.0, &["mistlm-not-a-model".into()]).is_err());
    }
}
