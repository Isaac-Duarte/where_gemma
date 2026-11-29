//! Which files to index and how to cut them into embeddable pieces.
//! Dispatch and shared helpers live here; each format family has its own module.

use std::ffi::CString;
use std::hash::{Hash as _, Hasher as _};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{LazyLock, mpsc};
use std::time::Duration;

use crate::index::embed::{self, Modality, Part};

mod mail;
mod markup;
mod media;
mod office;
mod pdf;

/// A searchable slice of a file. `loc` says where it is: `L12`, `p3`, `slide 4`, `01:30`.
/// `text` feeds keyword search and the preview; `media`, when set, is what gets embedded.
pub struct Piece {
    pub loc: String,
    pub text: String,
    pub media: Option<Part>,
}

/// A file that couldn't be read is tried again under a different one of these: the release, or
/// the revision after it. Bump that when a parser or tool change could make such a file succeed.
pub const PARSERS: &str = concat!(env!("CARGO_PKG_VERSION"), ".1");

const CHUNK_CHARS: usize = 1500; // ~400 tokens, far under lily's 4096-token pack
const MAX_PIECES: usize = 2000;
const MAX_TEXT_BYTES: u64 = 8 << 20;

// Deadlines for external tools, to catch hung ones: generous, as the indexer runs them at idle
// priority.
/// Header reads, and one page or frame for the preview.
const PROBE_LIMIT: Duration = Duration::from_secs(2 * 60);
/// A document's text, or a recording's audio.
const DECODE_LIMIT: Duration = Duration::from_secs(10 * 60);
/// Video frames (some containers decode every one) and page images.
const RENDER_LIMIT: Duration = Duration::from_secs(60 * 60);

/// `Command::output` with no stdin and a deadline: past `limit` the tool and whatever it started
/// are killed and reaped, and the error's kind is `TimedOut`. A tool killed by someone else, or
/// out of memory or disk, is an error too (`Interrupted`): none of that says the file is bad.
fn run_tool(cmd: &mut Command, limit: Duration) -> io::Result<Output> {
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own group: a wrapper script's children (antiword is one) must die with it, or
        // they hold the pipes open.
        .process_group(0)
        .spawn()?;
    let group = child.id() as libc::pid_t;
    let (done, finished) = mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        let late = finished.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout);
        if late {
            // SAFETY: only sends a signal; the group id stays taken while any member lives.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        late
    });
    // Drains both pipes while it waits, then reaps.
    let out = child.wait_with_output();
    drop(done);
    let tool = cmd.get_program().to_string_lossy();
    if watchdog.join().unwrap_or(false) {
        let why = format!("{tool} killed after {} s", limit.as_secs());
        return Err(io::Error::new(io::ErrorKind::TimedOut, why));
    }
    let out = out?;
    // Crashes (SIGSEGV, SIGABRT) are left out: those are the input's doing.
    let killed = matches!(
        out.status.signal(),
        Some(libc::SIGHUP | libc::SIGINT | libc::SIGQUIT | libc::SIGKILL | libc::SIGTERM)
    );
    let said = String::from_utf8_lossy(&out.stderr);
    let starved = !out.status.success()
        && [
            "Cannot allocate memory",
            "Out of memory",
            "No space left on device",
        ]
        .iter()
        .any(|s| said.contains(s));
    if killed || starved {
        let why = format!("{tool} was cut short ({})", out.status);
        return Err(io::Error::new(io::ErrorKind::Interrupted, why));
    }
    Ok(out)
}

/// Whether trying again would fail the same way, so the failure is worth remembering. Not when
/// the machine is why: a missing tool or one cut short, a disk or permission error.
pub fn lasting(e: &anyhow::Error) -> bool {
    use io::ErrorKind::{InvalidData, InvalidInput, UnexpectedEof};
    // The other I/O errors are about getting at the data; these are about what is in it.
    let machine = e.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|e| !matches!(e.kind(), InvalidData | InvalidInput | UnexpectedEof))
    });
    // lily's ffmpeg fallback reports its own deadline only in words.
    !machine
        && !e.is::<embed::ModelFailed>()
        && !format!("{e:#}").contains("killed after")
        && disk_has_room()
}

