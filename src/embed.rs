//! EmbeddingGemma 2 on lily, owned by one thread. The model loads on the first
//! request and is dropped after `IDLE` without requests, freeing GPU memory.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use lily::embeddinggemma2::model::EmbeddingGemma2Model;
use lily::metal::MetalContext;

pub const DIMS: usize = 768;
const IDLE: Duration = Duration::from_secs(180);
/// lily packs up to 4096 tokens per GPU pass; callers keep each text well under that.
const MAX_PACK_TOKENS: usize = 4096;
pub const MAX_BATCH: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Modality {
    Text,
    Image,
    Audio,
    Video,
}

impl Modality {
    fn bit(self) -> i64 {
        1 << self as i64
    }
}

/// Bitmask of the given modalities lily supports now. Stored per file, so a file
/// indexed before a modality landed (a PDF's page images) is re-indexed after.
pub fn supported_mask(ms: &[Modality]) -> i64 {
    ms.iter().filter(|m| supports(**m)).map(|m| m.bit()).sum()
}

/// One element of an interleaved input, mirroring the proposed lily `Part`.
/// Media goes in without a prompt, per the model card.
pub enum Part {
    Text(String),
    Image(PathBuf),
    /// 16 kHz mono.
    Audio(Vec<f32>),
}

/// shortcut: text only until lily exposes `EmbeddingGemma2Model::supports(Modality)`; then ask the model.
pub fn supports(m: Modality) -> bool {
    m == Modality::Text
}

/// Prompts from google/embeddinggemma-2's config_sentence_transformers.json.
pub fn query_prompt(q: &str, code: bool) -> String {
    let task = if code {
        "code retrieval"
    } else {
        "search result"
    };
    format!("task: {task} | query: {q}")
}

pub fn document_prompt(title: &str, text: &str) -> String {
    format!("title: {title} | text: {text}")
}

type Job = (Vec<String>, mpsc::Sender<Result<Vec<Vec<f32>>>>);

#[derive(Clone)]
pub struct Embedder {
    tx: mpsc::Sender<Job>,
}

impl Embedder {
    pub fn spawn(model_path: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("embedder".into())
            .spawn(move || {
                let mut loaded = None;
                loop {
                    match rx.recv_timeout(IDLE) {
                        Ok((texts, reply)) => {
                            let res = (|| {
                                if loaded.is_none() {
                                    loaded = Some(load(&model_path)?);
                                }
                                let (ctx, model, sc) = loaded.as_mut().unwrap();
                                let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
                                Ok(model.embed_texts(ctx, sc, &refs, Some(DIMS), true)?.0)
                            })();
                            if res.is_err() {
                                loaded = None; // a failed GPU pass may leave scratch state bad
                            }
                            let _ = reply.send(res);
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => loaded = None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .expect("spawn embedder thread");
        Self { tx }
    }

    /// Blocking: one embedding per input.
    /// shortcut: until lily's `embed(&[Part])` lands, only single-text inputs reach the model.
    pub fn embed_parts(&self, inputs: Vec<Vec<Part>>) -> Result<Vec<Vec<f32>>> {
        let texts = inputs
            .into_iter()
            .map(|mut parts| match (parts.len(), parts.pop()) {
                (1, Some(Part::Text(t))) => Ok(t),
                _ => Err(anyhow!("lily can't embed images or audio yet")),
            })
            .collect::<Result<_>>()?;
        self.embed(texts)
    }

    /// Blocking: embeds already-prompted texts, L2-normalized, `DIMS` wide.
    pub fn embed(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let (reply, rx) = mpsc::channel();
        self.tx
            .send((texts, reply))
            .map_err(|_| anyhow!("embedder thread is gone"))?;
        rx.recv().map_err(|_| anyhow!("embedder thread is gone"))?
    }
}

fn load(
    path: &std::path::Path,
) -> Result<(
    MetalContext,
    EmbeddingGemma2Model,
    lily::embeddinggemma2::model::Scratch,
)> {
    let ctx = MetalContext::new()?;
    let model = EmbeddingGemma2Model::load(&ctx, path)
        .with_context(|| format!("loading {}", path.display()))?;
    let sc = model.new_scratch(&ctx, MAX_PACK_TOKENS, MAX_BATCH)?;
    Ok((ctx, model, sc))
}
