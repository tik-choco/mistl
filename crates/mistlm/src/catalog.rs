use crate::{
    cache::{self, Cache},
    download::{Artifact, Downloader},
    mlx::{WeightFile, Weights},
    ollama,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, Metadata},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Serialize)]
pub(crate) struct Model {
    pub name: &'static str,
    pub tag: &'static str,
    pub repo: &'static str,
    pub revision: &'static str,
    pub file: &'static str,
    pub size: u64,
    pub sha256: &'static str,
    pub license: &'static str,
    pub publisher: &'static str,
    pub note: &'static str,
    /// Day the publisher created the Hugging Face repository (`createdAt` of
    /// its API), as YYYY-MM-DD. Not the day of the pin.
    pub published: &'static str,
    /// A file that belongs to another application (Ollama). It is read in
    /// place and never downloaded, repaired or removed.
    #[serde(skip)]
    pub local: Option<&'static Path>,
    /// The publisher's own conversion for `--device mlx`.
    pub mlx: Option<Weights>,
}

/// The same file in all three repositories.
const TOKENIZER: WeightFile = WeightFile {
    name: "tokenizer.json",
    size: 11422654,
    sha256: "aeb13307a71acd8fe81861d94ad54ab689df773318809eed3cbe794b4492dae4",
};

pub(crate) const MODELS: &[Model] = &[
    Model {
        name: "qwen3",
        tag: "0.6b",
        repo: "Qwen/Qwen3-0.6B-GGUF",
        revision: "23749fefcc72300e3a2ad315e1317431b06b590a",
        file: "Qwen3-0.6B-Q8_0.gguf",
        size: 639446688,
        sha256: "9465e63a22add5354d9bb4b99e90117043c7124007664907259bd16d043bb031",
        license: "Apache-2.0",
        publisher: "Qwen",
        note: "The smallest download of these. Answer quality is not evaluated; check facts.",
        published: "2025-05-05",
        local: None,
        mlx: Some(Weights {
            repo: "Qwen/Qwen3-0.6B-MLX-8bit",
            revision: "e53d3ae02ebc79eac17f1fa9e23a2b65ce227893",
            quantization: "MLX 8-bit",
            dir: "qwen3-0.6b-mlx",
            files: &[
                TOKENIZER,
                WeightFile {
                    name: "config.json",
                    size: 939,
                    sha256: "38389b41020f14d1da77914bbcf2c6f7db3f3c238f4d9d648e883aa588ec39e8",
                },
                WeightFile {
                    name: "tokenizer_config.json",
                    size: 9690,
                    sha256: "f45a828b27bfe1ae2080246d6de51c29370a0978f15b3299123830d5ba9e08a1",
                },
                WeightFile {
                    name: "model.safetensors",
                    size: 614818196,
                    sha256: "2cbc483f9ec09c0353a1f0ca203d74301289d92448a705e1f316cb8eb932c263",
                },
            ],
        }),
    },
    Model {
        name: "qwen3",
        tag: "1.7b",
        repo: "Qwen/Qwen3-1.7B-GGUF",
        revision: "90862c4b9d2787eaed51d12237eafdfe7c5f6077",
        file: "Qwen3-1.7B-Q8_0.gguf",
        size: 1834426016,
        sha256: "061b54daade076b5d3362dac252678d17da8c68f07560be70818cace6590cb1a",
        license: "Apache-2.0",
        publisher: "Qwen",
        note: "Between 0.6b and 4b in size. Answer quality is not evaluated; check facts.",
        published: "2025-05-05",
        local: None,
        mlx: Some(Weights {
            repo: "Qwen/Qwen3-1.7B-MLX-8bit",
            revision: "95400cbada1bef81d2c4fb6f9d2b10aa27f1f1a0",
            quantization: "MLX 8-bit",
            dir: "qwen3-1.7b-mlx",
            files: &[
                TOKENIZER,
                WeightFile {
                    name: "config.json",
                    size: 939,
                    sha256: "387d47c904acbcdb2d124f25db20aa3ce65e96b40766039245a7db09ccda2a05",
                },
                WeightFile {
                    name: "tokenizer_config.json",
                    size: 9690,
                    sha256: "f45a828b27bfe1ae2080246d6de51c29370a0978f15b3299123830d5ba9e08a1",
                },
                WeightFile {
                    name: "model.safetensors",
                    size: 1774542441,
                    sha256: "f92dae910b67e4fe47bd9af5cfbab46682baac1aca45e0669ebe8150b4885f7e",
                },
            ],
        }),
    },
    Model {
        name: "qwen3",
        tag: "4b",
        repo: "Qwen/Qwen3-4B-GGUF",
        revision: "bc640142c66e1fdd12af0bd68f40445458f3869b",
        file: "Qwen3-4B-Q4_K_M.gguf",
        size: 2497280256,
        sha256: "7485fe6f11af29433bc51cab58009521f205840f5b4ae3a32fa7f92e8534fdf5",
        license: "Apache-2.0",
        publisher: "Qwen",
        note: "The largest of these. Needs about 5.5 GB of RAM. Answer quality is not evaluated; check facts.",
        published: "2025-05-05",
        local: None,
        mlx: Some(Weights {
            repo: "Qwen/Qwen3-4B-MLX-4bit",
            revision: "52a5ab34fa604bc8af6d3ce0cac0cab10b7eb495",
            quantization: "MLX 4-bit",
            dir: "qwen3-4b-mlx",
            files: &[
                TOKENIZER,
                WeightFile {
                    name: "config.json",
                    size: 988,
                    sha256: "76eae114d67a444c7296be7a6bc0409ecc15c340e113f1bac7572cb7d0928b6f",
                },
                WeightFile {
                    name: "tokenizer_config.json",
                    size: 9732,
                    sha256: "d5d09f07b48c3086c508b30d1c9114bd1189145b74e982a265350c923acd8101",
                },
                WeightFile {
                    name: "model.safetensors",
                    size: 2137326367,
                    sha256: "e56a94b846a2dce7d1cc154ce58b9cfc4b8d99e8ffb74bfe256a265f4cbc7fb9",
                },
            ],
        }),
    },
];