/// A full disk makes tools fail in any words, or succeed with half a file.
fn disk_has_room() -> bool {
    let cache = cache_dir();
    let Some(dir) = cache.ancestors().find(|d| d.exists()) else {
        return true;
    };
    let Ok(dir) = CString::new(dir.as_os_str().as_bytes()) else {
        return true;
    };
    // SAFETY: `statvfs` fills the plain struct it is handed, from a NUL-terminated path.
    let mut fs: libc::statvfs = unsafe { std::mem::zeroed() };
    let failed = unsafe { libc::statvfs(dir.as_ptr(), &mut fs) } != 0;
    failed || fs.f_bavail.saturating_mul(fs.f_frsize) > 64 << 20
}

/// Makes `out` in the cache from `source` with `render`, unless that already failed for good: the
/// tool isn't run again until the file (`thumbs_dir` goes by its mtime) or the parsers change.
fn render_once(
    source: &Path,
    out: &Path,
    render: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let failed = out.with_extension(format!("failed-{PARSERS}"));
    anyhow::ensure!(!failed.exists(), "it couldn't be rendered before");
    // A file that can't be opened would only make the tool fail in words.
    std::fs::File::open(source)?;
    let res = render();
    if res.as_ref().is_err_and(lasting) {
        let _ = std::fs::write(failed, "");
    }
    res
}

const CODE: &[&str] = &[
    "rs", "py", "js", "mjs", "ts", "tsx", "jsx", "go", "c", "h", "cc", "cpp", "hpp", "java", "kt",
    "kts", "swift", "rb", "php", "cs", "lua", "zig", "sh", "bash", "zsh", "fish", "sql", "vue",
    "svelte", "scala", "hs", "ml", "ex", "exs", "dart", "glsl", "wgsl", "cmake", "nix", "m", "mm",
    "r", "jl", "pl", "ps1", "tf", "proto", "gradle",
];
const CODE_NAMES: &[&str] = &["Makefile", "Dockerfile"];
/// Read as is.
const TEXT: &[&str] = &[
    "txt", "md", "markdown", "rst", "org", "adoc", "tex", "bib", "sty", "cls", "csv", "tsv", "log",
    "json", "yaml", "yml", "toml", "ini", "xml", "gpx", "kml", "srt", "vtt", "ass", "ssa", "vcf",
    "ics", "desktop", "url",
];
/// Text through a format-specific extractor.
const DOCS: &[&str] = &[
    "pdf", "docx", "pptx", "odt", "odp", "xlsx", "xlsm", "xlsb", "xls", "ods", "epub", "zip",
    "html", "htm", "xhtml", "svg", "fb2", "rtf", "ipynb", "eml", "mbox",
];
const SHEETS: &[&str] = &["xlsx", "xlsm", "xlsb", "xls", "ods"];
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
        || path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| CODE_NAMES.contains(&n))
}

/// Source files, and everything inside a git repository, go in the `code:` index.
pub fn in_code_index(path: &Path) -> bool {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    is_code(path) || in_repo(path, home.as_deref())
}

/// Stops at `home`: a dotfiles repository there must not swallow every file.
// shortcut: `git init` around already-indexed files takes effect at the next app start.
fn in_repo(path: &Path, home: Option<&Path>) -> bool {
    path.ancestors()
        .skip(1)
        .take_while(|dir| Some(*dir) != home)
        .any(|dir| dir.join(".git").exists())
}

/// Indexed as is, so an `L<n>` loc is a line of the file itself.
pub fn is_plain_text(path: &Path) -> bool {
    is_code(path) || TEXT.contains(&ext(path).as_str())
}

