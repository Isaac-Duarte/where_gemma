//! One SQLite file: files, chunks (full 768-d vectors) and an FTS5 keyword
//! index. A 256-d copy of every vector lives in RAM for the first-stage scan.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::{Connection, Statement, TransactionBehavior, params};

use crate::index::dates;
use crate::index::embed::{DIMS, Identity, Modality};
use crate::index::extract::{self, Piece};
use crate::index::filter::Filter;
use crate::index::schema::{self, Migration};

/// Matryoshka prefix kept in RAM for the shortlist.
const SHORT: usize = 256;
const SHORTLIST: usize = 300;
/// Added to the cosine of chunks that contain every query word.
const KEYWORD_BOOST: f32 = 0.08;
/// Added for files whose name has every query word: typing a name should find the file.
const NAME_BOOST: f32 = 0.15;
/// Added for files from the days asked for in plain words ("from last spring").
/// Most name matches a semantic search brings in, and chunks of each it scores.
const NAMED: usize = 20;
const NAMED_CHUNKS: usize = 50;
/// Most keyword matches a search reads.
const FTS_HITS: usize = 200;
const CHUNK_SQL: &str = "SELECT f.path, c.loc, c.text, c.vec, f.code, f.mtime FROM chunks c JOIN files f ON f.id = c.file_id WHERE c.id = ?1";
/// Best chunks this close are copies of one document (measured: copies ~0.99,
/// related-but-different files ~0.81-0.85, unrelated files <0.77).
const DUPLICATE_COS: f32 = 0.95;
/// Top matching locations kept per file for stepping in the preview pane.
const MAX_MATCHES: usize = 5;
/// How long cached filter facets stay valid during bulk writes (`put`).
const FACET_TTL: Duration = Duration::from_secs(30);
/// Paths deleted per SQLite transaction in `remove_many` to keep write-lock holds bounded.
const REMOVE_BATCH: usize = 2_000;
/// Checkpoint and truncate the WAL once a batch removal drops at least this many files.
const CHECKPOINT_THRESHOLD: usize = 1_000;
/// Only run SQL `ORDER BY rank LIMIT ?` in `fts` for prefix terms at least this long.
const MIN_PREFIX_CHARS: usize = 3;

static NEXT_STORE_ID: AtomicU64 = AtomicU64::new(1);

const SCHEMA: &str = "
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

const MIGRATIONS: [Migration; 3] = [unversioned, failures_and_model, files_mtime_index];

/// The schema from before it had versions, some of it without `mods`.
fn unversioned(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    let mods = "SELECT COUNT(*) FROM pragma_table_info('files') WHERE name = 'mods'";
    if conn.query_row(mods, [], |r| r.get::<_, i64>(0))? == 0 {
        conn.execute_batch("ALTER TABLE files ADD COLUMN mods INTEGER NOT NULL DEFAULT 0")?;
    }
    Ok(())
}

/// `failed`: the `extract::PARSERS` a file couldn't be read under. `meta`: see `schema`.
fn failures_and_model(conn: &Connection) -> Result<()> {
    Ok(conn.execute_batch(
        "ALTER TABLE files ADD COLUMN failed TEXT;
         CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?)
}

/// Index `files(mtime)` so `filtered` and `recent` avoid full-table sorts.
fn files_mtime_index(conn: &Connection) -> Result<()> {
    Ok(conn.execute_batch("CREATE INDEX IF NOT EXISTS files_mtime ON files(mtime DESC);")?)
}

/// Each file's `Stamp`. One that failed under other parsers reads as changed.
const STAMPS: &str =
    "SELECT path, mtime, size, CASE WHEN failed <> ?1 THEN -1 ELSE mods END FROM files";
const STAMP_ONE: &str = "SELECT path, mtime, size, CASE WHEN failed <> ?1 THEN -1 ELSE mods END FROM files WHERE path = ?2";

fn stamp_row(r: &rusqlite::Row) -> rusqlite::Result<(PathBuf, Stamp)> {
    Ok((
        PathBuf::from(r.get::<_, String>(0)?),
        Stamp {
            mtime: r.get(1)?,
            size: r.get(2)?,
            mods: r.get(3)?,
        },
    ))
}

/// What a file looked like when indexed: a different stamp means re-index.
/// `mods` is the modality mask it was indexed with (see `extract::wanted_mask`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub mtime: i64,
    pub size: i64,
    pub mods: i64,
}

/// What a search looks through. A file's own scope is the narrowest one holding it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scope {
    /// Everything outside the code index.
    #[default]
    Files,
    Code,
    Images,
    Audio,
    Video,
    /// Installed applications, not files: the index holds none.
    Programs,
    /// Wayland clipboard history: stored in its own SQLite database.
    Clipboard,
    /// Files lately opened or modified, newest first.
    Recent,
    /// Open windows, from KWin: no files.
    Windows,
}

impl Scope {
    /// The scopes a query can name.
    const NAMED: [Self; 8] = [
        Self::Code,
        Self::Images,
        Self::Audio,
        Self::Video,
        Self::Programs,
        Self::Clipboard,
        Self::Recent,
        Self::Windows,
    ];

