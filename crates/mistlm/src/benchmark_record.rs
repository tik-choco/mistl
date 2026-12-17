//! Local, opt-in CPU evidence. No imported reports or network input.
use crate::{Cache, Model, estimate::Measured};
use anyhow::Result;

pub(crate) const PROFILE: &str = "mistlm-cpu-serial-warm-v1";
pub(crate) const WARM_SAMPLES: usize = 5;

pub(crate) struct Evidence {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    inner: linux::Evidence,
}

impl Evidence {
    pub(crate) fn observe(cache: &Cache, model: &Model, ctx: u32, threads: u32) -> Result<Self> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        return Ok(Self {
            inner: linux::Evidence::observe(cache, model, ctx, threads)?,
        });
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = (cache, model, ctx, threads);
            anyhow::bail!("Recording comparable local CPU speed is available only on Linux x86_64.")
        }
    }

    pub(crate) fn store(
        &self,
        after: &Self,
        cache: &Cache,
        decode_rate: f64,
        load: Option<f64>,
    ) -> Result<()> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        return self.inner.store(&after.inner, cache, decode_rate, load);
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = (after, cache, decode_rate, load);
            anyhow::bail!("Recording local CPU speed is not available on this platform.")
        }
    }
}

/// The 1-minute load average, to tell a quiet machine from a busy one.
pub(crate) fn load_average() -> Option<f64> {
    let text = std::fs::read_to_string("/proc/loadavg").ok()?;
    text.split_whitespace().next()?.parse().ok()
}