pub fn modality(path: &Path) -> Option<Modality> {
    let e = ext(path);
    let e = e.as_str();
    if is_code(path) || TEXT.contains(&e) || DOCS.contains(&e) || legacy_tool(e).is_some() {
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

/// The CLI that reads a legacy Office binary, if it's installed; without it the format is skipped.
fn legacy_tool(e: &str) -> Option<&'static str> {
    static HAVE: LazyLock<(bool, bool)> =
        LazyLock::new(|| (on_path("antiword"), on_path("catppt")));
    match e {
        "doc" if HAVE.0 => Some("antiword"),
        "ppt" if HAVE.1 => Some("catppt"),
        _ => None,
    }
}

pub fn on_path(tool: impl AsRef<Path>) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(&tool).is_file()))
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

/// Whether this file can be indexed now. Every known format has a text path (media
/// through its metadata), so text support is enough; `wanted_mask` re-indexes media
/// when the projector beside the model appears or goes away.
pub fn indexable(path: &Path) -> bool {
    !skip_file(path) && modality(path).is_some()
}

/// Whether indexing this file means media work (page renders, frames, audio decode),
/// which the battery policy defers to AC power: any wanted modality beyond text.
pub fn heavy(path: &Path) -> bool {
    wanted_mask(path) & !embed::supported_mask(&[Modality::Text]) != 0
}

/// The supported modalities this file would be indexed with; a change means re-index.
pub fn wanted_mask(path: &Path) -> i64 {
    use Modality::{Audio, Image, Text};
    let e = ext(path);
    let e = e.as_str();
    embed::supported_mask(match e {
        "pdf" => &[Text, Image],
        _ if IMAGE.contains(&e) && media::decodable(path) => &[Text, Image],
        _ if IMAGE.contains(&e) => &[Text],
        _ if AUDIO.contains(&e) => &[Text, Audio],
        _ if VIDEO.contains(&e) => &[Text, Image, Audio],
        _ => &[],
    })
}

pub fn pieces(path: &Path) -> anyhow::Result<Vec<Piece>> {
    // Stands in for a parser that panics on a bad file.
    #[cfg(test)]
    assert!(!path.ends_with("panics.txt"), "test panic");
    let e = ext(path);
    let e = e.as_str();
    let mut out = match e {
        "pdf" => pdf::pieces(path)?,
        _ if IMAGE.contains(&e) => media::image(path),
        _ if AUDIO.contains(&e) => media::audio_file(path)?,
        _ if VIDEO.contains(&e) => media::video(path)?,
        _ if SHEETS.contains(&e) => office::sheets(path)?,
        "docx" => office::docx(path)?,
        "pptx" => office::pptx(path)?,
        "odt" => office::odf(path, false)?,
        "odp" => office::odf(path, true)?,
        "epub" => office::epub(path)?,
        "zip" => office::zip_names(path)?,
        "html" | "htm" | "xhtml" | "svg" | "fb2" => {
            chunk(&markup::html_text(&read_text(path)?), "L")
        }
        "rtf" => markup::rtf(path)?,
        "ipynb" => markup::ipynb(path)?,
        "eml" => mail::eml(path)?,
        "mbox" => mail::mbox(path)?,
        _ => match legacy_tool(e) {
            Some(tool) => office::legacy(tool, path)?,
            None => chunk(&read_text(path)?, "L"),
        },
    };
    out.truncate(MAX_PIECES);
    Ok(out)
}

/// The whole file, refusing anything over `max` bytes.
fn read_capped(path: &Path, max: u64) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(std::fs::metadata(path)?.len() <= max, "too large");
    Ok(std::fs::read(path)?)
}

