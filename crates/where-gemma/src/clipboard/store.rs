//! Local semantic clipboard history SQLite database and image cache.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use anyhow::Result;
use image::{ImageDecoder as _, ImageFormat};
use lily::embeddinggemma2::media::ImageLimits;
use rusqlite::{Connection, OptionalExtension as _, params};

use crate::index::embed::{DIMS, Identity};
use crate::index::filter::Filter;
use crate::index::schema::{self, Migration};
use crate::index::store::{dot, from_blob, to_blob};

pub const MAX_ENTRIES: usize = 500;
pub const MAX_TEXT_BYTES: usize = 256 * 1024;
pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

const KEYWORD_BOOST: f32 = 0.08;
const SUBSTRING_BOOST: f32 = 0.06;
const UNEMBEDDED_BASE: f32 = 0.05;

const SELECT_COLS: &str = "id, kind, text, image_path, width, height, byte_len, copied_at, pinned";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS entries(
  id INTEGER PRIMARY KEY,
  hash TEXT UNIQUE NOT NULL,
  kind TEXT NOT NULL,
  text TEXT NOT NULL,
  image_path TEXT,
  width INTEGER,
  height INTEGER,
  byte_len INTEGER NOT NULL,
  copied_at INTEGER NOT NULL,
  pinned INTEGER NOT NULL DEFAULT 0,
  vec BLOB
);
CREATE INDEX IF NOT EXISTS entries_copied ON entries(copied_at DESC);
CREATE VIRTUAL TABLE IF NOT EXISTS entries_fts USING fts5(text, content='entries', content_rowid='id');
CREATE TRIGGER IF NOT EXISTS entries_ai AFTER INSERT ON entries BEGIN
  INSERT INTO entries_fts(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER IF NOT EXISTS entries_ad AFTER DELETE ON entries BEGIN
  INSERT INTO entries_fts(entries_fts, rowid, text) VALUES ('delete', old.id, old.text);
END;
CREATE TRIGGER IF NOT EXISTS entries_au AFTER UPDATE OF text ON entries BEGIN
  INSERT INTO entries_fts(entries_fts, rowid, text) VALUES ('delete', old.id, old.text);
  INSERT INTO entries_fts(rowid, text) VALUES (new.id, new.text);
END;
";

const MIGRATIONS: [Migration; 2] = [
    // The schema from before it had versions.
    |conn| Ok(conn.execute_batch(SCHEMA)?),
    |conn| Ok(conn.execute_batch("CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL)")?),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipKind {
    Text,
    Image,
}

impl ClipKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s {
            "image" => Self::Image,
            _ => Self::Text,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "Text",
            Self::Image => "Image",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ClipHit {
    pub id: i64,
    pub key: PathBuf,
    pub kind: ClipKind,
    pub text: String,
    pub image_path: Option<PathBuf>,
    pub dims: Option<(u32, u32)>,
    pub byte_len: u64,
    pub copied_at: i64,
    pub pinned: bool,
    pub score: f32,
}

#[derive(Default)]
struct Mem {
    ids: Vec<i64>,
    /// Full normalized `DIMS` vector per row in `ids`.
    vecs: Vec<f32>,
}

impl Mem {
    fn set(&mut self, id: i64, vec: &[f32]) {
        debug_assert_eq!(vec.len(), DIMS);
        if let Some(pos) = self.ids.iter().position(|&x| x == id) {
            let start = pos * DIMS;
            self.vecs[start..start + DIMS].copy_from_slice(vec);
        } else {
            self.ids.push(id);
            self.vecs.extend_from_slice(vec);
        }
    }

    fn forget(&mut self, removed: &HashSet<i64>) {
        if removed.is_empty() {
            return;
        }
        let mut keep = 0;
        for i in 0..self.ids.len() {
            if !removed.contains(&self.ids[i]) {
                self.ids[keep] = self.ids[i];
                self.vecs.copy_within(i * DIMS..(i + 1) * DIMS, keep * DIMS);
                keep += 1;
            }
        }
        self.ids.truncate(keep);
        self.vecs.truncate(keep * DIMS);
    }
}

pub struct ClipboardStore {
    db_path: PathBuf,
    images_dir: PathBuf,
    mem: RwLock<Mem>,
    /// The model this process embeds with, if it could be identified.
    pub model: Option<Identity>,
}

impl ClipboardStore {
    pub fn open(db_path: &Path, images_dir: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::create_dir_all(images_dir)?;
        std::fs::set_permissions(images_dir, std::fs::Permissions::from_mode(0o700))?;
        if !db_path.exists() {
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(db_path)?;
        } else {
            std::fs::set_permissions(db_path, std::fs::Permissions::from_mode(0o600))?;
        }
        let store = Self {
            db_path: db_path.to_path_buf(),
            images_dir: images_dir.to_path_buf(),
            mem: RwLock::default(),
            model: None,
        };
        let mut conn = store.conn()?;
        schema::migrate(&mut conn, db_path, &MIGRATIONS)?;
        let mut mem = Mem::default();
        let mut stmt = conn.prepare("SELECT id, vec FROM entries WHERE vec IS NOT NULL")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let blob: Vec<u8> = r.get(1)?;
            let vec = from_blob(&blob);
            if vec.len() == DIMS {
                mem.ids.push(id);
                mem.vecs.extend(vec);
            }
        }
        drop(rows);
        drop(stmt);
        *store.mem.write().unwrap() = mem;
        Ok(store)
    }

    pub fn conn(&self) -> Result<Connection> {
        let conn = Connection::open(&self.db_path)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        Ok(conn)
    }

    /// As `Store::adopt_model`: entries another model embedded are queued to be embedded again.
    pub fn adopt_model(&self) -> Result<()> {
        let Some(model) = &self.model else {
            return Ok(());
        };
        if schema::adopt(&mut self.conn()?, model, "UPDATE entries SET vec = NULL")? {
            *self.mem.write().unwrap() = Mem::default();
        }
        Ok(())
    }

    /// Inserts or bumps a copied text string. Returns `(id, needs_embed)`.
    pub fn put_text(&self, conn: &Connection, text: &str, now: i64) -> Result<Option<(i64, bool)>> {
        if text.trim().is_empty() || text.len() > MAX_TEXT_BYTES || looks_like_secret(text) {
            return Ok(None);
        }
        let hash = sha256_hex(b"text:", text.as_bytes());
        self.upsert_entry(
            conn,
            &hash,
            ClipKind::Text,
            text,
            None,
            None,
            text.len() as i64,
            now,
        )
    }

    /// Decodes/normalizes a copied image as PNG, persists it, and inserts/bumps it. Returns `(id, needs_embed)`.
    pub fn put_image(
        &self,
        conn: &Connection,
        raw_bytes: &[u8],
        now: i64,
    ) -> Result<Option<(i64, bool)>> {
        if raw_bytes.is_empty() || raw_bytes.len() > MAX_IMAGE_BYTES {
            return Ok(None);
        }
        let Some((png_bytes, dims)) = normalize_png(raw_bytes)? else {
            return Ok(None);
        };
        let hash = sha256_hex(b"image:", &png_bytes);
        let img_path = self.images_dir.join(format!("{hash}.png"));
        if !img_path.exists() {
            write_private_atomic(&img_path, &png_bytes)?;
        }
        let img_str = img_path.to_string_lossy().into_owned();
        self.upsert_entry(
            conn,
            &hash,
            ClipKind::Image,
            "",
            Some(&img_str),
            Some(dims),
            png_bytes.len() as i64,
            now,
        )
    }

    #[expect(clippy::too_many_arguments)]
    fn upsert_entry(
        &self,
        conn: &Connection,
        hash: &str,
        kind: ClipKind,
        text: &str,
        image_path: Option<&str>,
        dims: Option<(u32, u32)>,
        byte_len: i64,
        now: i64,
    ) -> Result<Option<(i64, bool)>> {
        let newest: Option<(i64, String, bool)> = conn
            .query_row(
                "SELECT id, hash, vec IS NULL FROM entries ORDER BY copied_at DESC, id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((id, top_hash, vec_missing)) = newest
            && top_hash == hash
        {
            return Ok(Some((id, vec_missing)));
        }

        let existing: Option<(i64, bool)> = conn
            .query_row(
                "SELECT id, vec IS NULL FROM entries WHERE hash = ?1",
                [hash],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((id, vec_missing)) = existing {
            conn.execute(
                "UPDATE entries SET copied_at = ?1, image_path = COALESCE(?2, image_path) WHERE id = ?3",
                params![now, image_path, id],
            )?;
            return Ok(Some((id, vec_missing)));
        }

        conn.execute(
            "INSERT INTO entries(hash, kind, text, image_path, width, height, byte_len, copied_at, pinned, vec)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, NULL)",
            params![
                hash,
                kind.as_str(),
                text,
                image_path,
                dims.map(|(w, _)| i64::from(w)),
                dims.map(|(_, h)| i64::from(h)),
                byte_len,
                now
            ],
        )?;
        let id = conn.last_insert_rowid();
        self.prune_excess(conn)?;
        Ok(Some((id, true)))
    }

    fn prune_excess(&self, conn: &Connection) -> Result<()> {
        let total: usize = conn.query_row("SELECT COUNT(*) FROM entries", [], |r| r.get(0))?;
        let excess = total.saturating_sub(MAX_ENTRIES);
        if excess == 0 {
            return Ok(());
        }
        let mut stmt = conn.prepare(
            "SELECT id, image_path FROM entries WHERE pinned = 0 ORDER BY copied_at ASC, id ASC LIMIT ?1",
        )?;
        let victims: Vec<(i64, Option<String>)> = stmt
            .query_map([excess as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);
        let mut removed_ids = HashSet::with_capacity(victims.len());
        for (id, path) in victims {
            conn.execute("DELETE FROM entries WHERE id = ?1", [id])?;
            if let Some(p) = path {
                let _ = std::fs::remove_file(p);
            }
            removed_ids.insert(id);
        }
        self.mem.write().unwrap().forget(&removed_ids);
        Ok(())
    }

    /// Returns unembedded entries newest-first, skipping images when `include_images` is false.
    pub fn unembedded(
        &self,
        conn: &Connection,
        include_images: bool,
        limit: usize,
    ) -> Result<Vec<ClipHit>> {
        let sql = if include_images {
            format!(
                "SELECT {SELECT_COLS} FROM entries WHERE vec IS NULL ORDER BY copied_at DESC, id DESC LIMIT ?1"
            )
        } else {
            format!(
                "SELECT {SELECT_COLS} FROM entries WHERE vec IS NULL AND kind = 'text' ORDER BY copied_at DESC, id DESC LIMIT ?1"
            )
        };
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map([limit as i64], row_to_hit)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn set_vec(&self, conn: &Connection, id: i64, vec: &[f32]) -> Result<()> {
        schema::same_model(conn, self.model.as_ref())?;
        let changed = conn.execute(
            "UPDATE entries SET vec = ?1 WHERE id = ?2",
            params![to_blob(vec), id],
        )?;
        if changed > 0 && vec.len() == DIMS {
            self.mem.write().unwrap().set(id, vec);
        }
        Ok(())
    }

    pub fn recent(&self, conn: &Connection, filter: &Filter, k: usize) -> Result<Vec<ClipHit>> {
        let sql = format!(
            "SELECT {SELECT_COLS} FROM entries ORDER BY pinned DESC, copied_at DESC, id DESC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let hit = row_to_hit(r)?;
            if matches_filter(&hit, filter) {
                out.push(hit);
                if out.len() >= k {
                    break;
                }
            }
        }
        Ok(out)
    }

    pub fn quick(
        &self,
        conn: &Connection,
        query: &str,
        filter: &Filter,
        k: usize,
    ) -> Result<Vec<ClipHit>> {
        let mut seen = HashSet::new();
        let mut ids = Vec::new();
        for id in fts_ids(conn, query, true)? {
            if seen.insert(id) {
                ids.push(id);
            }
        }
        for id in substring_ids(conn, query)? {
            if seen.insert(id) {
                ids.push(id);
            }
        }
        let sql = format!("SELECT {SELECT_COLS} FROM entries WHERE id = ?1");
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut out = Vec::new();
        for id in ids {
            let Ok(hit) = stmt.query_row([id], row_to_hit) else {
                continue;
            };
            if matches_filter(&hit, filter) {
                out.push(hit);
                if out.len() >= k {
                    break;
                }
            }
        }
        Ok(out)
    }

    pub fn search(
        &self,
        conn: &Connection,
        query_vec: &[f32],
        words: &str,
        filter: &Filter,
        k: usize,
    ) -> Result<Vec<ClipHit>> {
        schema::same_model(conn, self.model.as_ref())?;
        let fts_hits: HashSet<i64> = fts_ids(conn, words, false)?.into_iter().collect();
        let sub_hits: HashSet<i64> = substring_ids(conn, words)?.into_iter().collect();

        let mut cos_by_id: HashMap<i64, f32> = HashMap::new();
        {
            let mem = self.mem.read().unwrap();
            for (id, vec) in mem.ids.iter().zip(mem.vecs.as_chunks::<DIMS>().0.iter()) {
                cos_by_id.insert(*id, dot(query_vec, vec));
            }
        }

        let mut cand_ids: HashSet<i64> = cos_by_id.keys().copied().collect();
        cand_ids.extend(&fts_hits);
        cand_ids.extend(&sub_hits);

        let mut scored: Vec<(f32, i64)> = cand_ids
            .into_iter()
            .filter_map(|id| {
                let in_fts = fts_hits.contains(&id);
                let in_sub = sub_hits.contains(&id);
                let mut boost = 0.0;
                if in_fts {
                    boost += KEYWORD_BOOST;
                }
                if in_sub {
                    boost += SUBSTRING_BOOST;
                }
                let base = cos_by_id
                    .get(&id)
                    .copied()
                    .or_else(|| (in_fts || in_sub).then_some(UNEMBEDDED_BASE))?;
                Some((base + boost, id))
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

        let sql = format!("SELECT {SELECT_COLS} FROM entries WHERE id = ?1");
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut out: Vec<ClipHit> = Vec::new();
        let mut cutoff: Option<f32> = None;
        for (score, id) in scored {
            if let Some(min_score) = cutoff
                && score < min_score
            {
                break;
            }
            let Ok(mut hit) = stmt.query_row([id], row_to_hit) else {
                continue;
            };
            if !matches_filter(&hit, filter) {
                continue;
            }
            hit.score = score;
            out.push(hit);
            if k > 0 && out.len() >= k && cutoff.is_none() {
                cutoff = Some(score);
            }
        }
        out.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.copied_at.cmp(&a.copied_at))
                .then_with(|| b.id.cmp(&a.id))
        });
        out.truncate(k);
        Ok(out)
    }

    pub fn toggle_pin(&self, conn: &Connection, id: i64) -> Result<bool> {
        let now_pinned: Option<bool> = conn
            .query_row("SELECT pinned FROM entries WHERE id = ?1", [id], |r| {
                Ok(r.get::<_, i64>(0)? == 0)
            })
            .optional()?;
        let Some(pinned) = now_pinned else {
            return Ok(false);
        };
        conn.execute(
            "UPDATE entries SET pinned = ?1 WHERE id = ?2",
            params![i64::from(pinned), id],
        )?;
        Ok(pinned)
    }

    pub fn delete(&self, conn: &Connection, id: i64) -> Result<()> {
        let path: Option<String> = conn
            .query_row("SELECT image_path FROM entries WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?
            .flatten();
        conn.execute("DELETE FROM entries WHERE id = ?1", [id])?;
        if let Some(p) = path {
            let _ = std::fs::remove_file(p);
        }
        let mut set = HashSet::new();
        set.insert(id);
        self.mem.write().unwrap().forget(&set);
        Ok(())
    }

    pub fn clear(&self, conn: &Connection, include_pinned: bool) -> Result<usize> {
        let where_clause = if include_pinned {
            ""
        } else {
            " WHERE pinned = 0"
        };
        let mut stmt =
            conn.prepare(&format!("SELECT id, image_path FROM entries{where_clause}"))?;
        let victims: Vec<(i64, Option<String>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);
        let removed = victims.len();
        conn.execute(&format!("DELETE FROM entries{where_clause}"), [])?;
        let mut ids = HashSet::with_capacity(removed);
        for (id, path) in victims {
            if let Some(p) = path {
                let _ = std::fs::remove_file(p);
            }
            ids.insert(id);
        }
        self.mem.write().unwrap().forget(&ids);
        Ok(removed)
    }
}

fn row_to_hit(r: &rusqlite::Row<'_>) -> rusqlite::Result<ClipHit> {
    let id: i64 = r.get(0)?;
    let kind = ClipKind::from_db(&r.get::<_, String>(1)?);
    let text: String = r.get(2)?;
    let image_path: Option<PathBuf> = r.get::<_, Option<String>>(3)?.map(PathBuf::from);
    let w: Option<i64> = r.get(4)?;
    let h: Option<i64> = r.get(5)?;
    let dims = w
        .zip(h)
        .and_then(|(w, h)| Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?)));
    let byte_len = r.get::<_, i64>(6)?.max(0) as u64;
    let copied_at: i64 = r.get(7)?;
    let pinned = r.get::<_, i64>(8)? != 0;
    Ok(ClipHit {
        id,
        key: PathBuf::from(format!("clip://{id}")),
        kind,
        text,
        image_path,
        dims,
        byte_len,
        copied_at,
        pinned,
        score: 0.0,
    })
}

fn kind_of_type_token(ext: &str) -> Option<ClipKind> {
    match ext {
        "image" | "img" | "png" | "screenshot" => Some(ClipKind::Image),
        "text" | "txt" => Some(ClipKind::Text),
        _ => None,
    }
}

pub fn matches_filter(hit: &ClipHit, filter: &Filter) -> bool {
    if let Some(after) = filter.after
        && hit.copied_at < after
    {
        return false;
    }
    if let Some(before) = filter.before
        && hit.copied_at >= before
    {
        return false;
    }
    if !filter.exts.is_empty()
        && !filter
            .exts
            .iter()
            .any(|e| kind_of_type_token(e) == Some(hit.kind))
    {
        return false;
    }
    if !filter.not_exts.is_empty()
        && filter
            .not_exts
            .iter()
            .any(|e| kind_of_type_token(e) == Some(hit.kind))
    {
        return false;
    }
    if !filter.paths.is_empty() || !filter.not_paths.is_empty() {
        let lower = hit.text.to_lowercase();
        if !filter.paths.iter().all(|sub| lower.contains(sub.as_str())) {
            return false;
        }
        if filter
            .not_paths
            .iter()
            .any(|sub| lower.contains(sub.as_str()))
        {
            return false;
        }
    }
    true
}

fn fts_ids(conn: &Connection, words: &str, prefix: bool) -> Result<Vec<i64>> {
    let (star, order) = if prefix {
        ("*", "ORDER BY rank")
    } else {
        ("", "")
    };
    let terms: Vec<String> = words
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() > 1)
        .map(|w| format!("\"{w}\"{star}"))
        .collect();
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT rowid FROM entries_fts WHERE entries_fts MATCH ?1 {order} LIMIT 200"
    ))?;
    let ids = stmt
        .query_map([terms.join(" ")], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

fn substring_ids(conn: &Connection, words: &str) -> Result<Vec<i64>> {
    let terms: Vec<String> = words
        .split_whitespace()
        .map(str::to_lowercase)
        .filter(|w| !w.is_empty())
        .collect();
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT id, substr(text, 1, 16384) FROM entries WHERE kind = 'text' ORDER BY copied_at DESC, id DESC",
    )?;
    let mut rows = stmt.query([])?;
    let mut ids = Vec::new();
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        let text: String = r.get(1)?;
        let lower = text.to_lowercase();
        if terms.iter().all(|t| lower.contains(t.as_str())) {
            ids.push(id);
        }
    }
    Ok(ids)
}

type NormalizedImage = (Vec<u8>, (u32, u32));

fn normalize_png(raw: &[u8]) -> Result<Option<NormalizedImage>> {
    let Ok(reader) = image::ImageReader::new(Cursor::new(raw)).with_guessed_format() else {
        return Ok(None);
    };
    let format = reader.format();
    let Ok(mut decoder) = reader.into_decoder() else {
        return Ok(None);
    };
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > ImageLimits::default().max_source_pixels {
        return Ok(None);
    }
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    if format == Some(ImageFormat::Png) && orientation == image::metadata::Orientation::NoTransforms
    {
        return Ok(Some((raw.to_vec(), (w, h))));
    }
    let mut img = image::DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    let dims = (img.width(), img.height());
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png)?;
    Ok(Some((out.into_inner(), dims)))
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let tmp = path.with_extension(format!("png.tmp.{}", std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(bytes)?;
    drop(f);
    std::fs::rename(tmp, path)?;
    Ok(())
}

pub fn looks_like_secret(text: &str) -> bool {
    text.lines().any(|line| {
        let t = line.trim();
        t.starts_with("-----BEGIN ") && t.contains("PRIVATE KEY")
    })
}

/// Pure-Rust SHA-256 (FIPS 180-4) encoded as lowercase hex.
pub fn sha256_hex(prefix: &[u8], data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let total_len = (prefix.len() + data.len()) as u64;
    let bit_len = total_len.wrapping_mul(8);

    let mut block = [0u8; 64];
    let mut pos = 0usize;
    let compress = |h: &mut [u32; 8], blk: &[u8; 64]| {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([blk[4 * i], blk[4 * i + 1], blk[4 * i + 2], blk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    };

    for &b in prefix.iter().chain(data.iter()) {
        block[pos] = b;
        pos += 1;
        if pos == 64 {
            compress(&mut h, &block);
            pos = 0;
        }
    }
    block[pos] = 0x80;
    pos += 1;
    if pos > 56 {
        block[pos..64].fill(0);
        compress(&mut h, &block);
        pos = 0;
    }
    block[pos..56].fill(0);
    block[56..64].copy_from_slice(&bit_len.to_be_bytes());
    compress(&mut h, &block);

    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(name: &str) -> (PathBuf, ClipboardStore) {
        let dir = std::env::temp_dir().join(format!("wg-clip-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store =
            ClipboardStore::open(&dir.join("clipboard.db"), &dir.join("clipboard")).unwrap();
        (dir, store)
    }

    fn unit(hot: usize) -> Vec<f32> {
        let mut v = vec![0.0; DIMS];
        v[hot] = 1.0;
        v
    }

    #[test]
    fn an_unversioned_history_upgrades_and_a_new_model_queues_it_again() {
        let dir = std::env::temp_dir().join(format!("wg-clip-model-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("clipboard.db");
        let old = Connection::open(&db).unwrap();
        old.execute_batch(SCHEMA).unwrap();
        let entry = "INSERT INTO entries(hash, kind, text, byte_len, copied_at, vec)
                     VALUES ('h', 'text', 'kept words', 10, 1, ?1)";
        old.execute(entry, [to_blob(&unit(0))]).unwrap();
        drop(old);
        let open = |model: &str| {
            let mut store = ClipboardStore::open(&db, &dir.join("clipboard")).unwrap();
            store.model = Some(Identity {
                model: model.into(),
                projector: None,
            });
            store.adopt_model().unwrap();
            store
        };
        let none = Filter::default();

        // The first model to adopt it keeps the vectors.
        let first = open("a");
        let conn = first.conn().unwrap();
        assert!(first.unembedded(&conn, true, 9).unwrap().is_empty());
        let hits = first.search(&conn, &unit(0), "", &none, 9).unwrap();
        assert_eq!((hits[0].text.as_str(), hits[0].score), ("kept words", 1.0));

        let other = open("b");
        assert_eq!(other.unembedded(&conn, true, 9).unwrap().len(), 1);
        assert!(
            other
                .search(&conn, &unit(0), "", &none, 9)
                .unwrap()
                .is_empty()
        );
        assert_eq!(other.recent(&conn, &none, 9).unwrap().len(), 1);
        assert!(first.search(&conn, &unit(0), "", &none, 9).is_err());
        assert!(first.set_vec(&conn, hits[0].id, &unit(0)).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sha256_matches_nist_vector_and_secret_filter_catches_keys() {
        assert_eq!(
            sha256_hex(b"", b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(looks_like_secret(
            "-----BEGIN OPENSSH PRIVATE KEY-----\nabc"
        ));
        assert!(!looks_like_secret("normal clipboard text"));
    }

    #[test]
    fn dedup_recency_pin_ring_pruning_and_image_cleanup() {
        let (dir, store) = temp_store("ops");
        let conn = store.conn().unwrap();

        // Private keys & blank text are skipped.
        assert_eq!(store.put_text(&conn, "   ", 10).unwrap(), None);
        assert_eq!(
            store
                .put_text(&conn, "-----BEGIN PRIVATE KEY-----\nxxx", 10)
                .unwrap(),
            None
        );

        let (id1, embed1) = store
            .put_text(&conn, "first error log", 100)
            .unwrap()
            .unwrap();
        assert!(embed1);
        store.set_vec(&conn, id1, &unit(0)).unwrap();

        // Re-copying identical top entry returns existing id without re-embedding.
        assert_eq!(
            store.put_text(&conn, "first error log", 105).unwrap(),
            Some((id1, false))
        );

        let mut png_buf = Vec::new();
        image::RgbImage::from_pixel(4, 3, image::Rgb([10, 20, 30]))
            .write_to(&mut Cursor::new(&mut png_buf), ImageFormat::Png)
            .unwrap();
        let (id_img, embed_img) = store.put_image(&conn, &png_buf, 200).unwrap().unwrap();
        assert!(embed_img);
        store.set_vec(&conn, id_img, &unit(1)).unwrap();

        // Pin the text entry and insert MAX_ENTRIES more entries to verify ring pruning keeps pinned.
        assert!(store.toggle_pin(&conn, id1).unwrap());
        for i in 0..MAX_ENTRIES {
            store
                .put_text(&conn, &format!("bulk line {i}"), 300 + i as i64)
                .unwrap();
        }
        let all = store.recent(&conn, &Filter::default(), 1000).unwrap();
        assert_eq!(all.len(), MAX_ENTRIES);
        assert!(all.iter().any(|h| h.id == id1 && h.pinned));

        // Image should have been pruned once excess unpinned entries filled the ring, deleting its PNG too.
        assert!(
            std::fs::read_dir(dir.join("clipboard"))
                .unwrap()
                .next()
                .is_none()
        );

        // `clear(false)` preserves pinned, `clear(true)` removes everything.
        store.clear(&conn, false).unwrap();
        assert_eq!(
            store.recent(&conn, &Filter::default(), 10).unwrap().len(),
            1
        );
        store.clear(&conn, true).unwrap();
        assert!(
            store
                .recent(&conn, &Filter::default(), 10)
                .unwrap()
                .is_empty()
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn quick_search_filters_and_unembedded_keyword_fallback() {
        let (dir, store) = temp_store("search");
        let conn = store.conn().unwrap();

        let (id_txt, _) = store
            .put_text(&conn, "cargo clippy failed with E0308", 1_000)
            .unwrap()
            .unwrap();
        store.set_vec(&conn, id_txt, &unit(0)).unwrap();

        // Fresh unembedded item should still be found via keyword fallback.
        let (id_fresh, _) = store
            .put_text(&conn, "unembedded special_token panic", 2_000)
            .unwrap()
            .unwrap();

        let mut jpg_buf = Vec::new();
        image::RgbImage::new(8, 6)
            .write_to(&mut Cursor::new(&mut jpg_buf), ImageFormat::Jpeg)
            .unwrap();
        let (id_img, _) = store.put_image(&conn, &jpg_buf, 3_000).unwrap().unwrap();
        store.set_vec(&conn, id_img, &unit(2)).unwrap();

        // Type & negation filters apply across both recent and semantic search.
        let (f_img, _) = crate::index::filter::parse("type:image", 4_000);
        let imgs = store.recent(&conn, &f_img, 10).unwrap();
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].id, id_img);
        assert!(imgs[0].image_path.as_ref().unwrap().exists());

        let (f_no_text, _) = crate::index::filter::parse("-type:text", 4_000);
        assert_eq!(store.recent(&conn, &f_no_text, 10).unwrap().len(), 1);

        // Semantic hit ranks high, keyword boosts unembedded hit cleanly.
        let sem = store
            .search(&conn, &unit(0), "", &Filter::default(), 10)
            .unwrap();
        assert_eq!(sem[0].id, id_txt);

        let kw = store
            .search(&conn, &unit(9), "special_token", &Filter::default(), 10)
            .unwrap();
        assert_eq!(kw[0].id, id_fresh);

        // Substring fallback handles punctuation / single chars FTS ignores.
        let sub = store.quick(&conn, "E0308", &Filter::default(), 10).unwrap();
        assert_eq!(sub[0].id, id_txt);

        // Deleting an image entry removes its cached PNG.
        let cached = imgs[0].image_path.clone().unwrap();
        store.delete(&conn, id_img).unwrap();
        assert!(!cached.exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
