//! Which files to index and how to cut them into embeddable pieces.

use std::hash::{Hash as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::embed::{self, Modality, Part};

/// A searchable slice of a file. `loc` says where it is: `L12`, `p3`, `slide 4`, `01:30`.
/// `text` feeds keyword search and the preview; `media`, when set, is what gets embedded.
pub struct Piece {
    pub loc: String,
    pub text: String,
    pub media: Option<Part>,
}

const CHUNK_CHARS: usize = 1500; // ~400 tokens, far under lily's 4096-token pack
const MAX_PIECES: usize = 2000;
const MAX_TEXT_BYTES: u64 = 8 << 20;
const MAX_PAGE_IMAGES: usize = 200;
const FRAME_EVERY_S: usize = 10;
const MAX_FRAMES: usize = 360;
const AUDIO_RATE: usize = 16_000;
const AUDIO_WINDOW_S: usize = 30;
const AUDIO_HOP_S: usize = 25;
// shortcut: decodes the first 20 min into RAM (~77 MB); stream windows from ffmpeg for longer recordings.
const MAX_AUDIO_S: usize = 20 * 60;

const CODE: &[&str] = &[
    "rs", "py", "js", "mjs", "ts", "tsx", "jsx", "go", "c", "h", "cc", "cpp", "hpp", "java", "kt",
    "swift", "rb", "php", "cs", "lua", "zig", "sh", "bash", "zsh", "fish", "sql", "vue", "svelte",
    "scala", "hs", "ml", "ex", "exs", "dart", "glsl", "wgsl", "cmake", "nix",
];
const TEXT: &[&str] = &[
    "txt", "md", "markdown", "rst", "org", "adoc", "tex", "csv", "tsv", "log", "json", "yaml",
    "yml", "toml", "ini", "html", "htm", "xml", "srt", "vtt",
];
const OFFICE: &[&str] = &["docx", "pptx", "xlsx", "odt", "odp", "ods"];
const IMAGE: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "heic", "avif", "bmp", "tiff",
];
const AUDIO: &[&str] = &["mp3", "m4a", "wav", "flac", "ogg", "opus", "aac"];
const VIDEO: &[&str] = &["mp4", "mkv", "webm", "mov", "avi"];

fn ext(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

pub fn is_code(path: &Path) -> bool {
    CODE.contains(&ext(path).as_str())
}

pub fn modality(path: &Path) -> Option<Modality> {
    let e = ext(path);
    let e = e.as_str();
    if CODE.contains(&e) || TEXT.contains(&e) || OFFICE.contains(&e) || e == "pdf" {
        Some(Modality::Text)
    } else if IMAGE.contains(&e) {
        Some(Modality::Image)
    } else if AUDIO.contains(&e) {
        Some(Modality::Audio)
    } else if VIDEO.contains(&e) {
        Some(Modality::Video)
    } else {
        None
    }
}

/// Directories never walked: hidden, build output, dependency caches.
pub fn skip_dir(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "node_modules" | "target" | "__pycache__" | "venv" | "build" | "dist" | "vendor"
        )
}

/// Files never read: hidden files and anything that looks like a secret.
pub fn skip_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let e = ext(path);
    name.starts_with('.')
        || name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
        || matches!(
            e.as_str(),
            "pem" | "key" | "p12" | "pfx" | "kdbx" | "gpg" | "asc"
        )
        || name.contains("secret")
        || name.contains("credentials")
}

/// Whether this file can be indexed with what lily supports right now. Files
/// that can't are left unrecorded, so a later scan picks them up once lily can.
pub fn indexable(path: &Path) -> bool {
    !skip_file(path)
        && match modality(path) {
            // Video is indexed as frames (images) and audio windows.
            Some(Modality::Video) => {
                embed::supports(Modality::Image) || embed::supports(Modality::Audio)
            }
            Some(m) => embed::supports(m),
            None => false,
        }
}

/// Whether indexing this file means media work (page renders, frames, audio decode),
/// which the battery policy defers to AC power. Text-only files are cheap.
pub fn heavy(path: &Path) -> bool {
    match modality(path) {
        Some(Modality::Text) => ext(path) == "pdf" && embed::supports(Modality::Image),
        Some(_) => true,
        None => false,
    }
}

/// The supported modalities this file would be indexed with; a change means re-index.
pub fn wanted_mask(path: &Path) -> i64 {
    match ext(path).as_str() {
        "pdf" => embed::supported_mask(&[Modality::Text, Modality::Image]),
        e if VIDEO.contains(&e) => embed::supported_mask(&[Modality::Image, Modality::Audio]),
        _ => 0,
    }
}

