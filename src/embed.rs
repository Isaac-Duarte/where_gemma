//! EmbeddingGemma 2 on lily, owned by one thread. The text model loads on the first
//! request, its multimodal projector (when one sits beside it) on the first media
//! input. Both are dropped after `IDLE` without requests, freeing GPU memory.

use std::path::{Path, PathBuf};
use std::sync::{OnceLock, mpsc};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use image::ImageDecoder as _;
use lily::embeddinggemma2::config::Config;
use lily::embeddinggemma2::media::{
    DEFAULT_IMAGE_MAX_SOFT_TOKENS, ImageLimits, RgbImage, compute_gemma4a_log_mel,
    decode_image_rgb, preprocess_image_rgb,
};
use lily::embeddinggemma2::mmproj::{MmProjConfig, find_mmproj_beside};
use lily::embeddinggemma2::model::EmbeddingGemma2Model;
use lily::embeddinggemma2::multimodal::{
    MmProj, MultimodalInput, MultimodalPart, MultimodalScratch,
};
use lily::gguf::Gguf;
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

/// One element of an interleaved input. Media goes in without a prompt, per the model card.
pub enum Part {
    Text(String),
    Image(PathBuf),
    /// 16 kHz mono.
    Audio(Vec<f32>),
}

/// The projector beside the model and its config, read once from GGUF headers
/// by `Embedder::spawn`, so `supports` never loads weights. Unset means text only.
static MMPROJ: OnceLock<Option<(PathBuf, MmProjConfig)>> = OnceLock::new();

fn mmproj_config() -> Option<&'static MmProjConfig> {
    MMPROJ.get()?.as_ref().map(|(_, c)| c)
}

pub fn supports(m: Modality) -> bool {
    let mm = mmproj_config();
    match m {
        Modality::Text => true,
        Modality::Image | Modality::Video => mm.is_some_and(|c| c.vision.is_some()),
        Modality::Audio => mm.is_some_and(|c| c.audio.is_some()),
    }
}

