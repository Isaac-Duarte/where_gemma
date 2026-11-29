//! Semantic clipboard history: capture, local storage, background embedding, and display helpers.

pub mod store;
pub mod watch;

use anyhow::Result;

use crate::index::embed::{self, Embedder, Part};
use crate::ui::preview::short_date;

pub use store::{ClipHit, ClipKind, ClipboardStore};

const EMBED_TEXT_CHARS: usize = 1500;

/// Embeds up to `limit` unembedded clipboard rows via `embedder`, returning how many succeeded.
pub fn embed_pending(
    store: &ClipboardStore,
    embedder: &Embedder,
    include_images: bool,
    limit: usize,
) -> Result<usize> {
    let conn = store.conn()?;
    let pending = store.unembedded(&conn, include_images, limit)?;
    if pending.is_empty() {
        return Ok(0);
    }
    let mut ready_ids = Vec::with_capacity(pending.len());
    let mut inputs = Vec::with_capacity(pending.len());
    for hit in pending {
        match hit.kind {
            ClipKind::Text => {
                let body: String = hit.text.chars().take(EMBED_TEXT_CHARS).collect();
                ready_ids.push(hit.id);
                inputs.push(vec![Part::Text(embed::document_prompt("Clipboard", &body))]);
            }
            ClipKind::Image => {
                if let Some(path) = hit.image_path
                    && path.exists()
                {
                    ready_ids.push(hit.id);
                    inputs.push(vec![Part::Image(path)]);
                } else {
                    let _ = store.delete(&conn, hit.id);
                }
            }
        }
    }
    if inputs.is_empty() {
        return Ok(0);
    }
    let vecs = embedder.embed_parts(inputs)?;
    let mut count = 0;
    for (id, vec) in ready_ids.into_iter().zip(vecs) {
        store.set_vec(&conn, id, &vec)?;
        count += 1;
    }
    Ok(count)
}

/// First non-empty line for text copies, or dimensions label for images.
pub fn clip_title(hit: &ClipHit) -> String {
    match hit.kind {
        ClipKind::Image => match hit.dims {
            Some((w, h)) => format!("{w} × {h} image"),
            None => "Image".into(),
        },
        ClipKind::Text => hit
            .text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("Text")
            .to_string(),
    }
}

/// Relative elapsed time (`just now`, `3m ago`, `2h ago`, `3d ago`), else `short_date`.
pub fn relative_time(copied_at: i64, now: i64) -> String {
    let delta = now.saturating_sub(copied_at);
    if delta < 60 {
        "just now".into()
    } else if delta < 3_600 {
        format!("{}m ago", delta / 60)
    } else if delta < 86_400 {
        format!("{}h ago", delta / 3_600)
    } else if delta < 7 * 86_400 {
        format!("{}d ago", delta / 86_400)
    } else {
        short_date(copied_at, now)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{ClipHit, ClipKind, clip_title, relative_time};

    fn sample(kind: ClipKind, text: &str, dims: Option<(u32, u32)>) -> ClipHit {
        ClipHit {
            id: 1,
            key: PathBuf::from("clip://1"),
            kind,
            text: text.into(),
            image_path: None,
            dims,
            byte_len: 10,
            copied_at: 1_794_916_800,
            pinned: false,
            score: 0.0,
        }
    }

    #[test]
    fn clip_titles_and_relative_times_format_cleanly() {
        assert_eq!(
            clip_title(&sample(ClipKind::Text, "\n  hello world  \nsecond", None)),
            "hello world"
        );
        assert_eq!(
            clip_title(&sample(ClipKind::Image, "", Some((1920, 1080)))),
            "1920 × 1080 image"
        );
        assert_eq!(clip_title(&sample(ClipKind::Image, "", None)), "Image");

        let now = 1_794_916_800; // 2026-11-17
        assert_eq!(relative_time(now - 10, now), "just now");
        assert_eq!(relative_time(now - 5 * 60, now), "5m ago");
        assert_eq!(relative_time(now - 3 * 3_600, now), "3h ago");
        assert_eq!(relative_time(now - 2 * 86_400, now), "2d ago");
        assert_eq!(relative_time(now - 14 * 86_400, now), "Nov 3");
    }
}
