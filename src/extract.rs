//! Which files to index and how to cut them into embeddable pieces.

use std::path::Path;
use std::process::Command;

use crate::embed::{self, Modality};

/// A searchable slice of a file. `loc` says where it is: `L12`, `p3`, `slide 4`.
pub struct Piece {
    pub loc: String,
    pub text: String,
}

const CHUNK_CHARS: usize = 1500; // ~400 tokens, far under lily's 4096-token pack
const MAX_PIECES: usize = 2000;
const MAX_TEXT_BYTES: u64 = 8 << 20;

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
    !skip_file(path) && modality(path).is_some_and(embed::supports)
}

pub fn pieces(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let mut out = match ext(path).as_str() {
        "pdf" => pdf(path)?,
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
    fn secrets_are_skipped() {
        assert!(skip_file(Path::new("/h/.ssh/id_ed25519")));
        assert!(skip_file(Path::new("/h/certs/server.pem")));
        assert!(!skip_file(Path::new("/h/notes/plan.md")));
    }
}
