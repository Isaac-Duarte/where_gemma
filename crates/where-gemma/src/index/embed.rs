//! EmbeddingGemma 2 on lily, owned by one thread. The text model loads on the first
//! request, its multimodal projector (when one sits beside it) on the first media
//! input. Both are dropped after `IDLE` without requests, or `LINGER` after the
//! indexer is done, freeing GPU memory.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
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

use crate::clipboard::store::sha256_hex;
use crate::index::catching;

pub const DIMS: usize = 768;
const IDLE: Duration = Duration::from_secs(180);
/// What's left after the indexer's last batch, so a burst just after doesn't reload.
const LINGER: Duration = Duration::from_secs(30);
/// After an `Unavailable`, the same error answers this long without loading again: the
/// launcher searches at every typing pause.
const COOLDOWN: Duration = Duration::from_secs(10);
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
    ImageBytes(Vec<u8>),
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

pub fn find_mmproj(model: &Path) -> Result<Option<(PathBuf, MmProjConfig)>> {
    let hidden = Config::from_gguf(&Gguf::open(model)?)?.hidden;
    let Some(path) = find_mmproj_beside(model, hidden)? else {
        return Ok(None);
    };
    let cfg = MmProjConfig::from_gguf(&Gguf::open(&path)?, hidden)?;
    Ok(Some((path, cfg)))
}

/// Which model makes the vectors. Vectors are only comparable with others of the same one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub model: String,
    /// The media projector, if there is one.
    pub projector: Option<String>,
}

impl Identity {
    /// `None` if the model can't be read, which says nothing about whether it changed.
    fn of(model: &Path, projector: Option<&Path>) -> Option<Self> {
        let print = |path: &Path| {
            let failed = |e| eprintln!("where-gemma: can't identify {}: {e:#}", path.display());
            catching(|| fingerprint(path)).map_err(failed).ok()
        };
        Some(Self {
            model: print(model)?,
            projector: projector.and_then(print),
        })
    }
}

/// A digest of a GGUF's one-dimensional tensors (norms and scales). Quantizing leaves those as
/// they are, unlike the matrices, so it doesn't depend on the quantization, name or place.
/// shortcut: a fine-tune that trains matrices alone (LoRA with frozen norms) reads as the same
/// model; record a sample of matrix values too if anyone swaps one in.
pub fn fingerprint(path: &Path) -> Result<String> {
    let gguf = Gguf::open(path)?;
    let mut tensors: Vec<_> = gguf.tensors.iter().filter(|t| t.dims.len() == 1).collect();
    anyhow::ensure!(!tensors.is_empty(), "no one-dimensional tensors");
    // Quantizers write them in different orders.
    tensors.sort_by(|a, b| a.name.cmp(&b.name));
    let mut bytes = Vec::new();
    for t in tensors {
        bytes.extend(t.name.bytes().chain([0]));
        bytes.extend((t.row_len() as u64).to_le_bytes());
        let values = gguf.read_rows_f32(t, 0..1)?;
        bytes.extend(values.iter().flat_map(|v| v.to_le_bytes()));
    }
    Ok(sha256_hex(b"", &bytes))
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

/// The model or the GPU can't be used right now, so the input isn't at fault.
#[derive(Debug)]
pub struct Unavailable(pub String);

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "can't use the GPU (out of memory?): {}", self.0)
    }
}

impl std::error::Error for Unavailable {}

/// The model call failed on input that was read fine. Never remembered against the file: a fault
/// in lily or the driver would look the same for every one.
#[derive(Debug)]
pub struct ModelFailed;

impl std::fmt::Display for ModelFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("the model call failed")
    }
}

/// lily reports a failed pass only as text: its own allocation messages and Vulkan's.
pub fn device_error(msg: &str) -> bool {
    [
        "failed to allocate",
        "failed to map",
        "memory allocation has failed",
        "Mapping of a memory object has failed",
        "device has been lost",
    ]
    .iter()
    .any(|s| msg.contains(s))
}

fn has_media(inputs: &[MultimodalInput]) -> bool {
    inputs
        .iter()
        .flat_map(|i| &i.parts)
        .any(|p| !matches!(p, MultimodalPart::Text(_)))
}

