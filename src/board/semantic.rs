//! Embedding vectors of posts, kept on disk so each post is embedded once.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD as B64;
use serde::{Deserialize, Serialize};

pub(super) const FILE: &str = "board-embeddings.jsonl";
const BATCH: usize = 32;
/// Embedding models read a limited amount of text.
const MAX_CHARS: usize = 4000;

#[derive(Serialize, Deserialize)]
struct Line {
    model: String,
    id: String,
    /// Little-endian f32 values.
    v: String,
}

pub(super) struct Vectors {
    path: PathBuf,
    /// The model `vectors` come from; `None` until the file is read.
    model: Option<String>,
    vectors: HashMap<String, Vec<f32>>,
}

impl Vectors {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            path: dir.join(FILE),
            model: None,
            vectors: HashMap::new(),
        }
    }

    /// Read the cache for `model`. One that is damaged or from another model
    /// is only a cache: start it again.
    fn select(&mut self, model: &str) -> Result<()> {
        if self.model.as_deref() == Some(model) {
            return Ok(());
        }
        let text = std::fs::read_to_string(&self.path).unwrap_or_default();
        let parsed: Option<HashMap<_, _>> = text
            .split_inclusive('\n')
            .map(|text| {
                let line: Line = serde_json::from_str(text.strip_suffix('\n')?).ok()?;
                let bytes = B64.decode(line.v).ok()?;
                let values = bytes
                    .as_chunks()
                    .0
                    .iter()
                    .map(|bytes| f32::from_le_bytes(*bytes))
                    .collect();
                (line.model == model).then_some((line.id, values))
            })
            .collect();
        self.vectors = match parsed {
            Some(vectors) => vectors,
            None => {
                crate::statefile::write_private(&self.path, b"")?;
                HashMap::new()
            }
        };
        self.model = Some(model.into());
        Ok(())
    }

    fn store(&mut self, model: &str, id: &str, vector: Vec<f32>, out: &mut Vec<u8>) -> Result<()> {
        let bytes: Vec<u8> = vector.iter().flat_map(|v| v.to_le_bytes()).collect();
        let line = Line {
            model: model.into(),
            id: id.into(),
            v: B64.encode(bytes),
        };
        serde_json::to_writer(&mut *out, &line)?;
        out.push(b'\n');
        self.vectors.insert(id.into(), vector);
        Ok(())
    }

    fn save(&self, lines: &[u8]) -> Result<()> {
        if !self.path.exists() {
            return crate::statefile::write_private(&self.path, lines);
        }
        let mut file = std::fs::OpenOptions::new().append(true).open(&self.path)?;
        Ok(file.write_all(lines)?)
    }

    /// Ids of `texts` by similarity to `query`, best first.
    pub async fn rank<F: Future<Output = Result<Vec<Vec<f32>>>>>(
        &mut self,
        model: &str,
        query: &str,
        texts: Vec<(String, String)>,
        embed: impl Fn(Vec<String>) -> F,
    ) -> Result<Vec<(String, f32)>> {
        self.select(model)?;
        let query = embed(vec![shorten(query)])
            .await?
            .pop()
            .and_then(normalize)
            .context("the embedding model returned no vector for the search text")?;
        // A provider may start answering with another vector size.
        let fits = |vector: &Vec<f32>| vector.len() == query.len();
        let missing: Vec<&(String, String)> = texts
            .iter()
            .filter(|(id, _)| !self.vectors.get(id).is_some_and(fits))
            .collect();
        for batch in missing.chunks(BATCH) {
            let vectors = embed(batch.iter().map(|(_, text)| shorten(text)).collect()).await?;
            ensure!(
                vectors.len() == batch.len() && vectors.iter().all(fits),
                "the embedding model returned unexpected vectors"
            );
            let mut lines = Vec::new();
            for ((id, _), vector) in batch.iter().zip(vectors) {
                // An all-zero vector has no direction; keep it as it is.
                let vector = normalize(vector).unwrap_or_else(|| vec![0.0; query.len()]);
                self.store(model, id, vector, &mut lines)?;
            }
            self.save(&lines).context("saving embeddings")?;
        }
        let mut ranked: Vec<(String, f32)> = texts
            .into_iter()
            .filter_map(|(id, _)| {
                let vector = self.vectors.get(&id)?;
                let score = vector.iter().zip(&query).map(|(a, b)| a * b).sum();
                Some((id, score))
            })
            .collect();
        ranked.sort_by(|(_, a), (_, b)| b.total_cmp(a));
        Ok(ranked)
    }
}

fn shorten(text: &str) -> String {
    text.chars().take(MAX_CHARS).collect()
}

fn normalize(mut vector: Vec<f32>) -> Option<Vec<f32>> {
    let length = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    if !length.is_finite() || length == 0.0 {
        return None;
    }
    vector.iter_mut().for_each(|v| *v /= length);
    Some(vector)
}