    /// Its name in the config's `triggers`; empty for every file.
    pub fn name(self) -> &'static str {
        match self {
            Self::Files => "",
            Self::Code => "code",
            Self::Images => "images",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Programs => "programs",
            Self::Clipboard => "clipboard",
            Self::Recent => "recent",
            Self::Windows => "windows",
        }
    }

    /// The scope a query starts with, and the words after it.
    pub fn split(typed: &str) -> Option<(Self, &str)> {
        Self::split_by(typed, &crate::config::get())
    }

    fn split_by<'a>(typed: &'a str, config: &crate::config::Config) -> Option<(Self, &'a str)> {
        let typed = typed.trim_start();
        Self::NAMED.into_iter().find_map(|scope| {
            config.triggers(scope.name()).iter().find_map(|prefix| {
                let rest = typed.strip_prefix(prefix.as_str())?;
                (rest.is_empty() || rest.starts_with(char::is_whitespace))
                    .then(|| (scope, rest.trim_start()))
            })
        })
    }

    /// What a query of this scope starts with: nothing, for every file.
    pub fn prefix(self) -> String {
        let triggers = crate::config::get().triggers(self.name());
        triggers.into_iter().next().unwrap_or_default()
    }

    /// A file's own scope. Media is told by the file, not its pieces: a PDF's page images
    /// and a video's frames are not images.
    fn of(path: &Path, code: bool) -> Self {
        match extract::modality(path) {
            _ if code => Self::Code,
            Some(Modality::Image) => Self::Images,
            Some(Modality::Audio) => Self::Audio,
            Some(Modality::Video) => Self::Video,
            _ => Self::Files,
        }
    }

    fn holds(self, own: Self) -> bool {
        self == own || (self == Self::Files && own != Self::Code)
    }

    /// Shown as thumbnails rather than a list.
    pub fn is_grid(self) -> bool {
        matches!(self, Self::Images | Self::Video)
    }

    /// One kind of media, a small part of the index.
    fn is_media(self) -> bool {
        matches!(self, Self::Images | Self::Audio | Self::Video)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Match {
    pub loc: String,
    pub text: String,
    pub score: f32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterFacets {
    pub folders: Vec<(String, usize)>,
    pub exts: Vec<(String, usize)>,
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
    /// Top matching locations in this file (best first); empty when there is only one unranked hit.
    pub matches: Vec<Match>,
}

impl Hit {
    pub fn match_count(&self) -> usize {
        self.matches.len().max(1)
    }

    pub fn at_match(&self, idx: usize) -> Self {
        let mut out = self.clone();
        if let Some(m) = self.matches.get(idx) {
            out.loc = m.loc.clone();
            out.text = m.text.clone();
            out.score = m.score;
        }
        out
    }
}

/// What `quick` found, one hit per file.
#[derive(Default)]
pub struct Quick {
    /// Files whose name has words starting with the query's. `loc` is the passage that also has
    /// them, or empty.
    pub names: Vec<Hit>,
    /// Other files whose text does.
    pub words: Vec<Hit>,
}

#[derive(Default)]
struct Mem {
    ids: Vec<i64>,
    /// Each row's file id; `-1` marks a tombstoned row awaiting compaction.
    file_ids: Vec<i64>,
    /// Each row's file's own scope.
    scopes: Vec<Scope>,
    /// Each row's file's `dates::of_file`.
    dates: Vec<i64>,
    /// `max_abs / 127.0` of the normalized `SHORT`-d prefix; `0.0` marks an unembedded/zero or dead row.
    scales: Vec<f32>,
    vecs: Vec<i8>, // SHORT bytes per row
    dead: usize,
}

#[derive(Clone)]
struct FileRow {
    path_str: String,
    name_lower: String,
    mtime: i64,
    scope: Scope,
}

impl FileRow {
    fn new(path_str: String, mtime: i64, scope: Scope) -> Self {
        let name_lower = Path::new(&path_str)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        Self {
            path_str,
            name_lower,
            mtime,
            scope,
        }
    }

    fn path(&self) -> &Path {
        Path::new(&self.path_str)
    }
}

type FacetCache = (Vec<PathBuf>, FilterFacets, Instant);

pub struct Store {
    id: u64,
    path: PathBuf,
    mem: RwLock<Option<Mem>>,
    files: RwLock<Option<HashMap<i64, FileRow>>>,
    /// `mem`'s live length (or SQLite `COUNT(*)` before `mem` loads), read on the UI thread without locking `mem`.
    count: AtomicUsize,
    facets: RwLock<Option<FacetCache>>,
    /// Serializes SQLite write transactions with in-RAM `mem`/`files` updates without blocking readers.
    write_lock: Mutex<()>,
    /// The model this process embeds with, if it could be identified.
    pub model: Option<Identity>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let store = Self {
            id: NEXT_STORE_ID.fetch_add(1, Ordering::Relaxed),
            path: path.to_path_buf(),
            mem: RwLock::new(None),
            files: RwLock::new(None),
            count: AtomicUsize::new(0),
            facets: RwLock::new(None),
            write_lock: Mutex::new(()),
            model: None,
        };
        let mut conn = store.conn()?;
        schema::migrate(&mut conn, path, &MIGRATIONS)?;
        reclassify(&conn)?;
        let count: usize = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?;
        store.count.store(count, Ordering::Relaxed);
        Ok(store)
    }

    pub fn is_loaded(&self) -> bool {
        self.mem.read().unwrap().is_some()
    }

    /// Loads the `i8`-quantized `SHORT`-d prefix index into RAM on demand, ordered by `c.id`.
    pub fn ensure_mem(&self, conn: &Connection) -> Result<()> {
        if self.is_loaded() {
            return Ok(());
        }
        let mut guard = self.mem.write().unwrap();
        if guard.is_some() {
            return Ok(());
        }
        let n: usize = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?;
        let mut mem = Mem {
            ids: Vec::with_capacity(n),
            file_ids: Vec::with_capacity(n),
            scopes: Vec::with_capacity(n),
            dates: Vec::with_capacity(n),
            scales: Vec::with_capacity(n),
            vecs: Vec::with_capacity(n * SHORT),
            dead: 0,
        };
        let mut stmt = conn.prepare(
            "SELECT c.id, c.file_id, f.path, f.mtime, f.code, substr(c.vec, 1, ?1)
             FROM chunks c JOIN files f ON f.id = c.file_id
             ORDER BY c.id",
        )?;
        let mut rows = stmt.query([(SHORT * 4) as i64])?;
        while let Some(r) = rows.next()? {
            mem.ids.push(r.get(0)?);
            mem.file_ids.push(r.get(1)?);
            let file = PathBuf::from(r.get::<_, String>(2)?);
            mem.scopes.push(Scope::of(&file, r.get(4)?));
            mem.dates.push(dates::of_file(&file, r.get(3)?));
            let (scale, q) = quantize_short(r.get_ref(5)?.as_blob()?);
            mem.scales.push(scale);
            mem.vecs.extend_from_slice(&q);
        }
        drop(rows);
        drop(stmt);
        self.count.store(mem.live_count(), Ordering::Relaxed);
        *guard = Some(mem);
        Ok(())
    }

    /// Loads the lightweight file metadata table into RAM on demand for fast name/filter/recent queries.
    fn ensure_files(&self, conn: &Connection) -> Result<()> {
        if self.files.read().unwrap().is_some() {
            return Ok(());
        }
        let mut guard = self.files.write().unwrap();
        if guard.is_some() {
            return Ok(());
        }
        let n: usize = conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?;
        let mut files = HashMap::with_capacity(n);
        let mut stmt = conn.prepare("SELECT id, path, mtime, code FROM files")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let path_str: String = r.get(1)?;
            let mtime: i64 = r.get(2)?;
            let code: bool = r.get(3)?;
            let scope = Scope::of(Path::new(&path_str), code);
            files.insert(id, FileRow::new(path_str, mtime, scope));
        }
        *guard = Some(files);
        Ok(())
    }

    /// Runs `f` with a per-thread cached SQLite connection bound to this `Store` instance.
    pub fn with_read_conn<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        thread_local! {
            static READ_CONN: RefCell<Option<(u64, Connection)>> = const { RefCell::new(None) };
        }
        let cached = READ_CONN.with(|cell| cell.borrow_mut().take());
        let conn = match cached {
            Some((id, conn)) if id == self.id => conn,
            _ => self.conn()?,
        };
        let res = f(&conn);
        READ_CONN.with(|cell| {
            *cell.borrow_mut() = Some((self.id, conn));
        });
        res
    }

    /// Each thread opens its own connection; WAL lets search read while indexing writes.
    pub fn conn(&self) -> Result<Connection> {
        let conn = Connection::open(&self.path)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA synchronous = NORMAL;
             PRAGMA journal_size_limit = 67108864;",
        )?;
        Ok(conn)
    }

    pub fn chunk_count(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }

    /// The stamp of every indexed or failed file.
    pub fn known(&self, conn: &Connection) -> Result<HashMap<PathBuf, Stamp>> {
        let mut stmt = conn.prepare(STAMPS)?;
        let rows = stmt.query_map([extract::PARSERS], stamp_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// One file's, if it has one.
    pub fn stamp(&self, conn: &Connection, path: &Path) -> Option<Stamp> {
        let mut stmt = conn.prepare_cached(STAMP_ONE).ok()?;
        let args = params![extract::PARSERS, path.to_string_lossy()];
        stmt.query_row(args, stamp_row).ok().map(|row| row.1)
    }

    /// Records the model this process embeds with. Vectors another one made are dropped (zeroed),
    /// names and words stay searchable, and the next walk embeds every file again.
    pub fn adopt_model(&self) -> Result<()> {
        let Some(model) = &self.model else {
            return Ok(());
        };
        let forget = format!(
            "UPDATE chunks SET vec = zeroblob({}); UPDATE files SET mods = -1, failed = NULL;",
            DIMS * 4
        );
        if schema::adopt(&mut self.conn()?, model, &forget)? {
            eprintln!("where-gemma: the model changed: rebuilding the index");
            if let Some(mem) = self.mem.write().unwrap().as_mut() {
                mem.scales.fill(0.0);
                mem.vecs.fill(0);
            }
            *self.facets.write().unwrap() = None;
        }
        Ok(())
    }

    /// Remembers that the file as it is can't be read or embedded: it isn't tried again until it,
    /// the modality mask or the parsers change. It is still found by name, and what was read of it
    /// before stays.
    pub fn fail(&self, conn: &mut Connection, path: &Path, stamp: Stamp) -> Result<()> {
        if self.stamp(conn, path).is_none() {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let piece = Piece {
                loc: String::new(),
                text: name.into_owned(),
                media: None,
            };
            // A zero vector is never matched by meaning. `mods: -1` until marked below.
            let unmarked = Stamp { mods: -1, ..stamp };
            let code = extract::in_code_index(path);
            self.put(conn, path, unmarked, code, &[piece], &[vec![0.0; DIMS]])?;
        }
        let path_str = path.to_string_lossy();
        let file_id: Option<i64> = {
            let _write = self.write_lock.lock().unwrap();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "UPDATE files SET mtime = ?2, size = ?3, mods = ?4, failed = ?5 WHERE path = ?1",
                params![
                    path_str.as_ref(),
                    stamp.mtime,
                    stamp.size,
                    stamp.mods,
                    extract::PARSERS
                ],
            )?;
            let id = tx
                .query_row(
                    "SELECT id FROM files WHERE path = ?1",
                    [path_str.as_ref()],
                    |r| r.get(0),
                )
                .ok();
            tx.commit()?;
            id
        };
        if let Some(fid) = file_id
            && let Some(files) = self.files.write().unwrap().as_mut()
            && let Some(row) = files.get_mut(&fid)
        {
            row.mtime = stamp.mtime;
        }
        Ok(())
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
        let encoded: Vec<_> = vecs
            .iter()
            .map(|v| (to_blob(v), quantize_short_f32(v)))
            .collect();
        let path_str = path.to_string_lossy().into_owned();
        let own = Scope::of(path, code);
        let date = dates::of_file(path, stamp.mtime);

        let _write = self.write_lock.lock().unwrap();
        schema::same_model(conn, self.model.as_ref())?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (removed_chunks, removed_file) = remove_file_rows(&tx, path)?;
        tx.execute(
            "INSERT INTO files(path, mtime, size, code, mods) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![path_str, stamp.mtime, stamp.size, code, stamp.mods],
        )?;
        let file_id = tx.last_insert_rowid();
        let mut added = Vec::with_capacity(pieces.len());
        {
            let mut ins =
                tx.prepare("INSERT INTO chunks(file_id, loc, text, vec) VALUES (?1, ?2, ?3, ?4)")?;
            for (p, (blob, q)) in pieces.iter().zip(encoded) {
                ins.execute(params![file_id, p.loc, p.text, blob])?;
                added.push((tx.last_insert_rowid(), q));
            }
        }
        tx.commit()?;

        let removed_set: HashSet<i64> = removed_chunks.into_iter().collect();
        if let Some(files) = self.files.write().unwrap().as_mut() {
            if let Some(old_fid) = removed_file {
                files.remove(&old_fid);
            }
            files.insert(file_id, FileRow::new(path_str, stamp.mtime, own));
        }
        let mut mem = self.mem.write().unwrap();
        if let Some(mem) = mem.as_mut() {
            mem.forget(&removed_set);
            for (id, (scale, v)) in added {
                mem.push(id, file_id, own, date, scale, &v);
            }
            self.count.store(mem.live_count(), Ordering::Relaxed);
        } else {
            let prev = self.count.load(Ordering::Relaxed);
            self.count.store(
                prev.saturating_sub(removed_set.len()) + added.len(),
                Ordering::Relaxed,
            );
        }
        Ok(())
    }

    /// How many files are indexed, in all or under `dir`.
    pub fn file_count(&self, conn: &Connection, dir: Option<&Path>) -> Result<usize> {
        let Some(dir) = dir else {
            return Ok(conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?);
        };
        let (lo, hi) = dir_bounds(dir);
        let sql = "SELECT COUNT(*) FROM files WHERE path >= ?1 AND path < ?2";
        Ok(conn.query_row(sql, params![lo, hi], |r| r.get(0))?)
    }

    fn apply_removed(&self, removed_chunks: &HashSet<i64>, removed_files: &[i64]) {
        if let Some(files) = self.files.write().unwrap().as_mut() {
            for fid in removed_files {
                files.remove(fid);
            }
        }
        let mut mem = self.mem.write().unwrap();
        if let Some(mem) = mem.as_mut() {
            mem.forget(removed_chunks);
            self.count.store(mem.live_count(), Ordering::Relaxed);
        } else {
            let prev = self.count.load(Ordering::Relaxed);
            self.count
                .store(prev.saturating_sub(removed_chunks.len()), Ordering::Relaxed);
        }
    }

    /// Removes a file, or everything under a directory.
    pub fn remove(&self, conn: &Connection, path: &Path) -> Result<()> {
        let _write = self.write_lock.lock().unwrap();
        let tx = ImmediateTx::begin(conn)?;
        let (cids, fids) = self.remove_rows(conn, path)?;
        tx.commit()?;
        let removed_chunks: HashSet<i64> = cids.into_iter().collect();
        self.apply_removed(&removed_chunks, &fids);
        drop(_write);
        if !fids.is_empty() || !removed_chunks.is_empty() {
            *self.facets.write().unwrap() = None;
        }
        Ok(())
    }

    /// Removes many files or deleted directory subtrees in bounded transactions, updating `Mem` and `files`.
    pub fn remove_many(&self, conn: &mut Connection, paths: &[PathBuf]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut total_removed_files = 0usize;
        for batch in paths.chunks(REMOVE_BATCH) {
            let _write = self.write_lock.lock().unwrap();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut batch_chunks = HashSet::new();
            let mut batch_files = Vec::new();
            for path in batch {
                let (cids, fids) = self.remove_rows(&tx, path)?;
                batch_chunks.extend(cids);
                batch_files.extend(fids);
            }
            tx.commit()?;
            total_removed_files += batch_files.len();
            self.apply_removed(&batch_chunks, &batch_files);
        }
        if total_removed_files > 0 {
            *self.facets.write().unwrap() = None;
        }
        if total_removed_files >= CHECKPOINT_THRESHOLD {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
        Ok(())
    }

    fn remove_rows(&self, conn: &Connection, path: &Path) -> Result<(Vec<i64>, Vec<i64>)> {
        let (mut cids, fid) = remove_file_rows(conn, path)?;
        let mut fids: Vec<i64> = fid.into_iter().collect();
        let (dir_cids, dir_fids) = remove_dir_rows(conn, path)?;
        cids.extend(dir_cids);
        fids.extend(dir_fids);
        Ok((cids, fids))
    }

    /// Matches that need no model, for while the user types: files by name, and files by the
    /// words in their text.
    pub fn quick(
        &self,
        conn: &Connection,
        query: &str,
        scope: Scope,
        filter: &Filter,
        k: usize,
    ) -> Result<Quick> {
        let mut stmt = conn.prepare_cached(CHUNK_SQL)?;
        let within = self.allowed_files(conn, scope, filter)?;
        let mut pos_by_path: HashMap<PathBuf, usize> = HashMap::new();
        let mut words: Vec<Hit> = Vec::new();
        for c in fts(conn, query, true, scope, within.as_ref())?
            .into_iter()
            .filter_map(|id| chunk(&mut stmt, id))
            .filter(|c| {
                scope.holds(Scope::of(&c.hit.path, c.code))
                    && filter.matches(&c.hit.path, c.hit.mtime)
            })
            // A picture's or recording's text is only its name, which `named` matches itself.
            .filter(|c| c.hit.path.file_name() != Some(c.hit.text.as_ref()))
        {
            let hit = c.hit;
            if let Some(&idx) = pos_by_path.get(&hit.path) {
                let existing = &mut words[idx];
                if extract::modality(&existing.path) != Some(Modality::Image)
                    && existing.matches.len() < MAX_MATCHES
                    && !existing.matches.iter().any(|m| m.loc == hit.loc)
                {
                    existing.matches.push(Match {
                        loc: hit.loc,
                        text: hit.text,
                        score: hit.score,
                    });
                }
            } else {
                let idx = words.len();
                let mut first_hit = hit;
                first_hit.score = date_score(filter, &first_hit);
                first_hit.matches.push(Match {
                    loc: first_hit.loc.clone(),
                    text: first_hit.text.clone(),
                    score: first_hit.score,
                });
                pos_by_path.insert(first_hit.path.clone(), idx);
                words.push(first_hit);
            }
        }
        let mut first =
            conn.prepare_cached("SELECT id FROM chunks WHERE file_id = ?1 ORDER BY id LIMIT 1")?;
        let names = self
            .named(conn, query, scope, filter)?
            .into_iter()
            .take(k)
            .filter_map(|(file, path)| {
                if let Some(i) = words.iter().position(|h| h.path == path) {
                    let removed = words.remove(i);
                    for idx in pos_by_path.values_mut() {
                        if *idx > i {
                            *idx -= 1;
                        }
                    }
                    pos_by_path.remove(&path);
                    return Some(removed);
                }
                let id = first.query_row([file], |r| r.get(0)).ok()?;
                let mut hit = chunk(&mut stmt, id)?.hit;
                hit.loc.clear();
                hit.score = date_score(filter, &hit);
                Some(hit)
            })
            .collect();
        // Stable: the files from the asked-for days first, each part as the words ranked it.
        words.sort_by(|a, b| b.score.total_cmp(&a.score));
        words.truncate(k);
        Ok(Quick { names, words })
    }

    /// Name matches alone, without running FTS5 or loading vectors.
    pub fn quick_names(
        &self,
        conn: &Connection,
        query: &str,
        scope: Scope,
        filter: &Filter,
        k: usize,
    ) -> Result<Vec<Hit>> {
        let mut stmt = conn.prepare_cached(CHUNK_SQL)?;
        let mut first =
            conn.prepare_cached("SELECT id FROM chunks WHERE file_id = ?1 ORDER BY id LIMIT 1")?;
        Ok(self
            .named(conn, query, scope, filter)?
            .into_iter()
            .take(k)
            .filter_map(|(file, _)| {
                let id = first.query_row([file], |r| r.get(0)).ok()?;
                let mut hit = chunk(&mut stmt, id)?.hit;
                hit.loc.clear();
                hit.score = date_score(filter, &hit);
                Some(hit)
            })
            .collect())
    }

    /// Collects common folders and extensions present in the index for value autofill.
    pub fn filter_facets(&self, conn: &Connection, roots: &[PathBuf]) -> Result<FilterFacets> {
        if let Some((cached_roots, cached, computed_at)) = self.facets.read().unwrap().as_ref()
            && cached_roots.as_slice() == roots
            && computed_at.elapsed() < FACET_TTL
        {
            return Ok(cached.clone());
        }
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty());
        let mut ext_counts: HashMap<String, usize> = HashMap::new();
        let mut dir_counts: HashMap<String, usize> = HashMap::new();
        let mut tally = |raw: &str| {
            let path = Path::new(raw);
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                let ext = ext.to_ascii_lowercase();
                if (1..=12).contains(&ext.len()) {
                    *ext_counts.entry(ext).or_default() += 1;
                }
            }
            if let Some(parent) = path.parent() {
                let comps = relative_dir_components(parent, home.as_deref(), roots);
                if let Some(c0) = comps.first() {
                    *dir_counts.entry(c0.clone()).or_default() += 1;
                }
                if comps.len() >= 2 {
                    *dir_counts
                        .entry(format!("{}/{}", comps[0], comps[1]))
                        .or_default() += 1;
                }
                if comps.len() == 3 {
                    *dir_counts
                        .entry(format!("{}/{}/{}", comps[0], comps[1], comps[2]))
                        .or_default() += 1;
                }
            }
        };
        if let Some(files) = self.files.read().unwrap().as_ref() {
            for row in files.values() {
                tally(&row.path_str);
            }
        } else {
            let mut stmt = conn.prepare_cached("SELECT path FROM files")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                tally(r.get_ref(0)?.as_str()?);
            }
        }
        let mut exts: Vec<(String, usize)> = ext_counts.into_iter().collect();
        exts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        exts.truncate(40);
        let mut folders: Vec<(String, usize)> = dir_counts.into_iter().collect();
        folders.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        folders.truncate(80);
        let out = FilterFacets { folders, exts };
        *self.facets.write().unwrap() = Some((roots.to_vec(), out.clone(), Instant::now()));
        Ok(out)
    }

    /// Files matching `scope` and `filter`, newest first, without invoking the model.
    pub fn filtered(
        &self,
        conn: &Connection,
        scope: Scope,
        filter: &Filter,
        k: usize,
    ) -> Result<Vec<Hit>> {
        let mut stmt = conn.prepare_cached(CHUNK_SQL)?;
        let mut first =
            conn.prepare_cached("SELECT id FROM chunks WHERE file_id = ?1 ORDER BY id LIMIT 1")?;
        let mut files =
            conn.prepare_cached("SELECT id, path, mtime, code FROM files ORDER BY mtime DESC")?;
        let mut rows = files.query([])?;
        let mut hits = Vec::new();
        while let Some(r) = rows.next()? {
            let file_id: i64 = r.get(0)?;
            let path = PathBuf::from(r.get::<_, String>(1)?);
            let mtime: i64 = r.get(2)?;
            let code: bool = r.get(3)?;
            if !scope.holds(Scope::of(&path, code)) || !filter.matches(&path, mtime) {
                continue;
            }
            if let Ok(chunk_id) = first.query_row([file_id], |r| r.get::<_, i64>(0))
                && let Some(mut hit) = chunk(&mut stmt, chunk_id).map(|c| c.hit)
            {
                hit.loc.clear();
                hits.push(hit);
                if hits.len() >= k {
                    break;
                }
            }
        }
        Ok(hits)
    }

    /// Files by when they were last opened from here or modified, newest first; without the
    /// model. Of the code index, only files that were opened. Every word of `words` must start
    /// a word of the name, or all of them be in one passage.
    pub fn recent(
        &self,
        conn: &Connection,
        words: &str,
        filter: &Filter,
        opened: &BTreeMap<String, i64>,
        k: usize,
    ) -> Result<Vec<Hit>> {
        let terms: Vec<String> = words
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect();
        // Each file's first passage with all the words.
        let mut passages: HashMap<i64, i64> = HashMap::new();
        if !terms.is_empty() {
            let all: Vec<String> = terms.iter().map(|w| fts_term(w, true)).collect();
            let mut stmt = conn.prepare_cached(
                "SELECT c.file_id, MIN(c.id) FROM chunks_fts JOIN chunks c ON c.id = chunks_fts.rowid
                 WHERE chunks_fts MATCH ?1 GROUP BY c.file_id",
            )?;
            let rows = stmt.query_map([all.join(" ")], |r| Ok((r.get(0)?, r.get(1)?)))?;
            passages = rows.collect::<rusqlite::Result<_>>()?;
        }
        self.ensure_files(conn)?;
        let mut found = {
            let guard = self.files.read().unwrap();
            let files = guard.as_ref().expect("ensure_files populated files");
            let mut found = Vec::new();
            for (&file, row) in files {
                let used = opened.get(&row.path_str).copied();
                if (used.is_none() && row.scope == Scope::Code)
                    || !filter.matches(row.path(), row.mtime)
                {
                    continue;
                }
                let named = terms.iter().all(|t| {
                    row.name_lower
                        .split(|c: char| !c.is_alphanumeric())
                        .any(|w| w.starts_with(t.as_str()))
                });
                let passage = passages.get(&file).copied();
                if named || passage.is_some() {
                    found.push((used.unwrap_or(0).max(row.mtime), file, passage));
                }
            }
            found
        };
        if k > 0 && found.len() > k {
            found.select_nth_unstable_by_key(k - 1, |(when, file, _)| {
                (std::cmp::Reverse(*when), *file)
            });
            found.truncate(k);
        }
        found.sort_by_key(|(when, file, _)| (std::cmp::Reverse(*when), *file));
        let mut stmt = conn.prepare_cached(CHUNK_SQL)?;
        let mut first =
            conn.prepare_cached("SELECT id FROM chunks WHERE file_id = ?1 ORDER BY id LIMIT 1")?;
        Ok(found
            .into_iter()
            .filter_map(|(_, file, passage)| {
                let id = match passage {
                    Some(id) => id,
                    None => first.query_row([file], |r| r.get(0)).ok()?,
                };
                let mut hit = chunk(&mut stmt, id)?.hit;
                if passage.is_none() {
                    hit.loc.clear();
                }
                Some(hit)
            })
            .take(k)
            .collect())
    }

    /// File ids eligible under `scope` and `filter`. `None` means `scope.holds` alone applies.
    fn allowed_files(
        &self,
        conn: &Connection,
        scope: Scope,
        filter: &Filter,
    ) -> Result<Option<HashSet<i64>>> {
        if filter.is_empty() && !scope.is_media() {
            return Ok(None);
        }
        self.ensure_files(conn)?;
        let guard = self.files.read().unwrap();
        let files = guard.as_ref().expect("ensure_files populated files");
        let ids = files
            .iter()
            .filter(|(_, row)| {
                scope.holds(row.scope)
                    && (filter.is_empty() || filter.matches(row.path(), row.mtime))
            })
            .map(|(id, _)| *id)
            .collect();
        Ok(Some(ids))
    }

    /// Files whose name has, for every query word, a word starting with it.
    fn named(
        &self,
        conn: &Connection,
        query: &str,
        scope: Scope,
        filter: &Filter,
    ) -> Result<Vec<(i64, PathBuf)>> {
        let terms: Vec<String> = query
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect();
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_files(conn)?;
        let mut found = {
            let guard = self.files.read().unwrap();
            let files = guard.as_ref().expect("ensure_files populated files");
            let mut found = Vec::new();
            for (&id, row) in files {
                if !scope.holds(row.scope) {
                    continue;
                }
                let has = |t: &String| {
                    row.name_lower
                        .split(|c: char| !c.is_alphanumeric())
                        .any(|w| w.starts_with(t.as_str()))
                };
                if terms.iter().all(has) && filter.matches(row.path(), row.mtime) {
                    let other_days = !filter.prefers(row.path(), row.mtime);
                    let rank = (other_days, row.name_lower.len(), -row.mtime);
                    found.push((rank, id, row.path().to_path_buf()));
                }
            }
            found
        };
        found.sort();
        Ok(found.into_iter().map(|(_, id, path)| (id, path)).collect())
    }

    /// Best chunk per file, best files first. `query_vec` is a full `DIMS` vector;
    /// `words` feed the keyword and name boosts, `filter.prefer` the date one; `exclude` drops
    /// one file (search by example).
    #[expect(
        clippy::too_many_arguments,
        reason = "internal retrieval entry taking connection, vector, query, scope, filter, exclude, and limit"
    )]
    pub fn search(
        &self,
        conn: &Connection,
        query_vec: &[f32],
        words: &str,
        scope: Scope,
        filter: &Filter,
        exclude: Option<&Path>,
        k: usize,
    ) -> Result<Vec<Hit>> {
        schema::same_model(conn, self.model.as_ref())?;
        self.ensure_mem(conn)?;
        let (q_scale, q_i8) = quantize_short_f32(query_vec);
        let within_files = self.allowed_files(conn, scope, filter)?;
        // A long video is many chunks, so a long list needs a longer shortlist.
        let shortlist = SHORTLIST.max(4 * k);
        let mut ids: Vec<i64> = {
            let guard = self.mem.read().unwrap();
            let mem = guard.as_ref().expect("ensure_mem populated mem");
            let mut scored: Vec<(f32, i64)> = mem
                .vecs
                .as_chunks::<SHORT>()
                .0
                .iter()
                .enumerate()
                .filter(|(i, _)| {
                    // `file_ids[i] == -1`: tombstone; zero scale: unembedded or model mismatch.
                    mem.file_ids[*i] != -1
                        && mem.scales[*i] != 0.0
                        && scope.holds(mem.scopes[*i])
                        && within_files
                            .as_ref()
                            .is_none_or(|allowed| allowed.contains(&mem.file_ids[*i]))
                })
                // Boosted before the cut too: many files are too alike for it to keep the right days.
                .map(|(i, v)| {
                    let date = if filter
                        .prefer
                        .as_ref()
                        .is_some_and(|p| p.contains(&mem.dates[i]))
                    {
                        filter.date_boost()
                    } else {
                        0.0
                    };
                    let sim = dot_i8(&q_i8, v) as f32 * (q_scale * mem.scales[i]);
                    (sim + date, mem.ids[i])
                })
                .collect();
            let n = scored.len().min(shortlist);
            if n > 0 {
                scored.select_nth_unstable_by(n - 1, |a, b| b.0.total_cmp(&a.0));
            }
            scored[..n].iter().map(|s| s.1).collect()
        };
        let keyword_hits: HashSet<i64> = fts(conn, words, false, scope, within_files.as_ref())?
            .into_iter()
            .collect();
        let exact_terms: Vec<String> = words
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.chars().count() > 1)
            .map(str::to_lowercase)
            .collect();
        ids.extend(&keyword_hits);
        let mut name_hits = HashSet::new();
        let mut of_file =
            conn.prepare_cached("SELECT id FROM chunks WHERE file_id = ?1 LIMIT ?2")?;
        for (file, path) in self
            .named(conn, words, scope, filter)?
            .into_iter()
            .take(NAMED)
        {
            for id in of_file.query_map(params![file, NAMED_CHUNKS], |r| r.get(0))? {
                ids.push(id?);
            }
            name_hits.insert(path);
        }

        struct Candidate {
            hit: Hit,
            best_vec: Vec<f32>,
            matches: Vec<Match>,
        }

        let mut best: HashMap<PathBuf, Candidate> = HashMap::new();
        let mut seen_ids = HashSet::new();
        let mut stmt = conn.prepare_cached(CHUNK_SQL)?;
        for id in ids {
            if !seen_ids.insert(id) {
                continue;
            }
            let Some(Chunk {
                mut hit,
                vec,
                code: is_code,
            }) = chunk(&mut stmt, id)
            else {
                continue; // removed since the shortlist was taken
            };
            if !scope.holds(Scope::of(&hit.path, is_code))
                || !filter.matches(&hit.path, hit.mtime)
                || exclude.is_some_and(|e| hit.path == e)
            {
                continue;
            }
            let mut boost = date_score(filter, &hit);
            if keyword_hits.contains(&id) || chunk_has_all_terms(&hit.text, &exact_terms) {
                boost += KEYWORD_BOOST;
            }
            if name_hits.contains(&hit.path) {
                boost += NAME_BOOST;
            }
            let vec = from_blob(&vec);
            hit.score = dot(query_vec, &vec) + boost;
            let is_image = extract::modality(&hit.path) == Some(Modality::Image);
            match best.get_mut(&hit.path) {
                Some(cand) => {
                    record_match(
                        &mut cand.matches,
                        &hit.path,
                        hit.loc.clone(),
                        hit.text.clone(),
                        hit.score,
                        is_image,
                    );
                    if hit.score > cand.hit.score {
                        cand.hit.score = hit.score;
                        cand.best_vec = vec;
                    }
                }
                None => {
                    let mut matches = Vec::new();
                    record_match(
                        &mut matches,
                        &hit.path,
                        hit.loc.clone(),
                        hit.text.clone(),
                        hit.score,
                        is_image,
                    );
                    best.insert(
                        hit.path.clone(),
                        Candidate {
                            hit,
                            best_vec: vec,
                            matches,
                        },
                    );
                }
            }
        }
        let mut ranked: Vec<(Hit, Vec<f32>)> = best
            .into_values()
            .map(|mut cand| {
                cand.matches.sort_by(|a, b| b.score.total_cmp(&a.score));
                cand.matches.truncate(MAX_MATCHES);
                if let Some(top) = cand.matches.first() {
                    cand.hit.loc = top.loc.clone();
                    cand.hit.text = top.text.clone();
                    cand.hit.score = top.score;
                }
                cand.hit.matches = cand.matches;
                (cand.hit, cand.best_vec)
            })
            .collect();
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