pub fn pieces(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let e = ext(path);
    let mut out = match e.as_str() {
        "pdf" => {
            let mut v = pdf(path)?;
            if embed::supports(Modality::Image) {
                v.extend(pdf_pages(path)?);
            }
            v
        }
        e if IMAGE.contains(&e) => {
            vec![media_piece(path, "image".into(), Part::Image(path.into()))]
        }
        e if AUDIO.contains(&e) => audio(path)?,
        e if VIDEO.contains(&e) => {
            let mut v = Vec::new();
            if embed::supports(Modality::Image) {
                v.extend(frames(path)?);
            }
            if embed::supports(Modality::Audio) {
                v.extend(audio(path).unwrap_or_default()); // silent videos have no audio stream
            }
            v
        }
        "pptx" => pptx(path)?,
        "docx" => chunk(&xml_text(&unzip(path, "word/document.xml")?), "L"),
        "xlsx" => chunk(&xml_text(&unzip(path, "xl/sharedStrings.xml")?), "L"),
        "odt" | "odp" | "ods" => chunk(&xml_text(&unzip(path, "content.xml")?), "L"),
        _ => {
            anyhow::ensure!(
                std::fs::metadata(path)?.len() <= MAX_TEXT_BYTES,
                "too large"
            );
            let bytes = std::fs::read(path)?;
            anyhow::ensure!(!bytes[..bytes.len().min(8192)].contains(&0), "binary");
            chunk(&String::from_utf8_lossy(&bytes), "L")
        }
    };
    out.truncate(MAX_PIECES);
    Ok(out)
}

/// Splits on line boundaries into pieces of at most `CHUNK_CHARS` chars.
/// With `loc_prefix` "L", `loc` is the first line number of the piece.
pub fn chunk(text: &str, loc_prefix: &str) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut start = 1;
    for (i, line) in text.lines().enumerate() {
        for part in split_long(line) {
            if !cur.is_empty() && cur.len() + part.len() + 1 > CHUNK_CHARS {
                push(&mut out, &mut cur, loc_prefix, start);
                start = i + 1;
            }
            cur.push_str(part);
            cur.push('\n');
        }
    }
    push(&mut out, &mut cur, loc_prefix, start);
    out
}

fn push(out: &mut Vec<Piece>, cur: &mut String, prefix: &str, line: usize) {
    if !cur.trim().is_empty() {
        let loc = if prefix == "L" {
            format!("L{line}")
        } else {
            prefix.to_string()
        };
        out.push(Piece {
            loc,
            text: std::mem::take(cur),
            media: None,
        });
    }
    cur.clear();
}

fn split_long(line: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut rest = line;
    while rest.len() > CHUNK_CHARS {
        let mut cut = CHUNK_CHARS;
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        parts.push(&rest[..cut]);
        rest = &rest[cut..];
    }
    parts.push(rest);
    parts
}

/// One `pdftotext` call; pages come back separated by form feeds.
fn pdf(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let out = Command::new("pdftotext")
        .args(["-q", "-layout"])
        .arg(path)
        .arg("-")
        .output()?;
    anyhow::ensure!(out.status.success(), "pdftotext failed");
    let text = String::from_utf8_lossy(&out.stdout);
    let mut pieces = Vec::new();
    for (i, page) in text.split('\x0c').enumerate() {
        let loc = format!("p{}", i + 1);
        for mut p in chunk(page, &loc) {
            p.loc = loc.clone();
            pieces.push(p);
        }
    }
    Ok(pieces)
}

fn media_piece(path: &Path, loc: String, part: Part) -> Piece {
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    Piece {
        loc,
        text: name,
        media: Some(part),
    }
}

fn mmss(secs: usize) -> String {
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

fn parse_mmss(loc: &str) -> Option<usize> {
    let (m, s) = loc.split_once(':')?;
    Some(m.parse::<usize>().ok()? * 60 + s.parse::<usize>().ok()?)
}

/// Per-file cache for page renders and video frames, keyed by path and mtime.
pub fn thumbs_dir(path: &Path) -> PathBuf {
    let mut h = std::hash::DefaultHasher::new();
    path.hash(&mut h);
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .hash(&mut h);
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache")
        });
    cache.join(format!("where-gemma/thumbs/{:016x}", h.finish()))
}