enum Msg {
    Embed {
        inputs: Vec<MultimodalInput>,
        /// A search, which keeps the model loaded for `IDLE`.
        interactive: bool,
        reply: mpsc::Sender<Result<Vec<Vec<f32>>>>,
    },
    /// The indexer is done for now.
    Release,
}

/// The embedder thread. `run` loads into the slot what `inputs` need, then embeds;
/// emptying the slot frees the GPU. Interactive search requests jump ahead of queued
/// background batches.
fn serve<M>(
    rx: mpsc::Receiver<Msg>,
    loaded_flag: &AtomicBool,
    mut run: impl FnMut(&mut Option<M>, &[MultimodalInput]) -> Result<Vec<Vec<f32>>>,
) {
    let mut loaded = None;
    let unload = |loaded: &mut Option<M>| {
        loaded_flag.store(false, Ordering::Relaxed);
        if loaded.take().is_some() {
            // Freed pages between live blocks stay resident until asked for.
            // SAFETY: takes no pointer.
            unsafe { libc::malloc_trim(0) };
            eprintln!("where-gemma: model unloaded");
        }
    };
    // Until when the last search keeps the model, and when it is dropped.
    let mut hot = Instant::now();
    let mut drop_at = hot + IDLE;
    // The last `Unavailable`: when, whether the inputs had media, and why.
    let mut failed: Option<(Instant, bool, String)> = None;
    let mut queue: VecDeque<Msg> = VecDeque::new();
    loop {
        if queue.is_empty() {
            let msg = match loaded {
                Some(_) => rx.recv_timeout(drop_at.saturating_duration_since(Instant::now())),
                None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            };
            match msg {
                Ok(m) => queue.push_back(m),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    unload(&mut loaded);
                    drop_at = Instant::now() + IDLE;
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        while let Ok(m) = rx.try_recv() {
            queue.push_back(m);
        }
        let next = if let Some(pos) = queue.iter().position(|m| {
            matches!(
                m,
                Msg::Embed {
                    interactive: true,
                    ..
                }
            )
        }) {
            queue.remove(pos).expect("queued interactive request")
        } else {
            queue.pop_front().expect("non-empty queue")
        };
        match next {
            Msg::Embed {
                inputs,
                interactive,
                reply,
            } => {
                let media = has_media(&inputs);
                // A failure with media (the projector) doesn't hold back text.
                let recent = failed
                    .as_ref()
                    .filter(|(at, on_media, _)| at.elapsed() < COOLDOWN && (media || !on_media))
                    .map(|(.., why)| why.clone());
                let res = match recent {
                    Some(why) => Err(Unavailable(why).into()),
                    None => {
                        // Only unload on Unavailable, panic, or device/allocation faults;
                        // an ordinary input error shouldn't force a full reload on the next search.
                        let (res, panicked) =
                            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                run(&mut loaded, &inputs)
                            })) {
                                Ok(res) => (res, false),
                                Err(panic) => {
                                    let why = panic.downcast_ref::<&str>().copied().or_else(|| {
                                        panic.downcast_ref::<String>().map(String::as_str)
                                    });
                                    (
                                        Err(anyhow::anyhow!(
                                            "panicked: {}",
                                            why.unwrap_or("no message")
                                        )),
                                        true,
                                    )
                                }
                            };
                        if let Err(e) = &res {
                            let fault = panicked
                                || e.is::<Unavailable>()
                                || device_error(&format!("{e:#}"));
                            if fault {
                                unload(&mut loaded);
                            }
                            if let Some(u) = e.downcast_ref::<Unavailable>() {
                                failed = Some((Instant::now(), media, u.0.clone()));
                            }
                        }
                        loaded_flag.store(loaded.is_some(), Ordering::Relaxed);
                        res
                    }
                };
                drop_at = Instant::now() + IDLE;
                if interactive {
                    hot = drop_at;
                }
                let _ = reply.send(res);
            }
            // Only brings the drop forward, so a run of releases can't postpone it.
            Msg::Release => {
                if loaded.is_some() {
                    drop_at = drop_at.min(hot.max(Instant::now() + LINGER));
                }
            }
        }
    }
}

/// What the indexer does after each of its model calls, given how long the call took.
type Rest = Arc<dyn Fn(Duration) + Send + Sync>;