fn record_match(
    matches: &mut Vec<Match>,
    path: &Path,
    loc: String,
    text: String,
    score: f32,
    single_only: bool,
) {
    if single_only {
        if let Some(first) = matches.first_mut() {
            if score > first.score {
                *first = Match { loc, text, score };
            }
        } else {
            matches.push(Match { loc, text, score });
        }
        return;
    }
    let is_real = |t: &str| !t.trim().is_empty() && path.file_name() != Some(t.as_ref());
    if let Some(existing) = matches.iter_mut().find(|m| m.loc == loc) {
        let keep_new_text = match (is_real(&text), is_real(&existing.text)) {
            (true, false) => true,
            (false, true) => false,
            _ => score > existing.score,
        };
        if keep_new_text {
            existing.text = text;
        }
        if score > existing.score {
            existing.score = score;
        }
    } else {
        matches.push(Match { loc, text, score });
    }
}

fn relative_dir_components(parent: &Path, home: Option<&Path>, roots: &[PathBuf]) -> Vec<String> {
    use std::path::Component;
    if let Some(h) = home
        && parent.starts_with(h)
        && let Ok(rel) = parent.strip_prefix(h)
    {
        return rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
    }
    if let Some(root) = roots
        .iter()
        .filter(|r| parent.starts_with(r))
        .max_by_key(|r| r.as_os_str().len())
        && let Ok(rel) = parent.strip_prefix(root)
    {
        let mut out = Vec::new();
        if let Some(name) = root.file_name() {
            let name = name.to_string_lossy();
            if !name.is_empty() {
                out.push(name.into_owned());
            }
        }
        out.extend(rel.components().filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        }));
        return out;
    }
    parent
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