/// A text file as UTF-8 (lossy), refusing binaries and anything over `MAX_TEXT_BYTES`.
fn read_text(path: &Path) -> anyhow::Result<String> {
    let bytes = read_capped(path, MAX_TEXT_BYTES)?;
    anyhow::ensure!(!bytes[..bytes.len().min(8192)].contains(&0), "binary");
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Splits on line boundaries into pieces of at most `CHUNK_CHARS` chars.
/// With `loc_prefix` "L", `loc` is the first line number of the piece; any other
/// prefix (a page, slide, sheet or chapter) is every piece's `loc`.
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

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn media_piece(path: &Path, loc: String, part: Part) -> Piece {
    Piece {
        loc,
        text: file_name(path),
        media: Some(part),
    }
}

pub fn mmss(secs: usize) -> String {
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

pub fn parse_mmss(loc: &str) -> Option<usize> {
    let (m, s) = loc.split_once(':')?;
    m.parse::<usize>()
        .ok()?
        .checked_mul(60)?
        .checked_add(s.parse().ok()?)
}

/// Per-file cache for page renders and video frames, keyed by path and mtime.
pub fn thumbs_dir(path: &Path) -> PathBuf {
    let mut h = std::hash::DefaultHasher::new();
    path.hash(&mut h);
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .hash(&mut h);
    cache_dir().join(format!("where-gemma/thumbs/{:016x}", h.finish()))
}

fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache")
        })
}

/// The image the preview shows for a hit, if it has one: the image itself, a
/// rendered PDF page, or a video frame. Renders into the cache when missing. A hit with no
/// place of its own (a name match) shows the first page or frame.
pub fn preview_image(path: &Path, loc: &str) -> Option<PathBuf> {
    let e = ext(path);
    if IMAGE.contains(&e.as_str()) {
        return media::decodable(path).then(|| path.into());
    }
    if e == "pdf" {
        let page = loc.strip_prefix('p').and_then(|n| n.parse().ok());
        return pdf::render_page(path, page.unwrap_or(1)).ok();
    }
    if VIDEO.contains(&e.as_str()) {
        return media::render_frame(path, parse_mmss(loc).unwrap_or(0)).ok();
    }
    None
}

/// What the preview says about a file beyond its date and size. Read from headers when a
/// result is looked at, not stored in the index. Blocks.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Facts {
    pub pages: Option<u32>,
    pub pixels: Option<(u32, u32)>,
    pub secs: Option<usize>,
}