pub(crate) fn measured(cache: &Cache, model: &Model, ctx: u32, threads: u32) -> Option<Measured> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return linux::read(cache, model, ctx, threads).ok();
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    {
        let _ = (cache, model, ctx, threads);
        None
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux {
    use super::{PROFILE, WARM_SAMPLES};
    use crate::{Cache, Model, cache, engine, estimate::Measured, gpu::Backend};
    use anyhow::{Context, Result, ensure};
    use serde::{Deserialize, Serialize};
    use sha2::{Digest, Sha256};
    use std::{
        collections::BTreeSet,
        fs::{self, Metadata, OpenOptions},
        io::Read,
        os::unix::fs::MetadataExt,
        path::{Path, PathBuf},
    };

    /// Model contents are fully hashed by the benchmark. On search, inode,
    /// ctime and mtime prove it still sees the same unchanged cache file without
    /// reading a multi-GB GGUF for every search. Copying/replacing it invalidates
    /// the record, even if the replacement preserves mtime.
    #[derive(Serialize, Deserialize, PartialEq, Eq)]
    struct FileStamp {
        dev: u64,
        inode: u64,
        size: u64,
        ctime: (i64, i64),
        mtime: (i64, i64),
    }
    impl From<Metadata> for FileStamp {
        fn from(m: Metadata) -> Self {
            Self {
                dev: m.dev(),
                inode: m.ino(),
                size: m.len(),
                ctime: (m.ctime(), m.ctime_nsec()),
                mtime: (m.mtime(), m.mtime_nsec()),
            }
        }
    }

    #[derive(Serialize, Deserialize, PartialEq, Eq)]
    pub(super) struct Evidence {
        host_key: String,
        model_sha256: String,
        model_file: FileStamp,
        engine_tree_sha256: String,
        engine: String,
        backend: String,
        context: u32,
        threads: u32,
        profile: String,
        warm_samples: usize,
    }

    #[derive(Serialize, Deserialize)]
    struct Record {
        evidence: Evidence,
        decode_rate: f64,
        /// Missing in records of older versions.
        #[serde(default)]
        load: Option<f64>,
    }

    fn directory(path: &Path) -> Result<Metadata> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_dir(),
            "Benchmark cache path is not a real directory."
        );
        Ok(meta)
    }

    fn private(meta: &Metadata) -> bool {
        // geteuid has no preconditions and returns only the process user ID.
        meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0
    }

    /// What the cgroup lets this process use of the CPU. Not the path: every
    /// terminal tab and the Dashboard's daemon have their own cgroup, with the
    /// same speed unless a quota differs. With cgroup v1 the path stands in.
    fn cpu_quota(cgroup: &str, mount: &Path) -> String {
        let Some(path) = cgroup
            .trim()
            .strip_prefix("0::/")
            .filter(|path| !path.contains('\n') && !path.split('/').any(|part| part == ".."))
        else {
            return cgroup.trim().to_owned();
        };
        let dir = mount.join(path);
        if !dir.is_dir() {
            return cgroup.trim().to_owned();
        }
        let share = dir
            .ancestors()
            .take_while(|dir| dir.starts_with(mount))
            .filter_map(|dir| {
                let text = fs::read_to_string(dir.join("cpu.max")).ok()?;
                let (quota, period) = text.trim().split_once(' ')?;
                Some(quota.parse::<f64>().ok()? / period.parse::<f64>().ok()?)
            })
            .min_by(f64::total_cmp);
        share.map_or_else(|| "no quota".into(), |cpus| format!("{cpus:.3} CPUs"))
    }

    fn host_key(root: &Metadata, run: &Metadata) -> Result<String> {
        let machine = fs::read_to_string("/etc/machine-id")?;
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        let status = fs::read_to_string("/proc/self/status")?;
        let cpu = fs::read_to_string("/proc/cpuinfo")?;
        let cgroup = fs::read_to_string("/proc/self/cgroup")?;
        let affinity = status
            .lines()
            .find(|s| s.starts_with("Cpus_allowed_list:"))
            .context("CPU affinity is unavailable.")?;
        let cpu_placement = status
            .lines()
            .find(|s| s.starts_with("Mems_allowed_list:"))
            .context("NUMA placement is unavailable.")?;
        let hardware = cpu
            .lines()
            .filter_map(|s| {
                let (key, value) = s.split_once(':')?;
                matches!(
                    key.trim(),
                    "vendor_id"
                        | "model name"
                        | "cpu family"
                        | "model"
                        | "flags"
                        | "microcode"
                        | "stepping"
                )
                .then(|| (key.trim(), value.trim()))
            })
            .collect::<BTreeSet<_>>();
        ensure!(
            !machine.trim().is_empty()
                && !boot.trim().is_empty()
                && !hardware.is_empty()
                && !cgroup.trim().is_empty(),
            "Local CPU identity is unavailable."
        );
        // Boot ID is deliberately included: no stale claims after a reboot,
        // OS upgrade or moved cache. Only the digest stays in the private cache.
        Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(
            "mistlm-local-cpu-v2",
            machine.trim(),
            boot.trim(),
            affinity,
            cpu_placement,
            cpu_quota(&cgroup, Path::new("/sys/fs/cgroup")),
            hardware,
            (root.dev(), root.ino()),
            (run.dev(), run.ino()),
            std::thread::available_parallelism()?.get(),
        ))?)))
    }

    fn path(cache: &Cache, model: &str, ctx: u32, threads: u32) -> PathBuf {
        cache
            .run
            .join(format!("cpu-speed-v1-{model}-{ctx}-{threads}.json"))
    }

    impl Evidence {
        pub(super) fn observe(
            cache: &Cache,
            model: &Model,
            ctx: u32,
            threads: u32,
        ) -> Result<Self> {
            let root = directory(&cache.root)?;
            let run = directory(&cache.run)?;
            ensure!(
                private(&run),
                "Benchmark records need a private cache run directory."
            );
            directory(&cache.models)?;
            directory(&model.dir(cache))?;
            let model_file =
                cache::regular(&model.path(cache))?.context("Model is no longer cached.")?;
            ensure!(model_file.len() == model.size, "Cached model size changed.");
            let pin = engine::pin(Backend::Cpu)?;
            directory(&cache.engines)?;
            pin.verify(cache)?;
            Ok(Self {
                host_key: host_key(&root, &run)?,
                model_sha256: model.sha256.into(),
                model_file: model_file.into(),
                engine_tree_sha256: pin.tree_sha256.into(),
                engine: engine::BUILD.into(),
                backend: "cpu".into(),
                context: ctx,
                threads,
                profile: PROFILE.into(),
                warm_samples: WARM_SAMPLES,
            })
        }

        pub(super) fn store(
            &self,
            after: &Self,
            cache: &Cache,
            decode_rate: f64,
            load: Option<f64>,
        ) -> Result<()> {
            ensure!(
                self == after,
                "Local CPU benchmark identity changed during measurement."
            );
            ensure!(
                decode_rate.is_finite() && decode_rate > 0.0,
                "Invalid measured rate."
            );
            #[derive(Serialize)]
            struct RecordRef<'a> {
                evidence: &'a Evidence,
                decode_rate: f64,
                load: Option<f64>,
            }
            cache::atomic_write(
                &path(cache, &self.model_sha256, self.context, self.threads),
                &serde_json::to_vec(&RecordRef {
                    evidence: self,
                    decode_rate,
                    load,
                })?,
            )
        }
    }

    pub(super) fn read(cache: &Cache, model: &Model, ctx: u32, threads: u32) -> Result<Measured> {
        let run = directory(&cache.run)?;
        ensure!(
            private(&run),
            "Benchmark records need a private cache run directory."
        );
        let file = cache::open_file(
            &path(cache, model.sha256, ctx, threads),
            OpenOptions::new().read(true),
        )?;
        let meta = file.metadata()?;
        ensure!(
            private(&meta) && meta.nlink() == 1 && meta.len() <= 4096,
            "Benchmark record is not private or is malformed."
        );
        let mut bytes = Vec::new();
        file.take(4097).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 4096, "Benchmark record is malformed.");
        let record: Record = serde_json::from_slice(&bytes)?;
        ensure!(
            record.evidence == Evidence::observe(cache, model, ctx, threads)?
                && record.decode_rate.is_finite()
                && record.decode_rate > 0.0,
            "Benchmark evidence no longer matches."
        );
        Ok(Measured {
            rate: record.decode_rate,
            load: record.load,
            at: meta
                .modified()
                .ok()
                .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|at| at.as_secs()),
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn evidence() -> Evidence {
            Evidence {
                host_key: "local-identity".into(),
                model_sha256: "model".into(),
                model_file: FileStamp {
                    dev: 1,
                    inode: 2,
                    size: 3,
                    ctime: (4, 5),
                    mtime: (6, 7),
                },
                engine_tree_sha256: "engine".into(),
                engine: "version".into(),
                backend: "cpu".into(),
                context: 4096,
                threads: 2,
                profile: PROFILE.into(),
                warm_samples: WARM_SAMPLES,
            }
        }

        #[test]
        fn another_cgroup_matches_unless_its_cpu_quota_differs() {
            let root = cache::test_dir();
            for (dir, max) in [
                ("tab-1", "max 100000"),
                ("daemon", "max 100000"),
                ("half", "50000 100000"),
                ("half/inner", "max 100000"),
            ] {
                fs::create_dir_all(root.0.join(dir)).unwrap();
                fs::write(root.0.join(dir).join("cpu.max"), max).unwrap();
            }
            let quota = |path: &str| cpu_quota(&format!("0::/{path}\n"), &root.0);
            assert_eq!(quota("tab-1"), quota("daemon"));
            assert_ne!(quota("tab-1"), quota("half"));
            assert_eq!(quota("half"), quota("half/inner"));
            // Without readable limits only the same path matches.
            assert_eq!(quota("gone"), "0::/gone");
            assert_eq!(cpu_quota("4:cpu:/a\n0::/b\n", &root.0), "4:cpu:/a\n0::/b");
        }

        #[test]
        fn field_changes_cannot_match_recorded_evidence() {
            let old = evidence();
            let mismatches: Vec<Evidence> = vec![
                Evidence {
                    host_key: "copied".into(),
                    ..evidence()
                },
                Evidence {
                    model_sha256: "other".into(),
                    ..evidence()
                },
                Evidence {
                    model_file: FileStamp {
                        ctime: (9, 9),
                        ..evidence().model_file
                    },
                    ..evidence()
                },
                Evidence {
                    engine_tree_sha256: "upgraded".into(),
                    ..evidence()
                },
                Evidence {
                    backend: "vulkan".into(),
                    ..evidence()
                },
                Evidence {
                    context: 8192,
                    ..evidence()
                },
                Evidence {
                    threads: 3,
                    ..evidence()
                },
                Evidence {
                    profile: "new".into(),
                    ..evidence()
                },
                Evidence {
                    warm_samples: 1,
                    ..evidence()
                },
            ];
            assert!(old == evidence());
            assert!(mismatches.iter().all(|other| old != *other));
        }
    }
}