/// The image the preview shows for a hit, if it has one: the image itself, a
/// rendered PDF page, or a video frame. Renders into the cache when missing.
pub fn preview_image(path: &Path, loc: &str) -> Option<PathBuf> {
    let e = ext(path);
    if IMAGE.contains(&e.as_str()) {
        return Some(path.into());
    }
    if e == "pdf" {
        let page = loc.strip_prefix('p')?.parse().ok()?;
        return render_page(path, page).ok();
    }
    if VIDEO.contains(&e.as_str()) {
        return render_frame(path, parse_mmss(loc)?).ok();
    }
    None
}

fn render_page(path: &Path, page: usize) -> anyhow::Result<PathBuf> {
    let out = thumbs_dir(path).join(format!("p{page}"));
    let png = out.with_extension("png");
    if !png.exists() {
        std::fs::create_dir_all(out.parent().unwrap())?;
        let n = page.to_string();
        let ok = Command::new("pdftoppm")
            .args([
                "-q",
                "-png",
                "-singlefile",
                "-scale-to",
                "1024",
                "-f",
                &n,
                "-l",
                &n,
            ])
            .arg(path)
            .arg(&out)
            .status()?
            .success();
        anyhow::ensure!(ok, "pdftoppm failed on page {page}");
    }
    Ok(png)
}

fn render_frame(path: &Path, secs: usize) -> anyhow::Result<PathBuf> {
    let jpg = thumbs_dir(path).join(format!("t{secs}.jpg"));
    if !jpg.exists() {
        std::fs::create_dir_all(jpg.parent().unwrap())?;
        let ok = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-ss", &secs.to_string(), "-i"])
            .arg(path)
            .args(["-frames:v", "1", "-vf", "scale=768:-2"])
            .arg(&jpg)
            .status()?
            .success();
        anyhow::ensure!(ok && jpg.exists(), "ffmpeg found no frame at {secs}s");
    }
    Ok(jpg)
}

/// Every page as an image, so charts, scans and diagrams are searchable too.
fn pdf_pages(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let info = Command::new("pdfinfo").arg(path).output()?;
    let pages: usize = String::from_utf8_lossy(&info.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("Pages:")?.trim().parse().ok())
        .unwrap_or(0);
    (1..=pages.min(MAX_PAGE_IMAGES))
        .map(|p| {
            Ok(media_piece(
                path,
                format!("p{p}"),
                Part::Image(render_page(path, p)?),
            ))
        })
        .collect()
}

/// One frame every `FRAME_EVERY_S` seconds.
fn frames(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let dir = thumbs_dir(path);
    std::fs::create_dir_all(&dir)?;
    let ok = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-i"])
        .arg(path)
        .args([
            "-vf",
            &format!("fps=1/{FRAME_EVERY_S},scale=768:-2"),
            "-frames:v",
            &MAX_FRAMES.to_string(),
        ])
        .arg(dir.join("f%05d.jpg"))
        .status()?
        .success();
    anyhow::ensure!(ok, "ffmpeg couldn't read frames");
    let mut out = Vec::new();
    for k in 1..=MAX_FRAMES {
        let src = dir.join(format!("f{k:05}.jpg"));
        if !src.exists() {
            break;
        }
        // Rename to the timestamp so the preview finds it from the hit's `loc`.
        let secs = (k - 1) * FRAME_EVERY_S;
        let dst = dir.join(format!("t{secs}.jpg"));
        std::fs::rename(&src, &dst)?;
        out.push(media_piece(path, mmss(secs), Part::Image(dst)));
    }
    Ok(out)
}

/// 30 s windows every 25 s, decoded to 16 kHz mono by ffmpeg.
fn audio(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args([
            "-t",
            &MAX_AUDIO_S.to_string(),
            "-vn",
            "-f",
            "f32le",
            "-ac",
            "1",
            "-ar",
            &AUDIO_RATE.to_string(),
            "-",
        ])
        .output()?;
    anyhow::ensure!(
        out.status.success() && !out.stdout.is_empty(),
        "ffmpeg couldn't decode audio"
    );
    let samples: Vec<f32> = out
        .stdout
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    Ok(audio_windows(&samples)
        .into_iter()
        .map(|(start, w)| media_piece(path, mmss(start), Part::Audio(w.to_vec())))
        .collect())
}