pub fn facts(path: &Path) -> Facts {
    let e = ext(path);
    let e = e.as_str();
    Facts {
        pages: (e == "pdf").then(|| pdf::page_count(path)).flatten(),
        pixels: IMAGE
            .contains(&e)
            .then(|| image::image_dimensions(path).ok())
            .flatten(),
        secs: (AUDIO.contains(&e) || VIDEO.contains(&e))
            .then(|| media::duration(path))
            .flatten(),
    }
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
                pieces[1].loc[1..].parse::<usize>().unwrap()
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
    fn timestamps_round_trip() {
        assert_eq!(mmss(754), "12:34");
        assert_eq!(parse_mmss("12:34"), Some(754));
        assert_eq!(parse_mmss("p3"), None);
    }

    #[test]
    fn a_hung_tool_is_killed_at_the_deadline_and_a_chatty_one_drained() {
        let sh = |script: &str, limit| run_tool(Command::new("sh").args(["-c", script]), limit);
        let start = std::time::Instant::now();
        // The shell's own child holds the pipes, as under a wrapper script.
        let hung = sh("sleep 30 & wait", Duration::from_millis(200)).unwrap_err();
        assert_eq!(hung.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(10));
        // `cat` ends at once on an empty stdin; then more than a pipe holds, on both.
        let chatty = "cat; head -c 1000000 /dev/zero; head -c 1000000 /dev/zero >&2";
        let out = sh(chatty, Duration::from_secs(60)).unwrap();
        assert_eq!((out.stdout.len(), out.stderr.len()), (1_000_000, 1_000_000));
    }

    #[test]
    fn a_tool_cut_short_is_not_the_files_fault() {
        let sh = |script: &str| {
            run_tool(
                Command::new("sh").args(["-c", script]),
                Duration::from_secs(60),
            )
        };
        for script in [
            "kill -TERM $$",
            "kill -KILL $$",
            "echo 'x: Cannot allocate memory' >&2; exit 1",
            "echo 'x: No space left on device' >&2; exit 1",
        ] {
            let err = sh(script).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Interrupted, "{script}");
            assert!(!lasting(&err.into()), "{script}");
        }
        // A tool that fails or crashes on its input says so itself.
        for script in ["exit 1", "kill -SEGV $$"] {
            assert!(!sh(script).unwrap().status.success(), "{script}");
        }
        for kind in [
            io::ErrorKind::NotFound,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::TimedOut,
            io::ErrorKind::Other,
        ] {
            let wrapped = anyhow::Error::new(io::Error::from(kind)).context("reading");
            assert!(!lasting(&wrapped), "{kind:?}");
        }
        assert!(!lasting(&anyhow::anyhow!(
            "image decode was killed after 60 s"
        )));
        assert!(lasting(&anyhow::anyhow!("too large")));
        assert!(lasting(
            &io::Error::from(io::ErrorKind::UnexpectedEof).into()
        ));
    }

    #[test]
    fn a_render_that_failed_is_not_run_again() {
        let dir = std::env::temp_dir().join(format!("wg-render-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("clip.mp4");
        std::fs::write(&source, "x").unwrap();
        let mut runs = 0;
        let mut render = |out: &str, from: &Path, err: fn() -> anyhow::Error| {
            let res = render_once(from, &dir.join(out), || {
                runs += 1;
                Err(err())
            });
            assert!(res.is_err());
            runs
        };
        let no_decoder = || anyhow::anyhow!("no decoder");
        let no_tool = || io::Error::from(io::ErrorKind::NotFound).into();
        assert_eq!(render("t0.jpg", &source, no_decoder), 1);
        assert_eq!(render("t0.jpg", &source, no_decoder), 1);
        // Each picture is its own, and a missing tool or file isn't remembered.
        assert_eq!(render("t10.jpg", &source, no_tool), 2);
        assert_eq!(render("t10.jpg", &source, no_tool), 3);
        assert_eq!(render("t20.jpg", &dir.join("gone.mp4"), no_decoder), 3);
        assert_eq!(render("t20.jpg", &source, no_decoder), 4);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn secrets_are_skipped() {
        assert!(skip_file(Path::new("/h/.ssh/id_ed25519")));
        assert!(skip_file(Path::new("/h/certs/server.pem")));
        assert!(!skip_file(Path::new("/h/notes/plan.md")));
    }

    #[test]
    fn media_is_indexable_by_metadata_but_not_heavy_without_a_projector() {
        for f in ["a.jpg", "a.mp3", "a.mkv", "a.pdf", "a.docx", "Makefile"] {
            assert!(indexable(Path::new(f)), "{f}");
        }
        assert!(!indexable(Path::new("a.exe")));
        // Tests spawn no embedder, so there is no projector: media gets only the text bit.
        let text = embed::supported_mask(&[Modality::Text]);
        assert_eq!(wanted_mask(Path::new("a.jpg")), text);
        assert_eq!(wanted_mask(Path::new("a.heic")), text);
        assert_eq!(wanted_mask(Path::new("a.docx")), 0);
        assert!(!heavy(Path::new("a.mkv")) && !heavy(Path::new("a.pdf")));
    }

    #[test]
    fn files_inside_a_repository_are_code_but_a_home_repository_is_ignored() {
        let home = std::env::temp_dir().join(format!("wg-repo-{}", std::process::id()));
        let repo = home.join("code/app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(home.join(".git")).unwrap();
        assert!(super::in_repo(&repo.join("docs/README.md"), Some(&home)));
        assert!(!super::in_repo(
            &home.join("Documents/tax.pdf"),
            Some(&home)
        ));
        std::fs::remove_dir_all(&home).unwrap();
    }
}