fn find_mmproj(model: &Path) -> Result<Option<(PathBuf, MmProjConfig)>> {
    let hidden = Config::from_gguf(&Gguf::open(model)?)?.hidden;
    let Some(path) = find_mmproj_beside(model, hidden)? else {
        return Ok(None);
    };
    let cfg = MmProjConfig::from_gguf(&Gguf::open(&path)?, hidden)?;
    Ok(Some((path, cfg)))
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

fn has_media(inputs: &[MultimodalInput]) -> bool {
    inputs
        .iter()
        .flat_map(|i| &i.parts)
        .any(|p| !matches!(p, MultimodalPart::Text(_)))
}

type Job = (Vec<MultimodalInput>, mpsc::Sender<Result<Vec<Vec<f32>>>>);

#[derive(Clone)]
pub struct Embedder {
    tx: mpsc::Sender<Job>,
}

impl Embedder {
    pub fn spawn(model_path: PathBuf) -> Self {
        // The default model path is a symlink; the projector sits beside its target.
        let model_path = model_path.canonicalize().unwrap_or(model_path);
        let mmproj = MMPROJ
            .get_or_init(|| {
                find_mmproj(&model_path).unwrap_or_else(|e| {
                    eprintln!("where-gemma: no media search: {e:#}");
                    None
                })
            })
            .as_ref()
            .map(|(p, _)| p.clone());
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("embedder".into())
            .spawn(move || {
                let mut loaded = None;
                loop {
                    match rx.recv_timeout(IDLE) {
                        Ok((inputs, reply)) => {
                            let res = (|| {
                                if loaded.is_none() {
                                    loaded = Some(load(&model_path)?);
                                }
                                let (ctx, model, sc) = loaded.as_mut().unwrap();
                                if let Some(path) = &mmproj
                                    && model.mmproj.is_none()
                                    && has_media(&inputs)
                                {
                                    model.mmproj =
                                        Some(load_projector(ctx, path, model.cfg.hidden)?);
                                }
                                Ok(model
                                    .embed_multimodal(ctx, sc, &inputs, Some(DIMS), true)?
                                    .0)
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

    /// Blocking: one embedding per input. Media is decoded here, on the caller's
    /// thread, and sent in groups of about one GPU pass, so a 200-page PDF never
    /// holds more than a pass of preprocessed pages (~8 MB each) in memory.
    pub fn embed_parts(&self, inputs: Vec<Vec<Part>>) -> Result<Vec<Vec<f32>>> {
        let n = inputs.len();
        let mut out = Vec::with_capacity(n);
        let (mut group, mut tokens) = (Vec::new(), 0);
        for (i, parts) in inputs.into_iter().enumerate() {
            let parts = parts
                .into_iter()
                .map(lily_part)
                .collect::<Result<Vec<_>>>()?;
            tokens += parts.iter().map(est_tokens).sum::<usize>();
            group.push(MultimodalInput { parts });
            if tokens >= MAX_PACK_TOKENS || group.len() == MAX_BATCH || i + 1 == n {
                out.extend(self.run(std::mem::take(&mut group))?);
                tokens = 0;
            }
        }
        Ok(out)
    }

    /// Blocking: embeds already-prompted texts, L2-normalized, `DIMS` wide.
    pub fn embed(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
        self.run(
            texts
                .into_iter()
                .map(|t| MultimodalInput {
                    parts: vec![MultimodalPart::Text(t)],
                })
                .collect(),
        )
    }

    fn run(&self, inputs: Vec<MultimodalInput>) -> Result<Vec<Vec<f32>>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let (reply, rx) = mpsc::channel();
        self.tx
            .send((inputs, reply))
            .map_err(|_| anyhow!("embedder thread is gone"))?;
        rx.recv().map_err(|_| anyhow!("embedder thread is gone"))?
    }
}

fn lily_part(part: Part) -> Result<MultimodalPart> {
    let mm = mmproj_config();
    Ok(match part {
        Part::Text(t) => MultimodalPart::Text(t),
        Part::Image(path) => {
            let cfg = mm
                .and_then(|c| c.vision.as_ref())
                .context("no vision encoder")?;
            let rgb = decode_rgb(&path).with_context(|| format!("decoding {}", path.display()))?;
            let v = preprocess_image_rgb(&rgb, cfg, DEFAULT_IMAGE_MAX_SOFT_TOKENS, None)?;
            MultimodalPart::Image(v)
        }
        Part::Audio(samples) => {
            let cfg = mm
                .and_then(|c| c.audio.as_ref())
                .context("no audio encoder")?;
            MultimodalPart::Audio(compute_gemma4a_log_mel(&samples, cfg)?)
        }
    })
}

/// Upright 8-bit RGB. `image` decodes in process and applies EXIF orientation (lily's
/// decoder doesn't); what it can't read (AVIF) goes to lily's ffmpeg fallback.
fn decode_rgb(path: &Path) -> Result<RgbImage> {
    let limits = ImageLimits::default();
    let reader = image::ImageReader::open(path)?.with_guessed_format()?;
    if !reader.format().is_some_and(|f| f.reading_enabled()) {
        return decode_image_rgb(&std::fs::read(path)?, &limits);
    }
    let mut decoder = reader.into_decoder()?;
    let (w, h) = decoder.dimensions();
    anyhow::ensure!(
        u64::from(w) * u64::from(h) <= limits.max_source_pixels,
        "image is too large ({w}x{h})"
    );
    // A broken EXIF block shouldn't hide a readable picture.
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    let img = img.into_rgb8();
    Ok(RgbImage {
        width: img.width() as usize,
        height: img.height() as usize,
        data: img.into_raw(),
    })
}

/// Rough sequence length, only to size groups; lily packs each GPU pass exactly.
fn est_tokens(part: &MultimodalPart) -> usize {
    2 + match part {
        MultimodalPart::Text(t) => t.len() / 3,
        MultimodalPart::Image(v) => v.soft_tokens,
        MultimodalPart::Audio(chunks) => chunks.iter().map(|c| c.n_out_tokens + 2).sum(),
        MultimodalPart::Video { .. } => 0,
    }
}

/// Text only: `load_projector` adds the towers, and lily makes their scratch on first use.
fn load(path: &Path) -> Result<(MetalContext, EmbeddingGemma2Model, MultimodalScratch)> {
    let ctx = MetalContext::new()?;
    let model = EmbeddingGemma2Model::load(&ctx, path)
        .with_context(|| format!("loading {}", path.display()))?;
    let sc = MultimodalScratch::new(&ctx, &model.cfg, None, MAX_PACK_TOKENS, MAX_BATCH)?;
    Ok((ctx, model, sc))
}

fn load_projector(ctx: &MetalContext, path: &Path, hidden: usize) -> Result<MmProj> {
    let mm =
        MmProj::load(ctx, path, hidden).with_context(|| format!("loading {}", path.display()))?;
    mm.prewarm(ctx)?;
    Ok(mm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_decode_upright() {
        // A 4x2 JPEG whose EXIF says "rotate 90°" reads as 2x4.
        let mut jpg = Vec::new();
        image::RgbImage::new(4, 2)
            .write_to(
                &mut std::io::Cursor::new(&mut jpg),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        let mut w = exif::experimental::Writer::new();
        let orientation = exif::Field {
            tag: exif::Tag::Orientation,
            ifd_num: exif::In::PRIMARY,
            value: exif::Value::Short(vec![6]),
        };
        w.push_field(&orientation);
        let mut tiff = std::io::Cursor::new(Vec::new());
        w.write(&mut tiff, false).unwrap();
        let app1 = [&b"Exif\0\0"[..], tiff.get_ref()].concat();
        let len = (app1.len() as u16 + 2).to_be_bytes();
        let jpg = [&jpg[..2], &[0xFF, 0xE1], &len, &app1, &jpg[2..]].concat();
        let path = std::env::temp_dir().join(format!("wg-upright-{}.jpg", std::process::id()));
        std::fs::write(&path, jpg).unwrap();
        let rgb = decode_rgb(&path);
        std::fs::remove_file(&path).unwrap();
        let rgb = rgb.unwrap();
        assert_eq!((rgb.width, rgb.height, rgb.data.len()), (2, 4, 24));
    }
}