/// (start second, samples) windows; a short tail joins the window before it.
fn audio_windows(samples: &[f32]) -> Vec<(usize, &[f32])> {
    let (win, hop) = (AUDIO_WINDOW_S * AUDIO_RATE, AUDIO_HOP_S * AUDIO_RATE);
    let mut out = Vec::new();
    let mut start = 0;
    loop {
        let end = (start + win).min(samples.len());
        out.push((start / AUDIO_RATE, &samples[start..end]));
        if end == samples.len() || samples.len() - (start + hop) < hop / 2 {
            if end < samples.len() {
                let last = out.last_mut().unwrap();
                last.1 = &samples[start..];
            }
            break;
        }
        start += hop;
    }
    out
}

fn pptx(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let list = Command::new("unzip").arg("-Z1").arg(path).output()?;
    let mut slides: Vec<(usize, String)> = String::from_utf8_lossy(&list.stdout)
        .lines()
        .filter_map(|n| {
            let num = n.strip_prefix("ppt/slides/slide")?.strip_suffix(".xml")?;
            Some((num.parse().ok()?, n.to_string()))
        })
        .collect();
    slides.sort();
    let mut pieces = Vec::new();
    for (num, entry) in slides {
        let loc = format!("slide {num}");
        for mut p in chunk(&xml_text(&unzip(path, &entry)?), &loc) {
            p.loc = loc.clone();
            pieces.push(p);
        }
    }
    Ok(pieces)
}

fn unzip(path: &Path, entry: &str) -> anyhow::Result<String> {
    let out = Command::new("unzip")
        .arg("-p")
        .arg(path)
        .arg(entry)
        .output()?;
    anyhow::ensure!(out.status.success(), "unzip {entry} failed");
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Text content of OOXML/ODF XML: paragraph ends become newlines, tags drop.
pub fn xml_text(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len() / 4);
    let mut rest = xml;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        let Some(gt) = rest[lt..].find('>') else {
            break;
        };
        let tag = &rest[lt + 1..lt + gt];
        if matches!(
            tag,
            "/w:p" | "/a:p" | "/text:p" | "/text:h" | "/si" | "w:br/" | "w:tab/"
        ) {
            out.push('\n');
        }
        rest = &rest[lt + gt + 1..];
    }
    out.push_str(rest);
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_respect_size_and_line_numbers() {
        let text = (1..=400)
            .map(|i| format!("line number {i:04}"))
            .collect::<Vec<_>>()
            .join("\n");
        let pieces = chunk(&text, "L");
        assert!(pieces.len() > 1);
        assert!(pieces.iter().all(|p| p.text.len() <= CHUNK_CHARS + 1));
        assert_eq!(pieces[0].loc, "L1");
        let second_first_line = pieces[1].text.lines().next().unwrap();
        assert_eq!(
            format!(
                "line number {:04}",
                &pieces[1].loc[1..].parse::<usize>().unwrap()
            ),
            second_first_line
        );
    }

    #[test]
    fn long_lines_split_on_char_boundaries() {
        let pieces = chunk(&"é".repeat(2000), "L");
        assert_eq!(pieces.len(), 3);
    }

    #[test]
    fn xml_paragraphs_become_lines() {
        let xml = "<w:p><w:r><w:t>Hello &amp; welcome</w:t></w:r></w:p><w:p><w:t>Bye</w:t></w:p>";
        assert_eq!(xml_text(xml), "Hello & welcome\nBye\n");
    }

    #[test]
    fn audio_windows_overlap_and_absorb_the_tail() {
        let r = AUDIO_RATE;
        assert_eq!(
            audio_windows(&vec![0.; 10 * r]).len(),
            1,
            "short clip is one window"
        );
        let sixty = vec![0.; 60 * r];
        let w = audio_windows(&sixty);
        let starts: Vec<usize> = w.iter().map(|x| x.0).collect();
        assert_eq!(starts, [0, 25]);
        assert_eq!(w[1].1.len(), 35 * r, "the 5 s tail joins the last window");
        let seventy = vec![0.; 70 * r];
        let w = audio_windows(&seventy);
        assert_eq!(w.iter().map(|x| x.0).collect::<Vec<_>>(), [0, 25, 50]);
        assert_eq!(
            w.iter().map(|x| x.1.len()).sum::<usize>(),
            (30 + 30 + 20) * r
        );
    }

    #[test]
    fn timestamps_round_trip() {
        assert_eq!(mmss(754), "12:34");
        assert_eq!(parse_mmss("12:34"), Some(754));
        assert_eq!(parse_mmss("p3"), None);
    }

    #[test]
    fn secrets_are_skipped() {
        assert!(skip_file(Path::new("/h/.ssh/id_ed25519")));
        assert!(skip_file(Path::new("/h/certs/server.pem")));
        assert!(!skip_file(Path::new("/h/notes/plan.md")));
    }
}