/// `Filter::date_boost` if plain date words ask for this file's days, else nothing.
fn date_score(filter: &Filter, hit: &Hit) -> f32 {
    if filter.prefers(&hit.path, hit.mtime) {
        filter.date_boost()
    } else {
        0.0
    }
}

impl Mem {
    fn live_count(&self) -> usize {
        self.ids.len().saturating_sub(self.dead)
    }

    fn forget(&mut self, ids: &HashSet<i64>) {
        if ids.is_empty() || self.ids.is_empty() {
            return;
        }
        if ids.len() <= 64 {
            for &id in ids {
                if let Ok(i) = self.ids.binary_search(&id)
                    && self.file_ids[i] != -1
                {
                    self.file_ids[i] = -1;
                    self.scales[i] = 0.0;
                    self.dead += 1;
                }
            }
        } else {
            for i in 0..self.ids.len() {
                if self.file_ids[i] != -1 && ids.contains(&self.ids[i]) {
                    self.file_ids[i] = -1;
                    self.scales[i] = 0.0;
                    self.dead += 1;
                }
            }
        }
        if self.dead * 10 > self.ids.len() {
            self.compact();
        }
    }

    fn compact(&mut self) {
        let mut keep = 0;
        for i in 0..self.ids.len() {
            if self.file_ids[i] != -1 {
                if keep != i {
                    self.ids[keep] = self.ids[i];
                    self.file_ids[keep] = self.file_ids[i];
                    self.scopes[keep] = self.scopes[i];
                    self.dates[keep] = self.dates[i];
                    self.scales[keep] = self.scales[i];
                    self.vecs
                        .copy_within(i * SHORT..(i + 1) * SHORT, keep * SHORT);
                }
                keep += 1;
            }
        }
        self.ids.truncate(keep);
        self.file_ids.truncate(keep);
        self.scopes.truncate(keep);
        self.dates.truncate(keep);
        self.scales.truncate(keep);
        self.vecs.truncate(keep * SHORT);
        self.dead = 0;
        if self.ids.capacity() > keep.saturating_mul(2) && self.ids.capacity() > 4096 {
            self.ids.shrink_to_fit();
            self.file_ids.shrink_to_fit();
            self.scopes.shrink_to_fit();
            self.dates.shrink_to_fit();
            self.scales.shrink_to_fit();
            self.vecs.shrink_to_fit();
        }
    }

    fn push(
        &mut self,
        id: i64,
        file_id: i64,
        scope: Scope,
        date: i64,
        scale: f32,
        vec: &[i8; SHORT],
    ) {
        // Guard against a concurrent `ensure_mem()` having loaded this post-commit row already.
        if self.ids.last().is_some_and(|&last| id <= last) {
            match self.ids.binary_search(&id) {
                Ok(i) => {
                    if self.file_ids[i] == -1 {
                        self.dead = self.dead.saturating_sub(1);
                    }
                    self.file_ids[i] = file_id;
                    self.scopes[i] = scope;
                    self.dates[i] = date;
                    self.scales[i] = scale;
                    self.vecs[i * SHORT..(i + 1) * SHORT].copy_from_slice(vec);
                }
                Err(pos) => {
                    self.ids.insert(pos, id);
                    self.file_ids.insert(pos, file_id);
                    self.scopes.insert(pos, scope);
                    self.dates.insert(pos, date);
                    self.scales.insert(pos, scale);
                    let byte_pos = pos * SHORT;
                    self.vecs.splice(byte_pos..byte_pos, vec.iter().copied());
                }
            }
            return;
        }
        self.ids.push(id);
        self.file_ids.push(file_id);
        self.scopes.push(scope);
        self.dates.push(date);
        self.scales.push(scale);
        self.vecs.extend_from_slice(vec);
    }
}

struct ImmediateTx<'a> {
    conn: &'a Connection,
    committed: bool,
}

