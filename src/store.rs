//! One SQLite file: files, chunks (full 768-d vectors) and an FTS5 keyword
//! index. A 256-d copy of every vector lives in RAM for the first-stage scan.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use anyhow::Result;
use rusqlite::{Connection, params};

use crate::embed::DIMS;
use crate::extract::Piece;

/// Matryoshka prefix kept in RAM for the shortlist.
const SHORT: usize = 256;
const SHORTLIST: usize = 300;
/// Added to the cosine of chunks that contain every query word.
const KEYWORD_BOOST: f32 = 0.08;
/// Best chunks this close are copies of one document (measured: copies ~0.99,
/// related-but-different files ~0.81-0.85, unrelated files <0.77).
const DUPLICATE_COS: f32 = 0.95;

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
CREATE TABLE IF NOT EXISTS files(
  id INTEGER PRIMARY KEY, path TEXT UNIQUE NOT NULL,
  mtime INTEGER NOT NULL, size INTEGER NOT NULL, code INTEGER NOT NULL,
  mods INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS chunks(
  id INTEGER PRIMARY KEY, file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
  loc TEXT NOT NULL, text TEXT NOT NULL, vec BLOB NOT NULL);
CREATE INDEX IF NOT EXISTS chunks_file ON chunks(file_id);
CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(text, content='chunks', content_rowid='id');
CREATE TRIGGER IF NOT EXISTS chunks_ai AFTER INSERT ON chunks BEGIN
  INSERT INTO chunks_fts(rowid, text) VALUES (new.id, new.text); END;
CREATE TRIGGER IF NOT EXISTS chunks_ad AFTER DELETE ON chunks BEGIN
  INSERT INTO chunks_fts(chunks_fts, rowid, text) VALUES ('delete', old.id, old.text); END;
";

/// What a file looked like when indexed: a different stamp means re-index.
/// `mods` is the modality mask it was indexed with (see `extract::wanted_mask`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub mtime: i64,
    pub size: i64,
    pub mods: i64,
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub path: PathBuf,
    pub loc: String,
    pub text: String,
    pub score: f32,
    /// File modification time, unix seconds.
    pub mtime: i64,
    /// Lower-ranked files whose best chunk is a near-copy of this one's.
    pub similar: Vec<PathBuf>,
}

#[derive(Default)]
struct Mem {
    ids: Vec<i64>,
    code: Vec<bool>,
    vecs: Vec<f32>, // SHORT floats per row, renormalized
}