#[derive(Clone)]
pub struct Embedder {
    tx: mpsc::Sender<Msg>,
    /// `None` is a search's handle, which never waits.
    rest: Option<Rest>,
    identity: Option<Identity>,
    loaded: Arc<AtomicBool>,
    /// Count of active interactive searches; background callers yield before queueing.
    interactive_gate: Arc<(Mutex<usize>, Condvar)>,
}

struct InteractiveGuard<'a>(&'a (Mutex<usize>, Condvar));

impl Drop for InteractiveGuard<'_> {
    fn drop(&mut self) {
        let (lock, cv) = self.0;
        let mut count = lock.lock().unwrap();
        *count -= 1;
        if *count == 0 {
            cv.notify_all();
        }
    }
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
        let identity = Identity::of(&model_path, mmproj.as_deref());
        let expected = identity.clone();
        let (tx, rx) = mpsc::channel();
        let loaded = Arc::new(AtomicBool::new(false));
        let loaded_flag = loaded.clone();
        std::thread::Builder::new()
            .name("embedder".into())
            .spawn(move || {
                serve(rx, &loaded_flag, move |loaded, inputs| {
                    let unavailable =
                        |e: anyhow::Error| anyhow::Error::new(Unavailable(format!("{e:#}")));
                    // Caught here too, so a panic is sorted like an error: a load isn't the
                    // input's fault, and nor is a pass on a faulted device.
                    if loaded.is_none() {
                        // Its vectors count as the model identified at start, so a file
                        // swapped since must not make any.
                        if Identity::of(&model_path, mmproj.as_deref()) != expected {
                            let why = "the model file changed: restart where-gemma";
                            return Err(Unavailable(why.into()).into());
                        }
                        *loaded = Some(catching(|| load(&model_path)).map_err(unavailable)?);
                        eprintln!("where-gemma: model loaded");
                    }
                    let (ctx, model, sc) = loaded.as_mut().unwrap();
                    if let Some(path) = &mmproj
                        && model.mmproj.is_none()
                        && has_media(inputs)
                    {
                        let mm = catching(|| load_projector(ctx, path, model.cfg.hidden));
                        model.mmproj = Some(mm.map_err(unavailable)?);
                        eprintln!("where-gemma: media projector loaded");
                    }
                    match catching(|| model.embed_multimodal(ctx, sc, inputs, Some(DIMS), true)) {
                        Ok((vecs, _)) => Ok(vecs),
                        Err(e) if ctx.fault().is_some() || device_error(&format!("{e:#}")) => {
                            Err(unavailable(e))
                        }
                        Err(e) => Err(e),
                    }
                })
            })
            .expect("spawn embedder thread");
        Self {
            tx,
            rest: None,
            identity,
            loaded,
            interactive_gate: Arc::default(),
        }
    }

    /// Whether the embedding model is currently resident in memory.
    pub fn is_loaded(&self) -> bool {
        self.loaded.load(Ordering::Relaxed)
    }

    /// The model it was started with; `None` if that couldn't be read.
    pub fn identity(&self) -> Option<&Identity> {
        self.identity.as_ref()
    }

    /// The indexer's handle: its requests don't keep the model loaded past `release`, and each
    /// is followed by `rest`.
    pub fn background(&self, rest: impl Fn(Duration) + Send + Sync + 'static) -> Self {
        Self {
            rest: Some(Arc::new(rest)),
            ..self.clone()
        }
    }

    /// Loads the text model ahead of the first search, without waiting for it. It counts as
    /// a search for the idle drop and the cooldown; a text input leaves the projector out.
    #[cfg(test)]
    pub fn prewarm(&self) {
        let warmup = MultimodalPart::Text(query_prompt("warmup", false));
        let _ = self.tx.send(Msg::Embed {
            inputs: vec![MultimodalInput {
                parts: vec![warmup],
            }],
            interactive: self.rest.is_none(),
            reply: mpsc::channel().0, // nobody waits: a failure shows on the next search
        });
    }

    /// Lets the model go soon, unless a search used it in the last `IDLE`.
    pub fn release(&self) {
        let _ = self.tx.send(Msg::Release);
    }

    /// Answers from `run` instead of a model.
    #[cfg(test)]
    pub fn fake(
        mut run: impl FnMut(&[MultimodalInput]) -> Result<Vec<Vec<f32>>> + Send + 'static,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let loaded = Arc::new(AtomicBool::new(false));
        let flag = loaded.clone();
        std::thread::spawn(move || {
            for msg in rx {
                if let Msg::Embed { inputs, reply, .. } = msg {
                    let res = run(&inputs);
                    flag.store(res.is_ok(), Ordering::Relaxed);
                    let _ = reply.send(res);
                }
            }
        });
        Self {
            tx,
            rest: None,
            identity: None,
            loaded,
            interactive_gate: Arc::default(),
        }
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

    /// Blocking: embeds already-prompted texts, L2-normalized, `DIMS` wide. Background callers
    /// pack texts to `MAX_PACK_TOKENS` per message so an interactive search waits at most one pass.
    pub fn embed(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
        if self.rest.is_none() || texts.len() <= 1 {
            return self.run(
                texts
                    .into_iter()
                    .map(|t| MultimodalInput {
                        parts: vec![MultimodalPart::Text(t)],
                    })
                    .collect(),
            );
        }
        let n = texts.len();
        let mut out = Vec::with_capacity(n);
        let (mut group, mut tokens) = (Vec::new(), 0);
        for (i, t) in texts.into_iter().enumerate() {
            let part = MultimodalPart::Text(t);
            tokens += est_tokens(&part);
            group.push(MultimodalInput { parts: vec![part] });
            if tokens >= MAX_PACK_TOKENS || group.len() == MAX_BATCH || i + 1 == n {
                out.extend(self.run(std::mem::take(&mut group))?);
                tokens = 0;
            }
        }
        Ok(out)
    }

    fn run(&self, inputs: Vec<MultimodalInput>) -> Result<Vec<Vec<f32>>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let interactive = self.rest.is_none();
        let _guard = if interactive {
            let mut count = self.interactive_gate.0.lock().unwrap();
            *count += 1;
            Some(InteractiveGuard(&self.interactive_gate))
        } else {
            let (lock, cv) = &*self.interactive_gate;
            let mut count = lock.lock().unwrap();
            while *count > 0 {
                count = cv.wait(count).unwrap();
            }
            None
        };
        let (reply, rx) = mpsc::channel();
        let gone = || anyhow::Error::new(Unavailable("the embedder thread is gone".into()));
        let start = Instant::now();
        self.tx
            .send(Msg::Embed {
                inputs,
                interactive,
                reply,
            })
            .map_err(|_| gone())?;
        let res = rx
            .recv()
            .map_err(|_| gone())?
            .map_err(|e| match e.is::<Unavailable>() {
                true => e,
                false => e.context(ModelFailed),
            });
        if let Some(rest) = &self.rest
            && res.is_ok()
        {
            rest(start.elapsed());
        }
        res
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
        Part::ImageBytes(bytes) => {
            let cfg = mm
                .and_then(|c| c.vision.as_ref())
                .context("no vision encoder")?;
            let rgb = decode_rgb_bytes(&bytes).context("decoding clipboard image")?;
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
    let reader = image::ImageReader::open(path)?.with_guessed_format()?;
    if !reader.format().is_some_and(|f| f.reading_enabled()) {
        return decode_image_rgb(&std::fs::read(path)?, &ImageLimits::default());
    }
    decode_reader(reader)
}

fn decode_rgb_bytes(bytes: &[u8]) -> Result<RgbImage> {
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
    if !reader.format().is_some_and(|f| f.reading_enabled()) {
        return decode_image_rgb(bytes, &ImageLimits::default());
    }
    decode_reader(reader)
}

fn decode_reader<R: std::io::BufRead + std::io::Seek>(
    reader: image::ImageReader<R>,
) -> Result<RgbImage> {
    let limits = ImageLimits::default();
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

    /// A GGUF of F32 tensors, in the order given.
    fn gguf(name: &str, tensors: &[(&str, &[f32])]) -> PathBuf {
        let string = |out: &mut Vec<u8>, s: &str| {
            out.extend((s.len() as u64).to_le_bytes());
            out.extend(s.bytes());
        };
        let mut out = b"GGUF".to_vec();
        out.extend(3u32.to_le_bytes());
        out.extend((tensors.len() as u64).to_le_bytes());
        out.extend(0u64.to_le_bytes()); // no metadata
        let mut at = 0u64;
        for (tensor, values) in tensors {
            string(&mut out, tensor);
            // A `w.` tensor is a matrix of two columns.
            let dims: &[u64] = match tensor.starts_with("w.") {
                true => &[2, values.len() as u64 / 2],
                false => &[values.len() as u64],
            };
            out.extend((dims.len() as u32).to_le_bytes());
            out.extend(dims.iter().flat_map(|d| d.to_le_bytes()));
            out.extend(0u32.to_le_bytes()); // F32
            out.extend(at.to_le_bytes());
            at += (values.len() as u64 * 4).next_multiple_of(32);
        }
        out.resize(out.len().next_multiple_of(32), 0);
        for (_, values) in tensors {
            out.extend(values.iter().flat_map(|v| v.to_le_bytes()));
            out.resize(out.len().next_multiple_of(32), 0);
        }
        let path = std::env::temp_dir().join(format!("wg-{name}-{}.gguf", std::process::id()));
        std::fs::write(&path, out).unwrap();
        path
    }

    #[test]
    fn a_model_is_known_by_what_quantizing_leaves_alone() {
        let norm: &[f32] = &[1.0, 2.0];
        let base = gguf(
            "base",
            &[("a.norm", norm), ("w.big", &[0.5; 4]), ("b.norm", norm)],
        );
        // Renamed, reordered, matrices quantized differently.
        let quantized = gguf(
            "q8",
            &[("b.norm", norm), ("a.norm", norm), ("w.big", &[0.25; 4])],
        );
        let other = gguf("other", &[("a.norm", &[1.0, 2.5]), ("b.norm", norm)]);
        let print = |path: &Path| fingerprint(path).unwrap();
        assert_eq!(print(&base), print(&quantized));
        assert_ne!(print(&base), print(&other));
        assert_eq!(Identity::of(&base, None).unwrap().model, print(&base));
        // Missing or not a model: no identity, rather than a different one.
        let half = std::fs::read(&base).unwrap();
        std::fs::write(&other, &half[..half.len() / 2]).unwrap();
        assert_eq!(Identity::of(&other, None), None);
        for path in [base, quantized, other] {
            std::fs::remove_file(path).unwrap();
        }
        assert_eq!(Identity::of(Path::new("/nonexistent.gguf"), None), None);
    }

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
        let mem = decode_rgb_bytes(&jpg).unwrap();
        assert_eq!((mem.width, mem.height, mem.data.len()), (2, 4, 24));
        let path = std::env::temp_dir().join(format!("wg-upright-{}.jpg", std::process::id()));
        std::fs::write(&path, jpg).unwrap();
        let rgb = decode_rgb(&path);
        std::fs::remove_file(&path).unwrap();
        let rgb = rgb.unwrap();
        assert_eq!((rgb.width, rgb.height, rgb.data.len()), (2, 4, 24));

        let mut png = Vec::new();
        image::RgbImage::new(3, 2)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let mem_png = decode_rgb_bytes(&png).unwrap();
        assert_eq!(
            (mem_png.width, mem_png.height, mem_png.data.len()),
            (3, 2, 18)
        );
    }

    #[test]
    fn only_device_failures_read_as_unavailable() {
        assert!(device_error("failed to allocate 1048576-byte buffer: x"));
        assert!(device_error("A device memory allocation has failed"));
        assert!(!device_error(
            "embedding sequence 0 length 9 exceeds context_length 8"
        ));
    }

    fn test_embedder<F>(run: F) -> Embedder
    where
        F: FnMut(&mut Option<()>, &[MultimodalInput]) -> Result<Vec<Vec<f32>>> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let loaded = Arc::new(AtomicBool::new(false));
        let flag = loaded.clone();
        std::thread::spawn(move || serve::<()>(rx, &flag, run));
        Embedder {
            tx,
            rest: None,
            identity: None,
            loaded,
            interactive_gate: Arc::default(),
        }
    }

    #[test]
    fn a_failed_load_is_not_repeated_by_the_next_search() {
        let (calls, seen) = mpsc::channel();
        // No room for the projector; text works.
        let embedder = test_embedder(move |_, inputs| {
            calls.send(()).unwrap();
            if has_media(inputs) {
                Err(Unavailable("no memory".into()).into())
            } else {
                Ok(vec![Vec::new(); inputs.len()])
            }
        });
        let media = || {
            vec![MultimodalInput {
                parts: vec![MultimodalPart::Audio(Vec::new())],
            }]
        };
        for _ in 0..3 {
            assert!(embedder.run(media()).unwrap_err().is::<Unavailable>());
        }
        assert_eq!(seen.try_iter().count(), 1);
        assert!(embedder.embed(vec!["q".into()]).is_ok());
        assert_eq!(seen.try_iter().count(), 1);
    }

    #[test]
    fn the_thread_survives_a_panicking_call_and_drops_the_model() {
        let (calls, seen) = mpsc::channel();
        let embedder = test_embedder(move |loaded, inputs| {
            calls.send(loaded.is_some()).unwrap();
            *loaded = Some(());
            assert!(!has_media(inputs), "broken model");
            Ok(vec![Vec::new(); inputs.len()])
        });
        embedder.embed(vec!["q".into()]).unwrap();
        assert!(embedder.is_loaded());
        let media = vec![MultimodalInput {
            parts: vec![MultimodalPart::Audio(Vec::new())],
        }];
        let err = embedder.run(media).unwrap_err();
        assert!(!embedder.is_loaded());
        // Skipped rather than retried at once, but not remembered against the file.
        assert!(!err.is::<Unavailable>());
        assert!(!crate::index::extract::lasting(&err));
        assert_eq!(
            format!("{err:#}"),
            "the model call failed: panicked: broken model"
        );
        embedder.embed(vec!["q".into()]).unwrap();
        assert!(embedder.is_loaded());
        assert_eq!(seen.try_iter().collect::<Vec<_>>(), [false, true, false]);
    }

    #[test]
    fn prewarm_loads_without_media_and_backs_off_like_a_search() {
        let (calls, seen) = mpsc::channel();
        let embedder = test_embedder(move |_, inputs| {
            calls.send(has_media(inputs)).unwrap();
            Err(Unavailable("no memory".into()).into())
        });
        embedder.prewarm();
        embedder.prewarm(); // reopening at once doesn't try again
        assert!(embedder.embed(vec!["q".into()]).is_err());
        assert_eq!(seen.try_iter().collect::<Vec<_>>(), [false]);
    }

    #[test]
    fn interactive_requests_jump_ahead_of_queued_background_batches() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (gate_tx, gate_rx) = mpsc::channel();
        let order = Arc::new(Mutex::new(Vec::new()));
        let seen = order.clone();
        let embedder = test_embedder(move |loaded, inputs| {
            let label = match inputs[0].parts.first() {
                Some(MultimodalPart::Text(t)) => t.clone(),
                _ => String::new(),
            };
            seen.lock().unwrap().push(label.clone());
            *loaded = Some(());
            if label == "block" {
                let _ = entered_tx.send(());
                let _ = gate_rx.recv();
            }
            Ok(vec![Vec::new(); inputs.len()])
        });
        assert!(!embedder.is_loaded());

        let bg = embedder.background(|_| {});
        std::thread::scope(|s| {
            let first = s.spawn(|| bg.embed(vec!["block".into()]).unwrap());
            entered_rx.recv().unwrap();

            // Queue a background batch, then an interactive search, before releasing `block`.
            let (bg_reply, bg_done) = mpsc::channel();
            embedder
                .tx
                .send(Msg::Embed {
                    inputs: vec![MultimodalInput {
                        parts: vec![MultimodalPart::Text("bg2".into())],
                    }],
                    interactive: false,
                    reply: bg_reply,
                })
                .unwrap();
            let search = s.spawn(|| embedder.embed(vec!["search".into()]).unwrap());
            std::thread::sleep(Duration::from_millis(20));

            gate_tx.send(()).unwrap();
            first.join().unwrap();
            search.join().unwrap();
            bg_done.recv().unwrap().unwrap();
        });

        assert!(embedder.is_loaded());
        assert_eq!(*order.lock().unwrap(), ["block", "search", "bg2"]);
    }

    #[test]
    fn ordinary_input_error_keeps_model_loaded() {
        let embedder = test_embedder(|loaded, inputs| {
            *loaded = Some(());
            if let Some(MultimodalPart::Text(t)) = inputs[0].parts.first()
                && t == "too_long"
            {
                anyhow::bail!("sequence exceeds context_length");
            }
            Ok(vec![Vec::new(); inputs.len()])
        });
        embedder.embed(vec!["ok".into()]).unwrap();
        assert!(embedder.is_loaded());
        assert!(embedder.embed(vec!["too_long".into()]).is_err());
        assert!(embedder.is_loaded());
    }
}
