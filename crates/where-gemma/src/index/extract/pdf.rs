//! PDF through poppler: `pdftotext` for text, `pdftoppm` for page images.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::{
    DECODE_LIMIT, PROBE_LIMIT, Piece, RENDER_LIMIT, chunk, media_piece, render_once, run_tool,
    thumbs_dir,
};
use crate::index::embed::{self, Modality, Part};

const MAX_PAGE_IMAGES: usize = 200;

/// One `pdftotext` call; pages come back separated by form feeds. With image
/// support, every page is also rendered so charts, scans and diagrams are searchable.
pub fn pieces(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let out = run_tool(
        Command::new("pdftotext")
            .args(["-q", "-layout"])
            .arg(path)
            .arg("-"),
        DECODE_LIMIT,
    )?;
    anyhow::ensure!(out.status.success(), "pdftotext failed");
    let text = String::from_utf8_lossy(&out.stdout);
    let mut pieces: Vec<Piece> = text
        .split('\x0c')
        .enumerate()
        .flat_map(|(i, page)| chunk(page, &format!("p{}", i + 1)))
        .collect();
    if embed::supports(Modality::Image) {
        // Each page ends in a form feed, so this is the page count without a `pdfinfo` call.
        pieces.extend(pages(path, text.matches('\x0c').count())?);
    }
    Ok(pieces)
}

pub fn page_count(path: &Path) -> Option<u32> {
    let out = run_tool(Command::new("pdfinfo").arg(path), PROBE_LIMIT).ok()?;
    pages_line(&String::from_utf8_lossy(&out.stdout))
}

/// The `Pages:` line of `pdfinfo`.
fn pages_line(info: &str) -> Option<u32> {
    info.lines()
        .find_map(|l| l.strip_prefix("Pages:"))?
        .trim()
        .parse()
        .ok()
}

/// The first `n` pages as images, in one `pdftoppm` call.
fn pages(path: &Path, n: usize) -> anyhow::Result<Vec<Piece>> {
    let n = n.min(MAX_PAGE_IMAGES);
    if n == 0 {
        return Ok(Vec::new());
    }
    let dir = thumbs_dir(path);
    std::fs::create_dir_all(&dir)?;
    let mut cmd = Command::new("pdftoppm");
    cmd.args([
        "-q",
        "-png",
        "-scale-to",
        "1024",
        "-f",
        "1",
        "-l",
        &n.to_string(),
    ])
    .arg(path)
    .arg(dir.join("r"));
    let ok = run_tool(&mut cmd, RENDER_LIMIT)?.status.success();
    anyhow::ensure!(ok, "pdftoppm failed");
    // pdftoppm zero-pads to the page count's width (r-01.png); rename to what `render_page` expects.
    for entry in std::fs::read_dir(&dir)?.flatten() {
        let name = entry.file_name();
        let page = name.to_str().and_then(|n| {
            n.strip_prefix("r-")?
                .strip_suffix(".png")?
                .parse::<usize>()
                .ok()
        });
        if let Some(page) = page {
            std::fs::rename(entry.path(), dir.join(format!("p{page}.png")))?;
        }
    }
    Ok((1..=n)
        .filter_map(|p| {
            let png = dir.join(format!("p{p}.png"));
            png.exists()
                .then(|| media_piece(path, format!("p{p}"), Part::Image(png)))
        })
        .collect())
}

/// One page for the preview, cached next to the batch renders.
pub fn render_page(path: &Path, page: usize) -> anyhow::Result<PathBuf> {
    let out = thumbs_dir(path).join(format!("p{page}"));
    let png = out.with_extension("png");
    if !png.exists() {
        std::fs::create_dir_all(out.parent().unwrap())?;
        render_once(path, &out, || {
            let n = page.to_string();
            let mut cmd = Command::new("pdftoppm");
            cmd.args([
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
            .arg(&out);
            let res = run_tool(&mut cmd, PROBE_LIMIT);
            let ok = res.as_ref().is_ok_and(|o| o.status.success());
            if !ok {
                // A killed run can leave half a picture, which would then count as cached.
                let _ = std::fs::remove_file(&png);
            }
            res?;
            anyhow::ensure!(ok, "pdftoppm failed on page {page}");
            Ok(())
        })?;
    }
    Ok(png)
}

#[cfg(test)]
mod tests {
    #[test]
    fn page_count_comes_from_pdfinfo() {
        let info = "Title:  Pages: of a life\nPages:           12\nEncrypted: no\n";
        assert_eq!(super::pages_line(info), Some(12));
        assert_eq!(super::pages_line(""), None);
    }
}