pub struct Store {
    path: PathBuf,
    mem: RwLock<Mem>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let store = Self {
            path: path.to_path_buf(),
            mem: RwLock::default(),
        };
        let conn = store.conn()?;
        conn.execute_batch(SCHEMA)?;
        // Databases from before `mods` existed; the error on newer ones is expected.
        let _ = conn.execute(
            "ALTER TABLE files ADD COLUMN mods INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let mut mem = Mem::default();
        let mut stmt = conn
            .prepare("SELECT c.id, f.code, c.vec FROM chunks c JOIN files f ON f.id = c.file_id")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            mem.ids.push(r.get(0)?);
            mem.code.push(r.get(1)?);
            mem.vecs.extend(short(&from_blob(&r.get::<_, Vec<u8>>(2)?)));
        }
        drop(rows);
        drop(stmt);
        *store.mem.write().unwrap() = mem;
        Ok(store)
    }

    /// Each thread opens its own connection; WAL lets search read while indexing writes.
    pub fn conn(&self) -> Result<Connection> {
        let conn = Connection::open(&self.path)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        Ok(conn)
    }

    pub fn chunk_count(&self) -> usize {
        self.mem.read().unwrap().ids.len()
    }

    /// (mtime, size) of every indexed file.
    pub fn known(&self, conn: &Connection) -> Result<HashMap<PathBuf, Stamp>> {
        let mut stmt = conn.prepare("SELECT path, mtime, size, mods FROM files")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                PathBuf::from(r.get::<_, String>(0)?),
                Stamp {
                    mtime: r.get(1)?,
                    size: r.get(2)?,
                    mods: r.get(3)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Replaces a file's chunks. `vecs` are full `DIMS` vectors, one per piece.
    pub fn put(
        &self,
        conn: &mut Connection,
        path: &Path,
        stamp: Stamp,
        code: bool,
        pieces: &[Piece],
        vecs: &[Vec<f32>],
    ) -> Result<()> {
        let removed = self.remove_rows(conn, path)?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO files(path, mtime, size, code, mods) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                path.to_string_lossy(),
                stamp.mtime,
                stamp.size,
                code,
                stamp.mods
            ],
        )?;
        let file_id = tx.last_insert_rowid();
        let mut added = Vec::with_capacity(pieces.len());
        {
            let mut ins =
                tx.prepare("INSERT INTO chunks(file_id, loc, text, vec) VALUES (?1, ?2, ?3, ?4)")?;
            for (p, v) in pieces.iter().zip(vecs) {
                ins.execute(params![file_id, p.loc, p.text, to_blob(v)])?;
                added.push((tx.last_insert_rowid(), short(v)));
            }
        }
        tx.commit()?;
        let mut mem = self.mem.write().unwrap();
        mem.forget(&removed);
        for (id, v) in added {
            mem.ids.push(id);
            mem.code.push(code);
            mem.vecs.extend(v);
        }
        Ok(())
    }

    /// Removes a file, or everything under a directory.
    pub fn remove(&self, conn: &Connection, path: &Path) -> Result<()> {
        let removed = self.remove_rows(conn, path)?;
        self.mem.write().unwrap().forget(&removed);
        Ok(())
    }

    fn remove_rows(&self, conn: &Connection, path: &Path) -> Result<HashSet<i64>> {
        let p = path.to_string_lossy();
        // Prefix compare, not LIKE: `_` and `%` are common in file names.
        let under = format!("{}/", p.trim_end_matches('/'));
        let n = under.chars().count() as i64;
        let mut stmt = conn.prepare(
            "SELECT c.id FROM chunks c JOIN files f ON f.id = c.file_id WHERE f.path = ?1 OR substr(f.path, 1, ?3) = ?2",
        )?;
        let ids = stmt
            .query_map(params![p, under, n], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        conn.execute(
            "DELETE FROM files WHERE path = ?1 OR substr(path, 1, ?3) = ?2",
            params![p, under, n],
        )?;
        Ok(ids)
    }

    /// Best chunk per file, best files first. `query_vec` is a full `DIMS` vector;
    /// `words` feed the keyword boost; `exclude` drops one file (search by example).
    pub fn search(
        &self,
        conn: &Connection,
        query_vec: &[f32],
        words: &str,
        code: bool,
        exclude: Option<&Path>,
        k: usize,
    ) -> Result<Vec<Hit>> {
        let q = short(query_vec);
        let mut ids: Vec<i64> = {
            let mem = self.mem.read().unwrap();
            let mut scored: Vec<(f32, i64)> = mem
                .vecs
                .as_chunks::<SHORT>()
                .0
                .iter()
                .enumerate()
                .filter(|(i, _)| mem.code[*i] == code)
                .map(|(i, v)| (dot(&q, v), mem.ids[i]))
                .collect();
            let n = scored.len().min(SHORTLIST);
            if n > 0 {
                scored.select_nth_unstable_by(n - 1, |a, b| b.0.total_cmp(&a.0));
            }
            scored[..n].iter().map(|s| s.1).collect()
        };
        let keyword_hits = fts(conn, words)?;
        ids.extend(&keyword_hits);

        let mut best: HashMap<String, (Hit, Vec<f32>)> = HashMap::new();
        let mut stmt = conn.prepare_cached(
            "SELECT f.path, c.loc, c.text, c.vec, f.code, f.mtime FROM chunks c JOIN files f ON f.id = c.file_id WHERE c.id = ?1",
        )?;
        for id in ids {
            let Some((path, loc, text, vec, is_code, mtime)) = stmt
                .query_row([id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get::<_, Vec<u8>>(3)?,
                        r.get::<_, bool>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                })
                .ok()
            else {
                continue; // removed since the shortlist was taken
            };
            if is_code != code || exclude.is_some_and(|e| Path::new(&path) == e) {
                continue;
            }
            let boost = if keyword_hits.contains(&id) {
                KEYWORD_BOOST
            } else {
                0.0
            };
            let vec = from_blob(&vec);
            let score = dot(query_vec, &vec) + boost;
            if best.get(&path).is_none_or(|(h, _)| score > h.score) {
                let hit = Hit {
                    path: path.clone().into(),
                    loc,
                    text,
                    score,
                    mtime,
                    similar: Vec::new(),
                };
                best.insert(path, (hit, vec));
            }
        }
        let mut ranked: Vec<(Hit, Vec<f32>)> = best.into_values().collect();
        ranked.sort_by(|a, b| b.0.score.total_cmp(&a.0.score));
        let mut hits: Vec<(Hit, Vec<f32>)> = Vec::new();
        for (hit, vec) in ranked {
            if let Some((kept, _)) = hits
                .iter_mut()
                .find(|(_, kept)| dot(kept, &vec) > DUPLICATE_COS)
            {
                kept.similar.push(hit.path);
            } else if hits.len() < k {
                hits.push((hit, vec));
            }
        }
        Ok(hits.into_iter().map(|(hit, _)| hit).collect())
    }
}