pub(crate) fn resolve(query: &str) -> Result<&'static Model> {
    if query == "qwen3" {
        return Ok(&MODELS[0]);
    }
    MODELS
        .iter()
        .find(|model| model.alias() == query)
        .with_context(|| {
            let names = MODELS
                .iter()
                .map(Model::alias)
                .collect::<Vec<_>>()
                .join(", ");
            format!("Unknown model {query:?}. Choose one of {names}.")
        })
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Missing,
    Unverified,
    Verified,
}

impl std::fmt::Display for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Missing => "not installed",
            Self::Unverified => "unverified",
            Self::Verified => "verified",
        })
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Stamp {
    sha256: String,
    size: u64,
    mtime: i128,
}

impl Stamp {
    pub fn new(sha256: &str, info: &Metadata) -> Result<Self> {
        Ok(Self {
            sha256: sha256.into(),
            size: info.len(),
            mtime: info
                .modified()?
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos() as i128)
                .unwrap_or_else(|error| -(error.duration().as_nanos() as i128)),
        })
    }
}

/// How long after its publication a model counts as new.
const NEW_DAYS: i64 = 90;

/// Days since 1970-01-01 of a YYYY-MM-DD date.
fn days(date: &str) -> Option<i64> {
    let mut parts = date.splitn(3, '-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (parts.next()??, parts.next()??, parts.next()??);
    // Years start in March, so that a leap day is the last one.
    let (year, month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    Some(365 * year + year / 4 - year / 100 + year / 400 + (153 * month + 2) / 5 + day - 719_469)
}

impl Model {
    /// Published recently; `None` if the clock is before the publication.
    pub fn is_new(&self, now: u64) -> Option<bool> {
        let age = (now / 86_400) as i64 - days(self.published)?;
        (age >= 0).then_some(age <= NEW_DAYS)
    }

    pub fn alias(&self) -> String {
        format!("{}:{}", self.name, self.tag)
    }

    /// Holds the stamp, and the model unless it is `local`.
    pub fn dir(&self, cache: &Cache) -> PathBuf {
        if self.local.is_some() {
            return ollama::stamp_dir(&cache.models, self.sha256);
        }
        cache.models.join(format!("{}-{}", self.name, self.tag))
    }

    pub fn path(&self, cache: &Cache) -> PathBuf {
        match self.local {
            Some(path) => path.to_owned(),
            None => self.dir(cache).join(self.file),
        }
    }

    fn stamp(&self, info: &Metadata) -> Result<Stamp> {
        Stamp::new(self.sha256, info)
    }

    fn info(&self, cache: &Cache) -> Result<Option<Metadata>> {
        if let Some(path) = self.local {
            return cache::regular(path);
        }
        let dir = self.dir(cache);
        match cache::metadata(&dir)? {
            None => Ok(None),
            Some(info) if info.is_dir() && !cache::is_link(&info) => {
                cache::regular(&self.path(cache))
            }
            Some(_) => bail!(
                "{} must be a real directory. Move it aside and retry.",
                dir.display()
            ),
        }
    }

    fn stamp_path(&self, cache: &Cache) -> PathBuf {
        self.dir(cache).join("verified.json")
    }

    pub fn state(&self, cache: &Cache) -> Result<State> {
        let Some(info) = self.info(cache)? else {
            return Ok(State::Missing);
        };
        let path = self.stamp_path(cache);
        if info.len() == self.size
            && cache::regular(&path)?.is_some_and(|meta| meta.len() <= 4096)
            && let Ok(bytes) = fs::read(path)
            && let Ok(stored) = serde_json::from_slice::<Stamp>(&bytes)
            && stored == self.stamp(&info)?
        {
            return Ok(State::Verified);
        }
        Ok(State::Unverified)
    }

    pub fn verify(&self, cache: &Cache) -> Result<bool> {
        let Some(info) = self.info(cache)? else {
            return Ok(false);
        };
        let sha256 = cache::digest(&self.path(cache))?;
        Ok(info.len() == self.size && sha256 == self.sha256)
    }

    pub fn url(&self, base: &str) -> String {
        format!(
            "{base}/{}/resolve/{}/{}",
            self.repo, self.revision, self.file
        )
    }

    pub async fn ensure(
        &self,
        cache: &Cache,
        downloads: &Downloader,
        force: bool,
    ) -> Result<PathBuf> {
        let path = self.path(cache);
        if self.local.is_some() {
            ollama::check(&self.alias(), &path, self.size)?;
        }
        if !force && self.state(cache)? == State::Verified {
            return Ok(path);
        }
        if self.local.is_some() {
            eprintln!("Checking {} ({}).", self.alias(), cache::mib(self.size));
        }
        if !self.verify(cache)? {
            let alias = self.alias();
            if let Some(path) = self.local {
                let name = alias.strip_prefix(ollama::PREFIX).unwrap_or(&alias);
                bail!(
                    "{} does not match its SHA-256. Run `ollama pull {name}` to repair it.",
                    path.display()
                );
            }
            let url = self.url(&downloads.network.model_base);
            let artifact = Artifact {
                name: &alias,
                url: &url,
                size: self.size,
                sha256: self.sha256,
            };
            if downloads.offline {
                bail!(
                    "{alias} is missing or failed verification. Run `mistl lm pull {alias}` online."
                );
            }
            cache::make_dir(&self.dir(cache), false)?;
            downloads.fetch(cache, &artifact, &path).await?;
        }
        cache::make_dir(&self.dir(cache), false)?;
        let info = self
            .info(cache)?
            .context("Model disappeared. Run mistl lm pull again.")?;
        cache::atomic_write(
            &self.stamp_path(cache),
            &serde_json::to_vec(&self.stamp(&info)?)?,
        )?;
        Ok(path)
    }

    pub fn has_cached_files(&self, cache: &Cache) -> Result<bool> {
        if self.info(cache)?.is_some() {
            return Ok(true);
        }
        let dir = self.dir(cache);
        if cache::metadata(&dir)?.is_none() {
            return Ok(false);
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.path().extension().is_some_and(|ext| ext == "gguf")
                && entry.file_type()?.is_file()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn relative_path(&self, cache: &Cache) -> PathBuf {
        self.path(cache)
            .strip_prefix(&cache.root)
            .unwrap_or(Path::new(self.file))
            .to_owned()
    }
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newness_comes_from_the_publication_date() {
        assert_eq!(days("1970-01-01"), Some(0));
        assert_eq!(days("2000-02-29"), Some(11_016));
        assert_eq!(days("2000-03-01"), Some(11_017));
        assert_eq!(days("unknown"), None);
        for model in MODELS {
            let day = days(model.published).unwrap();
            let at = |age: i64| model.is_new(((day + age) * 86_400) as u64);
            assert_eq!(at(-1), None);
            assert_eq!(at(0), Some(true));
            assert_eq!(at(NEW_DAYS), Some(true));
            assert_eq!(at(NEW_DAYS + 1), Some(false));
        }
    }

    #[test]
    fn resolves_pinned_names() {
        assert_eq!(resolve("qwen3").unwrap().alias(), "qwen3:0.6b");
        for model in MODELS {
            assert_eq!(resolve(&model.alias()).unwrap().sha256, model.sha256);
        }
        let error = resolve("../qwen3").err().unwrap().to_string();
        assert!(MODELS.iter().all(|model| error.contains(&model.alias())));
    }
}