impl<'a> ImmediateTx<'a> {
    fn begin(conn: &'a Connection) -> Result<Self> {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(Self {
            conn,
            committed: false,
        })
    }

    fn commit(mut self) -> Result<()> {
        self.conn.execute_batch("COMMIT")?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for ImmediateTx<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

/// Inclusive lower / exclusive upper UTF-8 bounds for paths directly inside `dir/`,
/// allowing SQLite to use the `files(path)` B-tree index instead of a full-table scan.
fn dir_bounds(dir: &Path) -> (String, String) {
    let base = dir.to_string_lossy();
    let trimmed = base.trim_end_matches('/');
    (format!("{trimmed}/"), format!("{trimmed}0"))
}

fn remove_file_rows(conn: &Connection, path: &Path) -> Result<(Vec<i64>, Option<i64>)> {
    let p = path.to_string_lossy();
    let fid: Option<i64> = conn
        .prepare_cached("SELECT id FROM files WHERE path = ?1")?
        .query_row([p.as_ref()], |r| r.get(0))
        .ok();
    let Some(fid) = fid else {
        return Ok((Vec::new(), None));
    };
    let mut stmt = conn.prepare_cached("SELECT id FROM chunks WHERE file_id = ?1")?;
    let cids: Vec<i64> = stmt
        .query_map([fid], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    conn.prepare_cached("DELETE FROM files WHERE id = ?1")?
        .execute([fid])?;
    Ok((cids, Some(fid)))
}

fn remove_dir_rows(conn: &Connection, path: &Path) -> Result<(Vec<i64>, Vec<i64>)> {
    let (lo, hi) = dir_bounds(path);
    let mut f_stmt = conn.prepare_cached("SELECT id FROM files WHERE path >= ?1 AND path < ?2")?;
    let fids: Vec<i64> = f_stmt
        .query_map(params![lo, hi], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if fids.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut c_stmt = conn.prepare_cached(
        "SELECT c.id FROM chunks c JOIN files f ON f.id = c.file_id WHERE f.path >= ?1 AND f.path < ?2",
    )?;
    let cids: Vec<i64> = c_stmt
        .query_map(params![lo, hi], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    conn.prepare_cached("DELETE FROM files WHERE path >= ?1 AND path < ?2")?
        .execute(params![lo, hi])?;
    Ok((cids, fids))
}

struct Chunk {
    /// `score` and `similar` are left for the caller.
    hit: Hit,
    vec: Vec<u8>,
    code: bool,
}

/// One row of `CHUNK_SQL`.
fn chunk(stmt: &mut Statement, id: i64) -> Option<Chunk> {
    stmt.query_row([id], |r| {
        Ok(Chunk {
            hit: Hit {
                path: r.get::<_, String>(0)?.into(),
                loc: r.get(1)?,
                text: r.get(2)?,
                score: 0.0,
                mtime: r.get(5)?,
                similar: Vec::new(),
                matches: Vec::new(),
            },
            vec: r.get(3)?,
            code: r.get(4)?,
        })
    })
    .ok()
}

/// Moves rows between the document and `code:` indexes when the rule for a path changed
/// (a repository's files used to count as documents). Vectors are kept.
fn reclassify(conn: &Connection) -> Result<()> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut repo_cache: HashMap<PathBuf, bool> = HashMap::new();
    let mut in_repo = |path: &Path| -> bool {
        let Some(parent) = path.parent() else {
            return false;
        };
        let mut chain = Vec::new();
        let mut cur = Some(parent);
        let mut found = false;
        while let Some(dir) = cur {
            if home.as_deref() == Some(dir) {
                break;
            }
            if let Some(&cached) = repo_cache.get(dir) {
                found = cached;
                break;
            }
            chain.push(dir.to_path_buf());
            if dir.join(".git").exists() {
                found = true;
                break;
            }
            cur = dir.parent();
        }
        for d in chain {
            repo_cache.insert(d, found);
        }
        found
    };

    let mut moved: Vec<(i64, bool)> = Vec::new();
    let mut stmt = conn.prepare("SELECT id, path, code FROM files")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let raw: String = row.get(1)?;
        let path = Path::new(&raw);
        let code = extract::is_code(path) || in_repo(path);
        if code != row.get::<_, bool>(2)? {
            moved.push((row.get(0)?, code));
        }
    }
    drop(rows);
    if moved.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    for (id, code) in moved {
        tx.execute(
            "UPDATE files SET code = ?1 WHERE id = ?2",
            params![code, id],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn fts_term(word: &str, prefix: bool) -> String {
    if prefix && word.chars().count() >= MIN_PREFIX_CHARS {
        format!("\"{word}\"*")
    } else {
        format!("\"{word}\"")
    }
}

fn chunk_has_all_terms(text: &str, terms: &[String]) -> bool {
    if terms.is_empty() {
        return false;
    }
    if text.is_ascii() && terms.iter().all(|t| t.is_ascii()) {
        return terms.iter().all(|term| {
            text.split(|c: char| !c.is_alphanumeric())
                .any(|w| w.eq_ignore_ascii_case(term))
        });
    }
    let lower = text.to_lowercase();
    terms.iter().all(|term| {
        lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| w == term)
    })
}

/// Chunk ids containing every word of the query (FTS5, implicit AND) scoped by `code`,
/// restricted to `within_files` if given. With `prefix`, words `>= 3` chars match prefixes
/// and results come ranked best first.
fn fts(
    conn: &Connection,
    words: &str,
    prefix: bool,
    scope: Scope,
    within_files: Option<&HashSet<i64>>,
) -> Result<Vec<i64>> {
    let terms: Vec<String> = words
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() > 1)
        .map(|w| fts_term(w, prefix))
        .collect();
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let order = if prefix {
        "ORDER BY chunks_fts.rank"
    } else {
        ""
    };
    let code = scope == Scope::Code;
    let query = terms.join(" ");
    match within_files {
        None => {
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT chunks_fts.rowid
                 FROM chunks_fts
                 JOIN chunks c ON c.id = chunks_fts.rowid
                 JOIN files f ON f.id = c.file_id
                 WHERE chunks_fts MATCH ?1 AND f.code = ?2
                 {order}
                 LIMIT ?3"
            ))?;
            let ids = stmt
                .query_map(params![query, code, FTS_HITS as i64], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(ids)
        }
        Some(within) => {
            if within.is_empty() {
                return Ok(Vec::new());
            }
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT chunks_fts.rowid, c.file_id
                 FROM chunks_fts
                 JOIN chunks c ON c.id = chunks_fts.rowid
                 JOIN files f ON f.id = c.file_id
                 WHERE chunks_fts MATCH ?1 AND f.code = ?2
                 {order}"
            ))?;
            let mut rows = stmt.query(params![query, code])?;
            let mut ids = Vec::new();
            while let Some(r) = rows.next()? {
                let id: i64 = r.get(0)?;
                let fid: i64 = r.get(1)?;
                if within.contains(&fid) {
                    ids.push(id);
                    if ids.len() >= FTS_HITS {
                        break;
                    }
                }
            }
            Ok(ids)
        }
    }
}

fn quantize_short_f32(v: &[f32]) -> (f32, [i8; SHORT]) {
    let n_dims = SHORT.min(v.len());
    let norm = v[..n_dims].iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm == 0.0 || !norm.is_finite() {
        return (0.0, [0; SHORT]);
    }
    let mut vals = [0.0f32; SHORT];
    let mut max_abs = 0.0f32;
    for (dst, &x) in vals.iter_mut().zip(&v[..n_dims]) {
        let u = x / norm;
        max_abs = max_abs.max(u.abs());
        *dst = u;
    }
    if max_abs == 0.0 {
        return (0.0, [0; SHORT]);
    }
    let scale = max_abs / 127.0;
    let inv = 127.0 / max_abs;
    let mut q = [0i8; SHORT];
    for (dst, &u) in q.iter_mut().zip(&vals) {
        *dst = (u * inv).round().clamp(-127.0, 127.0) as i8;
    }
    (scale, q)
}

fn quantize_short(raw: &[u8]) -> (f32, [i8; SHORT]) {
    let mut buf = [0.0f32; SHORT];
    for (dst, chunk) in buf.iter_mut().zip(raw.as_chunks::<4>().0) {
        *dst = f32::from_le_bytes(*chunk);
    }
    quantize_short_f32(&buf)
}

fn dot_i8(a: &[i8; SHORT], b: &[i8; SHORT]) -> i32 {
    a.iter()
        .zip(b)
        .map(|(&x, &y)| i32::from(x) * i32::from(y))
        .sum()
}

pub(crate) fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