impl Mem {
    fn forget(&mut self, ids: &HashSet<i64>) {
        if ids.is_empty() {
            return;
        }
        let mut keep = 0;
        for i in 0..self.ids.len() {
            if !ids.contains(&self.ids[i]) {
                self.ids[keep] = self.ids[i];
                self.code[keep] = self.code[i];
                self.vecs
                    .copy_within(i * SHORT..(i + 1) * SHORT, keep * SHORT);
                keep += 1;
            }
        }
        self.ids.truncate(keep);
        self.code.truncate(keep);
        self.vecs.truncate(keep * SHORT);
    }
}

/// Chunk ids containing every word of the query (FTS5, implicit AND).
fn fts(conn: &Connection, words: &str) -> Result<HashSet<i64>> {
    let terms: Vec<String> = words
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() > 1)
        .map(|w| format!("\"{w}\""))
        .collect();
    if terms.is_empty() {
        return Ok(HashSet::new());
    }
    let mut stmt =
        conn.prepare_cached("SELECT rowid FROM chunks_fts WHERE chunks_fts MATCH ?1 LIMIT 200")?;
    let ids = stmt
        .query_map([terms.join(" ")], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

fn short(v: &[f32]) -> Vec<f32> {
    let s = &v[..SHORT.min(v.len())];
    let n = s.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-12);
    s.iter().map(|x| x / n).collect()
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn to_blob(v: &[f32]) -> Vec<u8> {
    debug_assert_eq!(v.len(), DIMS);
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn from_blob(b: &[u8]) -> Vec<f32> {
    b.as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(hot: usize) -> Vec<f32> {
        let mut v = vec![0.0; DIMS];
        v[hot] = 1.0;
        v
    }

    #[test]
    fn put_search_replace_remove() {
        let dir = std::env::temp_dir().join(format!("wg-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("t.db");
        let _ = std::fs::remove_file(&db);
        let store = Store::open(&db).unwrap();
        let mut conn = store.conn().unwrap();
        let piece = |t: &str| Piece {
            loc: "L1".into(),
            text: t.into(),
            media: None,
        };
        let stamp = |mtime| Stamp {
            mtime,
            size: 1,
            mods: 0,
        };

        store
            .put(
                &mut conn,
                Path::new("/d/a.md"),
                stamp(1),
                false,
                &[piece("apples")],
                &[unit(0)],
            )
            .unwrap();
        store
            .put(
                &mut conn,
                Path::new("/d/b.md"),
                stamp(1),
                false,
                &[piece("bananas")],
                &[unit(1)],
            )
            .unwrap();
        store
            .put(
                &mut conn,
                Path::new("/d/c.rs"),
                stamp(1),
                true,
                &[piece("fn x")],
                &[unit(0)],
            )
            .unwrap();
        store
            .put(
                &mut conn,
                Path::new("/dx/keep.md"),
                stamp(1),
                false,
                &[piece("keep")],
                &[unit(3)],
            )
            .unwrap();

        let hits = store.search(&conn, &unit(1), "", false, None, 10).unwrap();
        assert_eq!(hits[0].path, Path::new("/d/b.md"));
        assert_eq!(hits.len(), 3, "code stays out of the document index");

        // A near-copy of b.md folds into b.md's row instead of taking its own.
        store
            .put(
                &mut conn,
                Path::new("/d/b copy.md"),
                stamp(1),
                false,
                &[piece("bananas")],
                &[unit(1)],
            )
            .unwrap();
        let hits = store.search(&conn, &unit(1), "", false, None, 10).unwrap();
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].similar.len(), 1);
        store.remove(&conn, Path::new("/d/b copy.md")).unwrap();

        // Keyword boost lifts an exact match over an equal semantic score.
        let mut mid = vec![0.0; DIMS];
        mid[0] = 0.5f32.sqrt();
        mid[1] = 0.5f32.sqrt();
        let hits = store
            .search(&conn, &mid, "apples", false, None, 10)
            .unwrap();
        assert_eq!(hits[0].path, Path::new("/d/a.md"));

        // Re-putting replaces; removing a directory drops everything under it.
        store
            .put(
                &mut conn,
                Path::new("/d/a.md"),
                stamp(2),
                false,
                &[piece("pears")],
                &[unit(2)],
            )
            .unwrap();
        assert_eq!(store.chunk_count(), 4);
        store.remove(&conn, Path::new("/d")).unwrap();
        assert_eq!(store.chunk_count(), 1, "/dx is not under /d");
        assert_eq!(Store::open(&db).unwrap().known(&conn).unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