pub(crate) fn to_blob(v: &[f32]) -> Vec<u8> {
    debug_assert_eq!(v.len(), DIMS);
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

pub(crate) fn from_blob(b: &[u8]) -> Vec<f32> {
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

    fn one(path: &str, text: &str) -> (PathBuf, [Piece; 1]) {
        let piece = Piece {
            loc: "L1".into(),
            text: text.into(),
            media: None,
        };
        (path.into(), [piece])
    }

    fn searched(store: &Store) -> Result<Vec<Hit>> {
        let none = Filter::default();
        let conn = store.conn()?;
        store.search(&conn, &unit(0), "", Scope::Files, &none, None, 10)
    }

    #[test]
    fn unversioned_databases_upgrade_in_place_and_newer_ones_are_refused() {
        let dir = std::env::temp_dir().join(format!("wg-migrate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, mods) in [("old.db", false), ("mods.db", true)] {
            let db = dir.join(name);
            let _ = std::fs::remove_file(&db);
            let old = Connection::open(&db).unwrap();
            old.execute_batch("PRAGMA journal_mode = WAL").unwrap();
            old.execute_batch(SCHEMA).unwrap();
            if !mods {
                old.execute_batch("ALTER TABLE files DROP COLUMN mods")
                    .unwrap();
            }
            let file =
                "INSERT INTO files(id, path, mtime, size, code) VALUES (1, '/d/a.md', 5, 6, 0)";
            old.execute(file, []).unwrap();
            let chunk =
                "INSERT INTO chunks(file_id, loc, text, vec) VALUES (1, 'L1', 'apples', ?1)";
            old.execute(chunk, [to_blob(&unit(0))]).unwrap();
            drop(old);

            // Twice: the second open has nothing left to do.
            for _ in 0..2 {
                let store = Store::open(&db).unwrap();
                let conn = store.conn().unwrap();
                let stamp = Stamp {
                    mtime: 5,
                    size: 6,
                    mods: 0,
                };
                let known = HashMap::from([(PathBuf::from("/d/a.md"), stamp)]);
                assert_eq!(store.known(&conn).unwrap(), known, "{name}");
                assert_eq!(searched(&store).unwrap()[0].score, 1.0, "{name}");
                let none = Filter::default();
                let quick = store.quick(&conn, "apples", Scope::Files, &none, 9);
                assert_eq!(quick.unwrap().words.len(), 1, "{name}");
                let version = conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0));
                assert_eq!(version.unwrap(), MIGRATIONS.len() as i64);
            }

            let newer = Connection::open(&db).unwrap();
            newer.execute_batch("PRAGMA user_version = 99").unwrap();
            drop(newer);
            let before = std::fs::read(&db).unwrap();
            let refused = Store::open(&db).err().unwrap().to_string();
            assert!(refused.contains("newer where-gemma"), "{refused}");
            assert!(std::fs::read(&db).unwrap() == before, "{name} was touched");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_a_different_model_rebuilds_and_vectors_never_mix() {
        let dir = std::env::temp_dir().join(format!("wg-model-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("t.db");
        let _ = std::fs::remove_file(&db);
        let open = |model: &str, projector: Option<&str>| {
            let mut store = Store::open(&db).unwrap();
            store.model = Some(Identity {
                model: model.into(),
                projector: projector.map(Into::into),
            });
            store
        };
        let stamp = Stamp {
            mtime: 1,
            size: 1,
            mods: 0,
        };
        let put = |store: &Store| {
            let (path, pieces) = one("/d/apples.md", "pears");
            let mut conn = store.conn().unwrap();
            store.put(&mut conn, &path, stamp, false, &pieces, &[unit(0)])
        };
        // Vectors from before the record: the first model to adopt them keeps them.
        put(&Store::open(&db).unwrap()).unwrap();
        let first = open("a", Some("p"));
        first.adopt_model().unwrap();
        assert_eq!(searched(&first).unwrap().len(), 1);
        // The same model, also without its projector, or none identified at all.
        for same in [
            open("a", Some("p")),
            open("a", None),
            Store::open(&db).unwrap(),
        ] {
            same.adopt_model().unwrap();
            assert_eq!(searched(&same).unwrap().len(), 1);
        }

        // Another model: refused until adopted, then nothing old is matched by meaning.
        let other = open("b", Some("p"));
        assert!(searched(&other).is_err() && put(&other).is_err());
        other.adopt_model().unwrap();
        let rebuilt = |store: &Store| {
            assert!(searched(store).unwrap().is_empty());
            let conn = store.conn().unwrap();
            assert_eq!(
                store.stamp(&conn, Path::new("/d/apples.md")).unwrap().mods,
                -1
            );
            let none = Filter::default();
            let quick = store
                .quick(&conn, "apples", Scope::Files, &none, 9)
                .unwrap();
            assert_eq!(quick.names.len(), 1, "still found by name");
            let quick = store.quick(&conn, "pears", Scope::Files, &none, 9).unwrap();
            assert_eq!(quick.words.len(), 1, "and by words");
        };
        rebuilt(&other);
        rebuilt(&open("b", Some("p")));
        assert!(searched(&first).is_err() && put(&first).is_err());
        put(&other).unwrap();
        assert_eq!(searched(&other).unwrap().len(), 1);

        // So does another projector, even with the old one gone in between.
        open("b", None).adopt_model().unwrap();
        let projected = open("b", Some("q"));
        projected.adopt_model().unwrap();
        rebuilt(&projected);
        std::fs::remove_dir_all(&dir).unwrap();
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

        let count = |dir: Option<&str>| store.file_count(&conn, dir.map(Path::new)).unwrap();
        // `/dx` isn't under `/d`.
        assert_eq!(
            (count(None), count(Some("/d")), count(Some("/d/"))),
            (4, 3, 3)
        );

        let none = Filter::default();
        let hits = store
            .search(&conn, &unit(1), "", Scope::Files, &none, None, 10)
            .unwrap();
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
        let hits = store
            .search(&conn, &unit(1), "", Scope::Files, &none, None, 10)
            .unwrap();
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].similar.len(), 1);
        store.remove(&conn, Path::new("/d/b copy.md")).unwrap();

        // Keyword boost lifts an exact match over an equal semantic score.
        let mut mid = vec![0.0; DIMS];
        mid[0] = 0.5f32.sqrt();
        mid[1] = 0.5f32.sqrt();
        let hits = store
            .search(&conn, &mid, "apples", Scope::Files, &none, None, 10)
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

    #[test]
    fn names_and_prefixes_match_without_the_model() {
        let dir = std::env::temp_dir().join(format!("wg-quick-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("t.db");
        let _ = std::fs::remove_file(&db);
        let store = Store::open(&db).unwrap();
        let mut conn = store.conn().unwrap();
        let files = [
            ("/d/tax_2024_checklist.md", false, "receipts and forms", 0),
            ("/d/scan_0042.txt", false, "dentist invoice, taxes paid", 1),
            ("/d/taxes.py", true, "def total(): pass", 2),
        ];
        for (path, code, text, hot) in files {
            let piece = Piece {
                loc: "L1".into(),
                text: text.into(),
                media: None,
            };
            let stamp = Stamp {
                mtime: 1,
                size: 1,
                mods: 0,
            };
            store
                .put(
                    &mut conn,
                    Path::new(path),
                    stamp,
                    code,
                    &[piece],
                    &[unit(hot)],
                )
                .unwrap();
        }
        let names = |hits: &[Hit]| -> Vec<String> {
            hits.iter()
                .map(|h| h.path.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        let none = Filter::default();
        let quick = |q: &str, code| {
            let scope = if code { Scope::Code } else { Scope::Files };
            let found = store.quick(&conn, q, scope, &none, 10).unwrap();
            (names(&found.names), names(&found.words))
        };
        let only = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Name prefixes and text prefixes are told apart; code stays apart.
        assert_eq!(
            quick("Tax", false),
            (only(&["tax_2024_checklist.md"]), only(&["scan_0042.txt"]))
        );
        assert_eq!(
            quick("tax che", false),
            (only(&["tax_2024_checklist.md"]), only(&[]))
        );
        assert_eq!(quick("dent", false), (only(&[]), only(&["scan_0042.txt"])));
        assert_eq!(quick("tax", true), (only(&["taxes.py"]), only(&[])));
        assert_eq!(
            quick("ax", false),
            (only(&[]), only(&[])),
            "prefixes, not substrings"
        );
        assert_eq!(quick("  ", false), (only(&[]), only(&[])));
        // A name hit points at a passage only if one has the words.
        let loc = |q: &str| {
            store
                .quick(&conn, q, Scope::Files, &none, 10)
                .unwrap()
                .names[0]
                .loc
                .clone()
        };
        assert_eq!(loc("tax"), "", "the name alone");
        let mut more = store.conn().unwrap();
        let piece = Piece {
            loc: "L7".into(),
            text: "printable forms".into(),
            media: None,
        };
        let stamp = Stamp {
            mtime: 1,
            size: 1,
            mods: 0,
        };
        let path = Path::new("/d/forms.md");
        store
            .put(&mut more, path, stamp, false, &[piece], &[unit(4)])
            .unwrap();
        assert_eq!(loc("forms"), "L7", "the name and the text");
        // In the semantic search the name boost beats a weak vector match, not a strong one.
        let top = |vec: &[f32]| {
            let hits = store
                .search(&conn, vec, "checklist", Scope::Files, &none, None, 10)
                .unwrap();
            hits[0].path.clone()
        };
        assert_eq!(top(&unit(1)), Path::new("/d/scan_0042.txt"));
        let weak: Vec<f32> = unit(1).iter().map(|x| x * 0.1).collect();
        assert_eq!(top(&weak), Path::new("/d/tax_2024_checklist.md"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn date_words_lift_near_matches_from_those_days_only() {
        let dir = std::env::temp_dir().join(format!("wg-dates-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("t.db")).unwrap();
        let mut conn = store.conn().unwrap();
        // Everything was copied in later; one file's name says when it is from.
        let copied = 2_000_000_000;
        let mut put = |path: &str, text: &str, cos: f32, other: usize| {
            let mut vec = unit(0);
            vec[0] = cos;
            vec[other] = (1. - cos * cos).sqrt();
            let piece = Piece {
                loc: "L1".into(),
                text: text.into(),
                media: None,
            };
            let stamp = Stamp {
                mtime: copied,
                size: 1,
                mods: 0,
            };
            let path = Path::new(path);
            store
                .put(&mut conn, path, stamp, false, &[piece], &[vec])
                .unwrap();
        };
        // More alike files than the shortlist keeps, all a little closer than the one wanted.
        for i in 0..SHORTLIST + 50 {
            put(&format!("/d/note-{i}.md"), "minutes", 0.9, 1 + i % 200);
        }
        put("/d/best.md", "minutes", 0.95, 201);
        put("/d/scan_2025-03-14.md", "invoice minutes", 0.88, 202);
        put("/d/invoice.md", "invoice", 0.2, 203);
        put("/d/billing.md", "invoice invoice invoice", 0.2, 204);
        drop(put);
        let day = crate::index::filter::days_from_civil(2025, 3, 14) * 86_400;
        let spring = Filter {
            prefer: Some(day..day + 86_400),
            ..Filter::default()
        };
        let none = Filter::default();
        let names = |hits: Vec<Hit>| -> Vec<String> {
            let name = |h: &Hit| h.path.file_name().unwrap().to_string_lossy().into_owned();
            hits.iter().map(name).collect()
        };
        let top = |filter: &Filter| {
            let hits = store.search(&conn, &unit(0), "", Scope::Files, filter, None, 3);
            names(hits.unwrap())
        };
        let before = top(&none);
        assert!(before[0] == "best.md" && before[1..].iter().all(|n| n.starts_with("note-")));
        // Past the near matches (from beyond the shortlist), not past the clearly better one.
        assert_eq!(top(&spring)[..2], ["best.md", "scan_2025-03-14.md"]);
        // By name and by words: those days first, then as before.
        let quick = |filter: &Filter| {
            let found = store
                .quick(&conn, "invoice", Scope::Files, filter, 9)
                .unwrap();
            (names(found.names), names(found.words))
        };
        let (named, words) = quick(&none);
        assert_eq!(
            (named, words),
            (
                vec!["invoice.md".to_string()],
                vec!["billing.md".to_string(), "scan_2025-03-14.md".to_string()]
            )
        );
        assert_eq!(quick(&spring).1, ["scan_2025-03-14.md", "billing.md"]);
        put_named(&store, "/d/invoice_from_the_dentist_2025-03-14.pdf");
        let named = |filter: &Filter| quick(filter).0;
        assert_eq!(named(&none)[0], "invoice.md", "shortest first");
        assert_eq!(named(&spring)[0], "invoice_from_the_dentist_2025-03-14.pdf");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn put_named(store: &Store, path: &str) {
        let (path, pieces) = one(path, "nothing to see");
        let stamp = Stamp {
            mtime: 2_000_000_000,
            size: 1,
            mods: 0,
        };
        let mut conn = store.conn().unwrap();
        store
            .put(&mut conn, &path, stamp, false, &pieces, &[unit(300)])
            .unwrap();
    }

    #[test]
    fn prefixes_name_their_scope_only_at_the_start() {
        assert_eq!(Scope::split(":code"), Some((Scope::Code, "")));
        assert_eq!(
            Scope::split(" :code retry loop"),
            Some((Scope::Code, "retry loop"))
        );
        for (scope, words) in [
            (Scope::Code, "code c"),
            (Scope::Images, "images image i"),
            (Scope::Audio, "audio a"),
            (Scope::Video, "video videos v"),
            (Scope::Programs, "programs program apps app p"),
            (Scope::Clipboard, "clipboard clip cb"),
            (Scope::Windows, "windows window win"),
        ] {
            for word in words.split(' ') {
                let typed = format!(":{word} dog");
                assert_eq!(Scope::split(&typed), Some((scope, "dog")), "{word}");
            }
            assert_eq!(Scope::split(&scope.prefix()), Some((scope, "")));
        }
        assert_eq!(Scope::Files.prefix(), "");
        // What `prefix` writes back is the full name, whichever was typed.
        assert_eq!(Scope::Images.prefix(), ":images");
        for plain in [
            "code",
            ":codedog",
            "the :photo of",
            ":Video x",
            ":",
            "p",
            "a : b",
            "plan :a walk",
            "pv: x",
            // Only words.
            "photo: dog",
            "photos: dog",
            "picture: dog",
            "pictures: dog",
        ] {
            assert_eq!(Scope::split(plain), None, "{plain}");
        }
    }

    #[test]
    fn a_changed_trigger_replaces_the_built_in_ones() {
        let config = crate::config::parsed(r#"triggers = { code = [":src"] }"#);
        assert_eq!(
            Scope::split_by(":src foo", &config),
            Some((Scope::Code, "foo"))
        );
        assert_eq!(Scope::split_by(":c foo", &config), None);
        assert_eq!(Scope::split_by(":code foo", &config), None);
        assert_eq!(
            Scope::split_by(":i foo", &config),
            Some((Scope::Images, "foo"))
        );
    }

    #[test]
    fn media_scopes_filter_before_any_cut() {
        let dir = std::env::temp_dir().join(format!("wg-media-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("t.db");
        let _ = std::fs::remove_file(&db);
        let store = Store::open(&db).unwrap();
        let mut conn = store.conn().unwrap();
        let stamp = Stamp {
            mtime: 1,
            size: 1,
            mods: 0,
        };
        let mut put = |path: String, code: bool, text: &str, vec: Vec<f32>| {
            let piece = Piece {
                loc: "info".into(),
                text: text.into(),
                media: None,
            };
            store
                .put(&mut conn, Path::new(&path), stamp, code, &[piece], &[vec])
                .unwrap();
        };
        // Text that beats the media on every count, more of it than any cut keeps.
        for i in 0..SHORTLIST + 50 {
            let mut vec = unit(0);
            vec[1 + i % 200] = 0.4;
            put(format!("/d/beach-{i}.md"), false, "beach beach beach", vec);
        }
        let weak: Vec<f32> = (0..DIMS).map(|i| f32::from(i == 700)).collect();
        put("/d/beach.jpg".into(), false, "Camera beach", weak.clone());
        put("/d/beach.mp3".into(), false, "Title: beach", weak.clone());
        put("/d/beach.mp4".into(), false, "Title: beach", weak.clone());
        // Not images: a PDF (whatever was embedded for it), and an image inside a repository.
        put("/d/beach.pdf".into(), false, "beach", weak.clone());
        // A real repository: opening the store sorts files into the code index by that.
        std::fs::create_dir_all(dir.join("repo/.git")).unwrap();
        let in_repo = dir.join("repo/beach.png").to_string_lossy().into_owned();
        put(in_repo, true, "beach", weak.clone());
        drop(put);
        // Reopened, so the scopes are read back as well as added.
        let none = Filter::default();
        for store in [&Store::open(&db).unwrap(), &store] {
            for (scope, file) in [
                (Scope::Images, "/d/beach.jpg"),
                (Scope::Audio, "/d/beach.mp3"),
                (Scope::Video, "/d/beach.mp4"),
            ] {
                let only = vec![PathBuf::from(file)];
                let paths = |hits: Vec<Hit>| hits.into_iter().map(|h| h.path).collect::<Vec<_>>();
                let found = store.search(&conn, &unit(0), "beach", scope, &none, None, 40);
                assert_eq!(paths(found.unwrap()), only, "{scope:?} by meaning");
                let quick = store.quick(&conn, "beach", scope, &none, 40).unwrap();
                assert_eq!(paths(quick.names), only, "{scope:?} by name");
                // By words in its text alone.
                let word = if scope == Scope::Images {
                    "camera"
                } else {
                    "title"
                };
                let quick = store.quick(&conn, word, scope, &none, 40).unwrap();
                assert_eq!(paths(quick.words), only, "{scope:?} by words");
            }
            let all = store.search(&conn, &weak, "", Scope::Files, &none, None, 1000);
            assert!(all.unwrap().iter().all(|h| !h.path.starts_with(&dir)));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn filters_narrow_search_quick_and_filtered() {
        let dir = std::env::temp_dir().join(format!("wg-filter-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("t.db");
        let _ = std::fs::remove_file(&db);
        let store = Store::open(&db).unwrap();
        let mut conn = store.conn().unwrap();
        let mut put = |path: &str, mtime: i64, text: &str, vec: Vec<f32>| {
            let piece = Piece {
                loc: "p1".into(),
                text: text.into(),
                media: None,
            };
            let stamp = Stamp {
                mtime,
                size: 1,
                mods: 0,
            };
            store
                .put(&mut conn, Path::new(path), stamp, false, &[piece], &[vec])
                .unwrap();
        };
        // Flood the 256-d shortlist with non-matching .md files to verify pre-filtering.
        for i in 0..SHORTLIST + 30 {
            let mut vec = unit(0);
            vec[1 + i % 200] = 0.4;
            put(&format!("/docs/note-{i}.md"), 100, "invoice summary", vec);
        }
        let weak: Vec<f32> = (0..DIMS).map(|i| f32::from(i == 700)).collect();
        put("/downloads/dentist_old.pdf", 500, "invoice", weak.clone());
        put("/downloads/dentist_new.pdf", 900, "invoice", weak.clone());
        put("/docs/dentist_doc.pdf", 950, "invoice", weak.clone());
        drop(put);

        let (f, _) = crate::index::filter::parse("ext:pdf in:downloads after:1970", 1_000);
        let mut f_recent = f.clone();
        f_recent.after = Some(600);
        f_recent.before = Some(950);

        let hits = store
            .search(
                &conn,
                &unit(0),
                "invoice",
                Scope::Files,
                &f_recent,
                None,
                10,
            )
            .unwrap();
        assert_eq!(
            hits.iter().map(|h| h.path.as_path()).collect::<Vec<_>>(),
            [Path::new("/downloads/dentist_new.pdf")]
        );

        let quick = store
            .quick(&conn, "dentist", Scope::Files, &f_recent, 10)
            .unwrap();
        assert_eq!(
            quick
                .names
                .iter()
                .map(|h| h.path.as_path())
                .collect::<Vec<_>>(),
            [Path::new("/downloads/dentist_new.pdf")]
        );

        // Filter-only (no query words) returns matches newest first with loc cleared.
        let ordered = store.filtered(&conn, Scope::Files, &f, 10).unwrap();
        assert_eq!(
            ordered.iter().map(|h| h.path.as_path()).collect::<Vec<_>>(),
            [
                Path::new("/downloads/dentist_new.pdf"),
                Path::new("/downloads/dentist_old.pdf")
            ]
        );
        assert!(ordered.iter().all(|h| h.loc.is_empty()));

        // Negative inline filters work in search, quick, and filtered.
        let (neg, _) = crate::index::filter::parse("ext:pdf -in:docs", 1_000);
        let neg_hits = store
            .search(&conn, &unit(0), "invoice", Scope::Files, &neg, None, 10)
            .unwrap();
        // Both /downloads/ PDFs share `weak`, so `dentist_old` folds into `similar`.
        assert_eq!(neg_hits.len(), 1);
        assert!(neg_hits[0].path.to_string_lossy().contains("/downloads/"));
        assert_eq!(neg_hits[0].similar.len(), 1);
        assert!(
            neg_hits[0].similar[0]
                .to_string_lossy()
                .contains("/downloads/")
        );
        let neg_quick = store
            .quick(&conn, "dentist", Scope::Files, &neg, 10)
            .unwrap();
        assert_eq!(neg_quick.names.len(), 2);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn search_and_quick_collect_multiple_matches_and_facets() {
        let dir = std::env::temp_dir().join(format!("wg-multi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("t.db");
        let _ = std::fs::remove_file(&db);
        let store = Store::open(&db).unwrap();
        let mut conn = store.conn().unwrap();
        let stamp = Stamp {
            mtime: 100,
            size: 1,
            mods: 0,
        };

        // PDF with 6 distinct pages plus a rendered-page duplicate on p3 (whose text is filename).
        let mut pdf_pieces = Vec::new();
        let mut pdf_vecs = Vec::new();
        for p in 1..=6 {
            let mut vec = vec![0.0; DIMS];
            vec[0] = (10 - p) as f32 / 10.0;
            vec[1] = 0.2;
            pdf_pieces.push(Piece {
                loc: format!("p{p}"),
                text: format!("invoice detail on page {p}"),
                media: None,
            });
            pdf_vecs.push(vec);
        }
        // Page-image chunk at p3 with higher similarity and filename-only text.
        pdf_pieces.push(Piece {
            loc: "p3".into(),
            text: "report.pdf".into(),
            media: None,
        });
        pdf_vecs.push(unit(0));

        let pdf_path = dir.join("Docs/Taxes/report.pdf");
        store
            .put(&mut conn, &pdf_path, stamp, false, &pdf_pieces, &pdf_vecs)
            .unwrap();

        // Image should only ever keep 1 match even if both image & EXIF chunks match
        // (orthogonal dimension above DUPLICATE_COS keeps it separate from report.pdf).
        let mut img_vec = vec![0.0; DIMS];
        img_vec[0] = 0.8;
        img_vec[5] = 0.6;
        let jpg_path = dir.join("Photos/photo.jpg");
        store
            .put(
                &mut conn,
                &jpg_path,
                stamp,
                false,
                &[
                    Piece {
                        loc: "image".into(),
                        text: "photo.jpg".into(),
                        media: None,
                    },
                    Piece {
                        loc: "info".into(),
                        text: "Camera beach invoice".into(),
                        media: None,
                    },
                ],
                &[img_vec, unit(2)],
            )
            .unwrap();

        let none = Filter::default();
        let hits = store
            .search(&conn, &unit(0), "invoice", Scope::Files, &none, None, 10)
            .unwrap();
        let pdf_hit = hits.iter().find(|h| h.path == pdf_path).unwrap();
        assert_eq!(pdf_hit.match_count(), MAX_MATCHES);
        assert_eq!(pdf_hit.loc, "p3");
        // Merged p3 prefers extracted page text over filename-only text while keeping best score.
        assert_eq!(pdf_hit.text, "invoice detail on page 3");
        assert_eq!(pdf_hit.at_match(1).loc, "p1");
        assert_eq!(pdf_hit.at_match(4).loc, "p5");

        let img_hit = hits.iter().find(|h| h.path == jpg_path).unwrap();
        assert_eq!(img_hit.match_count(), 1);

        let quick = store
            .quick(&conn, "invoice", Scope::Files, &none, 10)
            .unwrap();
        let q_pdf = quick.words.iter().find(|h| h.path == pdf_path).unwrap();
        assert_eq!(q_pdf.match_count(), MAX_MATCHES);

        let facets = store
            .filter_facets(&conn, std::slice::from_ref(&dir))
            .unwrap();
        assert!(facets.exts.iter().any(|(e, n)| e == "pdf" && *n == 1));
        assert!(facets.exts.iter().any(|(e, n)| e == "jpg" && *n == 1));
        assert!(
            facets
                .folders
                .iter()
                .any(|(f, _)| f.ends_with("/Docs/Taxes"))
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recent_orders_by_open_or_change_and_keeps_words_and_filters() {
        let dir = std::env::temp_dir().join(format!("wg-recent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("t.db")).unwrap();
        let mut conn = store.conn().unwrap();
        for (i, (path, mtime, text)) in [
            ("/d/old-invoice.pdf", 10, "dentist"),
            ("/d/notes.md", 30, "the dentist invoice"),
            ("/d/photo.txt", 20, "a beach"),
            ("/d/main.rs", 40, "fn invoice() {}"),
        ]
        .into_iter()
        .enumerate()
        {
            let stamp = Stamp {
                mtime,
                size: 1,
                mods: 0,
            };
            let piece = Piece {
                loc: "L3".into(),
                text: text.into(),
                media: None,
            };
            let code = path.ends_with(".rs");
            store
                .put(
                    &mut conn,
                    Path::new(path),
                    stamp,
                    code,
                    &[piece],
                    &[unit(i)],
                )
                .unwrap();
        }
        let recent = |words: &str, filter: &str, opened: &[(&str, i64)]| {
            let (filter, _) = crate::index::filter::parse(filter, 100);
            let opened = opened.iter().map(|(p, t)| (p.to_string(), *t)).collect();
            store
                .recent(&conn, words, &filter, &opened, 10)
                .unwrap()
                .into_iter()
                .map(|h| format!("{}@{}", h.path.display(), h.loc))
                .collect::<Vec<_>>()
        };
        // Code stays out until it is opened; opening lifts the oldest file to the top.
        assert_eq!(
            recent("", "", &[]),
            ["/d/notes.md@", "/d/photo.txt@", "/d/old-invoice.pdf@"]
        );
        assert_eq!(
            recent("", "", &[("/d/old-invoice.pdf", 50), ("/d/main.rs", 45)]),
            [
                "/d/old-invoice.pdf@",
                "/d/main.rs@",
                "/d/notes.md@",
                "/d/photo.txt@"
            ]
        );
        // By name, or by a passage (which is then shown); filters narrow.
        assert_eq!(
            recent("invoice", "", &[]),
            ["/d/notes.md@L3", "/d/old-invoice.pdf@"]
        );
        assert_eq!(recent("invoice", "ext:pdf", &[]), ["/d/old-invoice.pdf@"]);
        assert!(recent("zzz", "", &[]).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lazy_quantized_mem_tracks_mutations_and_caches_facets() {
        let dir = std::env::temp_dir().join(format!("wg-lazy-mem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("t.db");
        let stamp = Stamp {
            mtime: 10,
            size: 1,
            mods: 0,
        };
        let mut store = Store::open(&db).unwrap();
        store.model = Some(Identity {
            model: "m1".into(),
            projector: None,
        });
        store.adopt_model().unwrap();
        assert!(!store.is_loaded());

        // Mutations before `ensure_mem` keep `chunk_count` accurate without loading vectors.
        let mut conn = store.conn().unwrap();
        let (p1, pieces1) = one("/d/alpha.txt", "apples");
        let (p2, pieces2) = one("/d/beta.md", "bananas");
        let mut v1 = unit(0);
        v1[1] = 0.5;
        let v2 = unit(2);
        store
            .put(&mut conn, &p1, stamp, false, &pieces1, &[v1.clone()])
            .unwrap();
        store
            .put(&mut conn, &p2, stamp, false, &pieces2, &[v2])
            .unwrap();
        assert!(!store.is_loaded());
        assert_eq!(store.chunk_count(), 2);

        // `quick_names` finds filename matches without loading `Mem` or touching FTS5.
        let names = store
            .quick_names(&conn, "alp", Scope::Files, &Filter::default(), 10)
            .unwrap();
        assert_eq!(names.len(), 1);
        assert_eq!(names[0].path, p1);
        assert!(!store.is_loaded());

        // `filter_facets` caches and invalidates on `put`/`remove`.
        let roots = [PathBuf::from("/d")];
        let f1 = store.filter_facets(&conn, &roots).unwrap();
        assert_eq!(f1.exts.len(), 2);
        let f2 = store.filter_facets(&conn, &roots).unwrap();
        assert_eq!(f1, f2);
        store.remove(&conn, &p2).unwrap();
        let f3 = store.filter_facets(&conn, &roots).unwrap();
        assert_eq!(f3.exts, [("txt".into(), 1)]);

        // Re-opening starts unloaded, then `search` loads quantized `Mem` and ranks accurately.
        drop(conn);
        drop(store);
        let mut store = Store::open(&db).unwrap();
        store.model = Some(Identity {
            model: "m1".into(),
            projector: None,
        });
        store.adopt_model().unwrap();
        assert!(!store.is_loaded());
        assert_eq!(store.chunk_count(), 1);
        let mut conn = store.conn().unwrap();
        let hits = store
            .search(&conn, &v1, "", Scope::Files, &Filter::default(), None, 5)
            .unwrap();
        assert!(store.is_loaded());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, p1);
        assert!(hits[0].score > 0.99);

        // Mutations after load update `Mem`, and `adopt_model` clears its scales.
        store
            .put(&mut conn, &p2, stamp, false, &pieces2, &[unit(3)])
            .unwrap();
        assert_eq!(store.chunk_count(), 2);
        store.remove(&conn, &p1).unwrap();
        assert_eq!(store.chunk_count(), 1);
        store.model = Some(Identity {
            model: "m2".into(),
            projector: None,
        });
        store.adopt_model().unwrap();
        assert!(
            store
                .search(
                    &conn,
                    &unit(3),
                    "",
                    Scope::Files,
                    &Filter::default(),
                    None,
                    5
                )
                .unwrap()
                .is_empty()
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn remove_many_and_prefix_remove_keep_mem_and_counts_in_sync() {
        let dir = std::env::temp_dir().join(format!("wg-remove-many-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("index.db");
        let stamp = Stamp {
            mtime: 10,
            size: 1,
            mods: 0,
        };
        let mut store = Store::open(&db).unwrap();
        store.model = Some(Identity {
            model: "m1".into(),
            projector: None,
        });
        store.adopt_model().unwrap();

        let paths = [
            "/d/foo/a_100%.txt",
            "/d/foo/sub/b.txt",
            "/d/foo2/c.txt",
            "/d/foo-bar/d.txt",
            "/d/foo.txt",
        ];
        let mut conn = store.conn().unwrap();
        for (i, raw) in paths.iter().enumerate() {
            let (p, pieces) = one(raw, "content");
            store
                .put(&mut conn, &p, stamp, false, &pieces, &[unit(i)])
                .unwrap();
        }
        // Populate lazy `Mem` so removals exercise both SQLite and `Mem::forget`.
        let initial = store
            .search(
                &conn,
                &unit(0),
                "",
                Scope::Files,
                &Filter::default(),
                None,
                10,
            )
            .unwrap();
        assert_eq!(initial.len(), 5);
        assert_eq!(store.file_count(&conn, None).unwrap(), 5);
        assert_eq!(
            store.file_count(&conn, Some(Path::new("/d/foo"))).unwrap(),
            2
        );

        // Removing `/d/foo` drops only `/d/foo/*`, leaving siblings `/d/foo2`, `/d/foo-bar`, `/d/foo.txt`.
        store.remove(&conn, Path::new("/d/foo")).unwrap();
        assert_eq!(store.chunk_count(), 3);
        assert_eq!(store.file_count(&conn, None).unwrap(), 3);
        assert_eq!(
            store.file_count(&conn, Some(Path::new("/d/foo"))).unwrap(),
            0
        );

        // `remove_many` clears both deleted directories and exact files, updating `Mem` and `files`.
        let batch = vec![PathBuf::from("/d/foo2"), PathBuf::from("/d/foo.txt")];
        store.remove_many(&mut conn, &batch).unwrap();
        assert_eq!(store.chunk_count(), 1);
        assert_eq!(store.file_count(&conn, None).unwrap(), 1);
        let left = store
            .search(
                &conn,
                &unit(3),
                "",
                Scope::Files,
                &Filter::default(),
                None,
                10,
            )
            .unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].path, Path::new("/d/foo-bar/d.txt"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mem_tombstones_compact_past_threshold_and_keep_ids_sorted() {
        let dir = std::env::temp_dir().join(format!("wg-tombstone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("index.db");
        let stamp = Stamp {
            mtime: 10,
            size: 1,
            mods: 0,
        };
        let mut store = Store::open(&db).unwrap();
        store.model = Some(Identity {
            model: "m1".into(),
            projector: None,
        });
        store.adopt_model().unwrap();

        let mut conn = store.conn().unwrap();
        for i in 0..30 {
            let (p, pieces) = one(&format!("/d/f{i}.txt"), &format!("word{i}"));
            store
                .put(&mut conn, &p, stamp, false, &pieces, &[unit(i)])
                .unwrap();
        }
        store.ensure_mem(&conn).unwrap();

        // Deleting 2 out of 30 (< 10%) creates tombstones without compacting the array yet.
        store.remove(&conn, Path::new("/d/f0.txt")).unwrap();
        store.remove(&conn, Path::new("/d/f1.txt")).unwrap();
        {
            let guard = store.mem.read().unwrap();
            let mem = guard.as_ref().unwrap();
            assert_eq!(mem.ids.len(), 30);
            assert_eq!(mem.dead, 2);
            assert_eq!(store.chunk_count(), 28);
            assert!(mem.ids.windows(2).all(|w| w[0] < w[1]));
        }

        // Deleting 2 more pushes dead > 10% (4 * 10 = 40 > 30) and triggers compaction.
        store.remove(&conn, Path::new("/d/f2.txt")).unwrap();
        store.remove(&conn, Path::new("/d/f3.txt")).unwrap();
        {
            let guard = store.mem.read().unwrap();
            let mem = guard.as_ref().unwrap();
            assert_eq!(mem.ids.len(), 26);
            assert_eq!(mem.dead, 0);
            assert_eq!(store.chunk_count(), 26);
            assert!(mem.ids.windows(2).all(|w| w[0] < w[1]));
        }

        // Removed files do not return in search, surviving files still do.
        let hits = store
            .search(
                &conn,
                &unit(5),
                "",
                Scope::Files,
                &Filter::default(),
                None,
                10,
            )
            .unwrap();
        assert!(hits.iter().any(|h| h.path == Path::new("/d/f5.txt")));
        assert!(!hits.iter().any(|h| h.path == Path::new("/d/f0.txt")));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fts_scopes_code_queries_and_migration_adds_mtime_index() {
        let dir = std::env::temp_dir().join(format!("wg-fts-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("index.db");
        let store = Store::open(&db).unwrap();
        let mut conn = store.conn().unwrap();
        let stamp = Stamp {
            mtime: 10,
            size: 1,
            mods: 0,
        };

        let has_idx: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'files_mtime'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_idx, 1);

        // Insert more than `FTS_HITS` document files with "sharedtoken", plus one code file.
        for i in 0..(FTS_HITS + 20) {
            let (p, pieces) = one(&format!("/docs/d{i}.txt"), "sharedtoken document");
            store
                .put(&mut conn, &p, stamp, false, &pieces, &[unit(0)])
                .unwrap();
        }
        let (code_p, code_pieces) = one("/repo/src.rs", "fn sharedtoken_handler() {}");
        store
            .put(&mut conn, &code_p, stamp, true, &code_pieces, &[unit(1)])
            .unwrap();

        let q = store
            .quick(&conn, "sharedtoken", Scope::Code, &Filter::default(), 10)
            .unwrap();
        assert_eq!(q.words.len(), 1);
        assert_eq!(q.words[0].path, code_p);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
