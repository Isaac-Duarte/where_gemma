//! Brings the index in line with the folders, then keeps it there with inotify, as far as the
//! battery policy (`power::Mode`) allows.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::Result;
use notify::{ErrorKind, EventKindMask, PathOp, Watcher as _};
use rusqlite::Connection;

use crate::config;
use crate::config::power::Mode;
use crate::index::catching;
use crate::index::control::{Control, Msg};
use crate::index::embed::{self, Embedder, Part, Unavailable};
use crate::index::extract::{self, Piece};
use crate::index::store::{Stamp, Store};

/// Changed paths remembered while paused; past this, the walk on resume is cheaper.
const MAX_DIRTY: usize = 10_000;

/// How long an AC -> battery transition keeps inotify watches before tearing them down, so
/// brief USB-C PD renegotiation blinks don't rebuild thousands of watches.
const UNPLUG_GRACE: Duration = Duration::from_secs(5);
/// Maximum time a burst keeps the debounce loop open before an indexing pass runs.
const MAX_WAIT_FULL: Duration = Duration::from_secs(10);
const MAX_WAIT_LIGHT: Duration = Duration::from_secs(120);
/// Minimum interval between fallback full-walk requests after hitting the inotify watch limit.
const WATCH_LIMIT_RESCAN: Duration = Duration::from_secs(30 * 60);
/// Directory events yielding more than this many files in Light mode defer to the next Full walk.
const LIGHT_DIR_LIMIT: usize = 500;

/// Initial scan, then watch forever (unless `watch` is false).
pub fn run(
    store: &Store,
    embedder: &Embedder,
    roots: &[PathBuf],
    ctl: &Arc<Control>,
    watch: bool,
) -> Result<()> {
    run_with(store, embedder, roots, ctl, watch, UNPLUG_GRACE, &mut || {})
}

fn run_with(
    store: &Store,
    embedder: &Embedder,
    roots: &[PathBuf],
    ctl: &Arc<Control>,
    watch: bool,
    unplug_grace: Duration,
    on_watch: &mut impl FnMut(),
) -> Result<()> {
    let pace = ctl.clone();
    let embedder = embedder.background(move |busy| pace.rest(busy));
    let mut ix = Indexer {
        store,
        conn: store.conn()?,
        embedder: &embedder,
        ctl,
        pending: Vec::new(),
        did_embed: false,
    };
    if !watch {
        ix.reconcile(roots)?;
        return Ok(());
    }

    // A panic in an earlier run poisons the lock; the receiver itself is fine.
    let rx = ctl.rx.lock().unwrap_or_else(PoisonError::into_inner);

    // Deferred work needs no queue: the walk compares stamps, so it finds whatever was skipped.
    let mut rescan = true;
    let mut dirty = HashSet::new();
    // After a failed pass: when to try again, and the wait that led there.
    let (mut retry, mut delay) = (None::<Instant>, Duration::ZERO);
    // Created while indexing can run; dropped after `unplug_grace` when Unplugged/LowPaused or pending rescan.
    let mut watcher: Option<(notify::RecommendedWatcher, BTreeSet<PathBuf>)> = None;
    let mut drop_watch_at: Option<Instant> = None;
    let mut limit_hit = false;
    let mut last_limit_rescan: Option<Instant> = None;

    while !ctl.reloading() {
        let mode = ctl.mode();
        if mode.runs() {
            drop_watch_at = None;
            if watcher.is_none() {
                let tx = ctl.tx.clone();
                // CORE leaves out access events: a file merely opened under a root doesn't wake us.
                let mut w = notify::RecommendedWatcher::new(
                    move |mut ev: notify::Result<notify::Event>| {
                        if let Ok(ref mut event) = ev
                            && !event.need_rescan()
                        {
                            event.paths.retain(|p| notify_path_relevant(p));
                            if event.paths.is_empty() {
                                return;
                            }
                        }
                        let _ = tx.send(Some(ev));
                    },
                    notify::Config::default().with_event_kinds(EventKindMask::CORE),
                )?;
                // Left from watching other folders; the walk below finds anything they meant.
                while rx.try_recv().is_ok() {}
                let mut watched = BTreeSet::new();
                // Watch before scanning so changes made during the scan aren't missed.
                limit_hit = watch_dirs(&mut w, roots, &mut watched, &|| ctl.reloading());
                if limit_hit {
                    last_limit_rescan = Some(Instant::now());
                    rescan = true;
                }
                watcher = Some((w, watched));
                on_watch();
            }
            if retry.is_none_or(|at| Instant::now() >= at) {
                ctl.set_waiting(false);
                ctl.set_failed(false);
                let before = store.chunk_count();
                let was_rescan = rescan;
                match ix.pass(roots, &mut rescan, &mut dirty) {
                    Ok(()) => {
                        (retry, delay) = (None, Duration::ZERO);
                        if was_rescan && !rescan {
                            // A full walk/pass leaves temporary heap fragmentation; return free pages.
                            // SAFETY: takes no pointer.
                            unsafe { libc::malloc_trim(0) };
                        }
                    }
                    Err(e) => {
                        delay = backoff(delay);
                        eprintln!(
                            "where-gemma: {e:#}; retrying in {} min",
                            delay.as_secs() / 60
                        );
                        retry = Some(Instant::now() + delay);
                        if e.is::<Unavailable>() {
                            ctl.set_waiting(true);
                        } else {
                            ctl.set_failed(true);
                        }
                    }
                }
                if store.chunk_count() != before {
                    crate::desktop::tray::refresh();
                }
                if ix.did_embed {
                    ix.embedder.release();
                }
            }
        } else {
            ctl.set_waiting(false);
            if watcher.is_some() && (matches!(mode, Mode::Unplugged | Mode::LowPaused) || rescan) {
                let at = *drop_watch_at.get_or_insert_with(|| Instant::now() + unplug_grace);
                if Instant::now() >= at {
                    watcher = None;
                    dirty.clear();
                    rescan = true;
                    drop_watch_at = None;
                    limit_hit = false;
                    last_limit_rescan = None;
                }
            } else {
                drop_watch_at = None;
            }
        }
        // Paused or waiting for long: the walk is cheaper than the list.
        if dirty.len() > MAX_DIRTY {
            dirty.clear();
            rescan = true;
            if !ctl.mode().runs() {
                watcher = None;
                drop_watch_at = None;
                limit_hit = false;
                last_limit_rescan = None;
            }
        }

        let first = match (ctl.mode().runs(), retry, drop_watch_at) {
            (true, Some(at), _) | (false, _, Some(at)) => {
                rx.recv_timeout(at.saturating_duration_since(Instant::now()))
            }
            _ => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let first = match first {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let mut add = |m: Msg| -> bool {
            match m {
                Some(Ok(ev)) => {
                    rescan |= ev.need_rescan();
                    for path in ev.paths {
                        if let Some((w, watched)) = watcher.as_mut() {
                            if path.is_dir() {
                                if !watched.contains(&path) && dir_accepted(&path) {
                                    if limit_hit {
                                        if last_limit_rescan
                                            .is_none_or(|t| t.elapsed() >= WATCH_LIMIT_RESCAN)
                                        {
                                            rescan = true;
                                            last_limit_rescan = Some(Instant::now());
                                        }
                                    } else if watch_dirs(
                                        w,
                                        std::slice::from_ref(&path),
                                        watched,
                                        &|| ctl.reloading(),
                                    ) {
                                        limit_hit = true;
                                        last_limit_rescan = Some(Instant::now());
                                        rescan = true;
                                    }
                                }
                            } else if !path.exists() {
                                unwatch_subtree(w, watched, &path);
                            }
                        }
                        if watcher.is_some() {
                            dirty.insert(path);
                        }
                    }
                }
                Some(Err(e)) => {
                    eprintln!("where-gemma: watch: {e}");
                    rescan = true;
                }
                None => {}
            }
            dirty.len() <= MAX_DIRTY
        };
        let mut within_cap = add(first);
        if ctl.mode().runs() {
            // Debounce: gather a burst up to a hard cap, then handle each path once. Light waits
            // longer so a run of saves costs one GPU wake.
            let (quiet, max_wait) = if ctl.mode() == Mode::Light {
                (Duration::from_secs(30), MAX_WAIT_LIGHT)
            } else {
                (Duration::from_millis(1500), MAX_WAIT_FULL)
            };
            let deadline = Instant::now() + max_wait;
            while within_cap && !ctl.reloading() && ctl.mode().runs() {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let Ok(m) = rx.recv_timeout(quiet.min(left)) else {
                    break;
                };
                within_cap = add(m);
            }
        } else {
            while let Ok(m) = rx.try_recv() {
                add(m);
            }
        }
    }
    Ok(())
}

/// 1 min after the first failure, doubling to 30 min.
/// shortcut: a file that alone exhausts GPU memory holds back those after it; skip it after a
/// few tries if one shows up.
fn backoff(last: Duration) -> Duration {
    (last * 2).clamp(Duration::from_secs(60), Duration::from_secs(30 * 60))
}

/// A text-only file waiting for the next shared embed call.
struct Doc {
    path: PathBuf,
    stamp: Stamp,
    pieces: Vec<Piece>,
    texts: Vec<String>,
}

struct Indexer<'a> {
    store: &'a Store,
    conn: Connection,
    embedder: &'a Embedder,
    ctl: &'a Control,
    pending: Vec<Doc>,
    did_embed: bool,
}

impl Indexer<'_> {
    /// One round of work, as far as the mode allows. An error or panic loses nothing: `rescan`
    /// stays set and `dirty` keeps its paths.
    fn pass(
        &mut self,
        roots: &[PathBuf],
        rescan: &mut bool,
        dirty: &mut HashSet<PathBuf>,
    ) -> Result<()> {
        self.did_embed = false;
        let todo = dirty.clone();
        let res = catching(|| {
            let mode = self.ctl.mode();
            if mode == Mode::Full && *rescan {
                *rescan = !self.reconcile(roots)?;
            }
            if mode.runs() {
                *rescan |= self.apply(dirty)?;
            }
            Ok(())
        });
        if res.is_err() {
            self.pending.clear();
            self.ctl.end();
            dirty.extend(todo);
        }
        res
    }

    /// Walks the roots and indexes what changed since it was stored. False if the mode left
    /// Full before the end.
    fn reconcile(&mut self, roots: &[PathBuf]) -> Result<bool> {
        let mut sorted: Vec<PathBuf> = roots.to_vec();
        sorted.sort_by_key(|p| p.components().count());
        let mut unique: Vec<PathBuf> = Vec::with_capacity(sorted.len());
        for r in sorted {
            if !unique.iter().any(|prev| r.starts_with(prev)) {
                unique.push(r);
            }
        }
        let mut known = self.store.known(&self.conn)?;
        let mut todo = Vec::new();
        let ctl = self.ctl;
        for root in &unique {
            let completed = walk_until(
                root,
                None,
                &|| ctl.mode() != Mode::Full || ctl.reloading(),
                &mut |p| {
                    if known.remove(p) != stat(p) {
                        todo.push(p.to_path_buf());
                    }
                },
            );
            if !completed {
                return Ok(false);
            }
        }
        let gone: Vec<PathBuf> = known.into_keys().collect();
        self.store.remove_many(&mut self.conn, &gone)?;
        newest_first(&mut todo);
        self.ctl.begin(todo.len());
        for path in &todo {
            if self.ctl.mode() != Mode::Full || self.ctl.reloading() {
                self.flush()?;
                self.ctl.end();
                return Ok(false);
            }
            self.index(path)?;
        }
        self.flush()?;
        self.ctl.set_first_run(false);
        Ok(true)
    }

    /// Handles changed paths as the mode allows; paths left over when it pauses stay in `dirty`.
    /// True if Light skipped heavy files or large directories, which the next Full walk picks up.
    fn apply(&mut self, dirty: &mut HashSet<PathBuf>) -> Result<bool> {
        let mut changed = Vec::new();
        let mut deleted = Vec::new();
        let mut by_dir: HashMap<PathBuf, HashSet<PathBuf>> = HashMap::new();
        let mut deferred = false;
        let mode = self.ctl.mode();
        for path in dirty.drain() {
            if path
                .ancestors()
                .filter_map(|a| a.file_name()?.to_str())
                .any(extract::skip_dir)
                || config::get().excluded(&path, path.is_dir())
            {
                continue;
            }
            if path.is_dir() {
                let count = std::cell::Cell::new(0usize);
                let completed = walk_until(
                    &path,
                    None,
                    &|| mode == Mode::Light && count.get() >= LIGHT_DIR_LIMIT,
                    &mut |p| {
                        count.set(count.get() + 1);
                        changed.push(p.to_path_buf());
                    },
                );
                if !completed {
                    deferred = true;
                }
            } else if !path.exists() {
                deleted.push(path);
            } else if let Some(dir) = path.parent() {
                by_dir.entry(dir.to_path_buf()).or_default().insert(path);
            }
        }
        if !deleted.is_empty() {
            self.store.remove_many(&mut self.conn, &deleted)?;
        }
        // One level of each parent, so .gitignore and the skip rules apply as in the full walk.
        // shortcut: `ignore` doesn't match a parent's `dir/` pattern against paths inside that
        // dir, so a file under a gitignored dir (not a skip_dir name) is indexed on change and
        // dropped by the next walk; check ancestors if generated trees show up.
        for (dir, files) in by_dir {
            walk(&dir, Some(1), &mut |p| {
                if files.contains(p) {
                    changed.push(p.to_path_buf());
                }
            });
        }

        // Count the whole pass up front, so progress and ETA are of this pass alone.
        changed.sort();
        changed.dedup();
        changed.retain(|p| self.changed(p));
        newest_first(&mut changed);
        self.ctl.begin(changed.len());

        let mut rest = changed.into_iter();
        while let Some(path) = rest.next() {
            if self.ctl.reloading() {
                break;
            }
            match self.ctl.mode() {
                Mode::Full => {}
                Mode::Light if extract::heavy(&path) => {
                    deferred = true;
                    self.ctl.total.fetch_sub(1, Ordering::Relaxed);
                    continue;
                }
                Mode::Light => {}
                // Paused, whatever the reason.
                _ => {
                    dirty.insert(path);
                    dirty.extend(rest);
                    break;
                }
            }
            self.index(&path)?;
        }
        self.flush()?;
        self.ctl.end();
        Ok(deferred)
    }

    fn changed(&self, path: &Path) -> bool {
        self.store.stamp(&self.conn, path) != stat(path)
    }

    /// Text-only files join the pending batch; media is embedded now. Errors and panics are per
    /// file; only `Unavailable` is returned.
    fn index(&mut self, path: &Path) -> Result<()> {
        // Media goes in at once and can take minutes: the newer text waiting goes in first.
        if extract::heavy(path) {
            self.flush()?;
        }
        // The stamp of what is being read, to remember a failure by.
        let mut read = None;
        let res = catching(|| {
            let Some(stamp) = stat(path) else {
                return Ok(None);
            };
            read = Some(stamp);
            let mut pieces = extract::pieces(path)?;
            let title = path.file_name().unwrap_or_default().to_string_lossy();
            if pieces.iter().all(|p| p.media.is_none()) {
                let texts = pieces
                    .iter()
                    .map(|p| embed::document_prompt(&title, &p.text))
                    .collect();
                return Ok(Some(Doc {
                    path: path.to_path_buf(),
                    stamp,
                    pieces,
                    texts,
                }));
            }
            let inputs = pieces
                .iter_mut()
                .map(|p| match p.media.take() {
                    Some(part) => vec![part],
                    None => vec![Part::Text(embed::document_prompt(&title, &p.text))],
                })
                .collect();
            self.did_embed = true;
            let vecs = self.embedder.embed_parts(inputs)?;
            // From here on a failure is the index's, not the file's.
            read = None;
            let code = extract::in_code_index(path);
            self.store
                .put(&mut self.conn, path, stamp, code, &pieces, &vecs)?;
            Ok(None)
        });
        match res {
            Ok(Some(doc)) => {
                self.pending.push(doc);
                let inputs: usize = self.pending.iter().map(|d| d.texts.len()).sum();
                if inputs >= self.ctl.effort().batch() {
                    self.flush()?;
                }
            }
            res => self.finish(path, read, res.map(drop))?,
        }
        Ok(())
    }

    /// Embeds the pending files in one call, so the GPU wakes once per batch, not per file.
    fn flush(&mut self) -> Result<()> {
        let docs = std::mem::take(&mut self.pending);
        if docs.iter().any(|d| !d.texts.is_empty()) {
            self.did_embed = true;
        }
        let texts: Vec<&[String]> = docs.iter().map(|d| d.texts.as_slice()).collect();
        let size = self.ctl.effort().batch();
        let vecs = embed_batch(&texts, |t| {
            // A big file goes in parts too, so no model call outlasts a batch.
            let mut out = Vec::with_capacity(t.len());
            for part in t.chunks(size) {
                out.extend(self.embedder.embed(part.to_vec())?);
            }
            Ok(out)
        });
        for (doc, vecs) in docs.iter().zip(vecs) {
            let code = extract::in_code_index(&doc.path);
            let read = vecs.is_err().then_some(doc.stamp);
            let res = vecs.and_then(|v| {
                catching(|| {
                    self.store
                        .put(&mut self.conn, &doc.path, doc.stamp, code, &doc.pieces, &v)
                })
            });
            self.finish(&doc.path, read, res)?;
        }
        Ok(())
    }

    /// Counts the file as handled, unless the model was `Unavailable`: then it is neither
    /// skipped nor done, and the error goes up. `read` is given when reading or embedding (not
    /// storing) failed: if that was the file's own doing, it isn't tried again.
    fn finish(&mut self, path: &Path, read: Option<Stamp>, res: Result<()>) -> Result<()> {
        if let Err(e) = res {
            if e.is::<Unavailable>() {
                return Err(e);
            }
            eprintln!("where-gemma: skip {}: {e:#}", path.display());
            if let Some(stamp) = read.filter(|_| extract::lasting(&e))
                && let Err(e) = self.store.fail(&mut self.conn, path, stamp)
            {
                eprintln!("where-gemma: can't remember that: {e:#}");
            }
        }
        self.ctl.step();
        Ok(())
    }
}

/// One embed call for every doc's texts. If it fails, retries doc by doc, so a bad file only
/// skips itself. Stops at the first `Unavailable`, so the result can be shorter than `docs`.
fn embed_batch(
    docs: &[&[String]],
    embed: impl Fn(Vec<String>) -> Result<Vec<Vec<f32>>>,
) -> Vec<Result<Vec<Vec<f32>>>> {
    if docs.len() > 1 {
        let all = docs.concat();
        let n = all.len();
        match embed(all) {
            Ok(mut vecs) if vecs.len() == n => {
                return docs
                    .iter()
                    .map(|d| Ok(vecs.drain(..d.len()).collect()))
                    .collect();
            }
            Err(e) if e.is::<Unavailable>() => return vec![Err(e)],
            _ => {}
        }
    }
    let mut out = Vec::with_capacity(docs.len());
    for d in docs {
        let res = embed(d.to_vec());
        let stop = res.as_ref().is_err_and(|e| e.is::<Unavailable>());
        out.push(res);
        if stop {
            break;
        }
    }
    out
}

/// Drops what the settings no longer cover. At once, whatever the battery: something just
/// excluded should stop showing up. `folders` is every one listed, so a folder that is only
/// missing (an unplugged drive) keeps its files.
fn prune(store: &Store, folders: &[PathBuf], excluded: impl Fn(&Path) -> bool) -> Result<()> {
    let mut conn = store.conn()?;
    let gone: Vec<PathBuf> = store
        .known(&conn)?
        .into_keys()
        .filter(|path| !folders.iter().any(|f| path.starts_with(f)) || excluded(path))
        .collect();
    store.remove_many(&mut conn, &gone)
}

/// The order to index in, so that what was just worked on is searchable first.
fn newest_first(paths: &mut [PathBuf]) {
    paths.sort_by_cached_key(|p| Reverse(stat(p).map(|s| s.mtime)));
}

fn stat(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    let mtime = m
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    Some(Stamp {
        mtime,
        size: m.len() as i64,
        mods: extract::wanted_mask(path),
    })
}

/// Builder honoring `.gitignore`, our skip rules, and `config::get().excluded`, without
/// following symlinks.
fn walk_builder(dir: &Path, depth: Option<usize>) -> ignore::Walk {
    let cfg = config::get();
    ignore::WalkBuilder::new(dir)
        .max_depth(depth)
        .filter_entry(move |e| {
            let is_dir = e.file_type().is_some_and(|t| t.is_dir());
            !(is_dir && extract::skip_dir(&e.file_name().to_string_lossy()))
                && !cfg.excluded(e.path(), is_dir)
        })
        .build()
}

/// Indexable files under `dir`, `depth` levels deep, honoring .gitignore, our skip rules and the
/// config's `exclude`.
/// Symlinks aren't followed.
fn walk(dir: &Path, depth: Option<usize>, f: &mut dyn FnMut(&Path)) {
    walk_until(dir, depth, &|| false, f);
}

/// Walks until `stop()` becomes true. Returns `false` if interrupted early.
fn walk_until(
    dir: &Path,
    depth: Option<usize>,
    stop: &dyn Fn() -> bool,
    f: &mut dyn FnMut(&Path),
) -> bool {
    for entry in walk_builder(dir, depth).flatten() {
        if stop() {
            return false;
        }
        if entry.file_type().is_some_and(|t| t.is_file()) && extract::indexable(entry.path()) {
            f(entry.path());
        }
    }
    true
}

fn notify_path_relevant(path: &Path) -> bool {
    if path
        .ancestors()
        .filter_map(|a| a.file_name()?.to_str())
        .any(extract::skip_dir)
    {
        return false;
    }
    if path.is_file() {
        return extract::indexable(path);
    }
    true
}

fn unwatch_subtree(
    watcher: &mut notify::RecommendedWatcher,
    watched: &mut BTreeSet<PathBuf>,
    prefix: &Path,
) {
    let doomed: Vec<PathBuf> = watched
        .range(prefix.to_path_buf()..)
        .take_while(|p| p.starts_with(prefix))
        .cloned()
        .collect();
    for d in doomed {
        watched.remove(&d);
        let _ = watcher.unwatch(&d);
    }
}

/// Non-recursively watches every unskipped, non-gitignored directory under `roots` that isn't
/// already in `watched`. Returns true if the OS watch limit was hit or `stop()` interrupted.
fn watch_dirs(
    watcher: &mut notify::RecommendedWatcher,
    roots: &[PathBuf],
    watched: &mut BTreeSet<PathBuf>,
    stop: &dyn Fn() -> bool,
) -> bool {
    let mut ops = Vec::new();
    for root in roots {
        if stop() {
            return true;
        }
        if !root.is_dir() {
            continue;
        }
        for entry in walk_builder(root, None).flatten() {
            if stop() {
                return true;
            }
            if entry.file_type().is_some_and(|t| t.is_dir()) {
                let path = entry.into_path();
                if !watched.contains(&path) {
                    ops.push(PathOp::watch_non_recursive(path));
                }
            }
        }
    }
    let mut hit_limit = false;
    while !ops.is_empty() {
        let batch = std::mem::take(&mut ops);
        let paths: Vec<PathBuf> = batch.iter().map(|op| op.as_path().to_path_buf()).collect();
        match watcher.update_paths(batch) {
            Ok(()) => watched.extend(paths),
            Err(err) => {
                let skipped = err.remaining.len() + usize::from(err.origin.is_some());
                let ok_count = paths.len().saturating_sub(skipped);
                watched.extend(paths.into_iter().take(ok_count));
                if matches!(err.source.kind, ErrorKind::MaxFilesWatch) {
                    eprintln!("where-gemma: watch limit reached: {err}");
                    hit_limit = true;
                    break;
                }
                let Some(orig) = &err.origin else {
                    eprintln!("where-gemma: watch: {}", err.source);
                    break;
                };
                if !matches!(err.source.kind, ErrorKind::PathNotFound) {
                    eprintln!(
                        "where-gemma: can't watch {}: {}",
                        orig.as_path().display(),
                        err.source
                    );
                }
                ops = err.remaining;
            }
        }
    }
    hit_limit
}

/// True if `path` passes `skip_dir`, config exclusions, and its parent's `.gitignore`.
fn dir_accepted(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return true;
    };
    walk_builder(parent, Some(1))
        .flatten()
        .any(|entry| entry.path() == path)
}

pub fn start(store: Arc<Store>, embedder: Embedder, ctl: Arc<Control>) {
    std::thread::Builder::new()
        .name("indexer".into())
        .spawn(move || {
            // Per thread on Linux: yield the CPU to everything else. Extractor subprocesses and
            // notify's thread inherit it.
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS, 0, 19);
                let idle = libc::sched_param { sched_priority: 0 };
                libc::sched_setscheduler(0, libc::SCHED_IDLE, &idle);
            }
            // `stale`: the settings changed and the index isn't pruned to them yet.
            let (mut delay, mut stale) = (Duration::ZERO, false);
            loop {
                let res = catching(|| {
                    if stale {
                        let config = config::get();
                        prune(&store, &config.listed(), |p| config.excluded(p, false))?;
                        stale = false;
                    }
                    run(&store, &embedder, &config::get().roots(), &ctl, true)
                });
                match res {
                    Ok(()) if ctl.reload.swap(false, Ordering::Relaxed) => {
                        (delay, stale) = (Duration::ZERO, true);
                    }
                    Ok(()) => break,
                    // `run` retries failed passes itself; this is its setup or the pruning.
                    Err(e) => {
                        delay = backoff(delay);
                        eprintln!(
                            "where-gemma: indexer: {e:#}; restarting in {} min",
                            delay.as_secs() / 60
                        );
                        ctl.failed.store(true, Ordering::Relaxed);
                        // shortcut: a settings change waits out the delay too; wait on `ctl.rx`
                        // if anyone notices.
                        std::thread::sleep(delay);
                    }
                }
            }
        })
        .expect("spawn indexer");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::power::{Limits, Power};
    use crate::index::filter::Filter;
    use crate::index::store::Scope;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::mpsc;

    #[test]
    fn batch_embeds_once_and_isolates_failures() {
        let calls = Cell::new(0);
        let fake = |t: Vec<String>| {
            calls.set(calls.get() + 1);
            anyhow::ensure!(!t.iter().any(|s| s == "bad"), "bad input");
            Ok(t.iter().map(|s| vec![s.len() as f32]).collect())
        };
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let (a, b, c) = (s(&["a", "bb"]), s(&[]), s(&["ccc"]));

        let out = embed_batch(&[&a, &b, &c], fake);
        assert_eq!(calls.get(), 1);
        let got: Vec<_> = out.into_iter().map(Result::unwrap).collect();
        assert_eq!(got, [vec![vec![1.], vec![2.]], vec![], vec![vec![3.]]]);

        // One bad file: the batch call fails, then each file goes alone; only the bad one fails.
        calls.set(0);
        let bad = s(&["bad"]);
        let out = embed_batch(&[&a, &bad, &c], fake);
        assert_eq!(calls.get(), 4);
        assert!(out[0].is_ok() && out[1].is_err() && out[2].is_ok());
    }

    #[test]
    fn the_newest_files_are_indexed_first() {
        use std::sync::Mutex;
        let dir = std::env::temp_dir().join(format!("wg-order-{}", std::process::id()));
        let files = dir.join("files");
        std::fs::create_dir_all(files.join("sub")).unwrap();
        // Neither the names' order nor the walk's.
        let ages = [
            ("a.txt", 30),
            ("sub/b.txt", 10),
            ("c.txt", 40),
            ("d.txt", 20),
        ];
        let write = |text: &str| {
            for (name, age) in ages {
                let path = files.join(name);
                std::fs::write(&path, format!("{text} {name}")).unwrap();
                let then = std::time::SystemTime::now() - Duration::from_secs(age * 86_400);
                let file = std::fs::File::options().write(true).open(&path).unwrap();
                file.set_modified(then).unwrap();
            }
            ages.map(|(name, _)| files.join(name))
        };
        let order = Arc::new(Mutex::new(Vec::new()));
        let seen = order.clone();
        let embedder = Embedder::fake(move |inputs| {
            let mut seen = seen.lock().unwrap();
            seen.extend(inputs.iter().map(|i| format!("{i:?}")));
            Ok(vec![vec![0.; embed::DIMS]; inputs.len()])
        });
        let store = Store::open(&dir.join("index.db")).unwrap();
        let ctl = Control::default();
        let mut ix = Indexer {
            store: &store,
            conn: store.conn().unwrap(),
            embedder: &embedder,
            ctl: &ctl,
            pending: Vec::new(),
            did_embed: false,
        };
        let newest_first = || {
            let seen = std::mem::take(&mut *order.lock().unwrap());
            let names = ["b.txt", "d.txt", "a.txt", "c.txt"];
            assert_eq!(seen.len(), names.len());
            for (input, name) in seen.iter().zip(names) {
                assert!(input.contains(name), "{name}: {input}");
            }
        };
        write("first");
        // The walk (a first scan or a catch-up), then the paths noted while paused.
        ix.reconcile(std::slice::from_ref(&files)).unwrap();
        newest_first();
        let mut dirty = HashSet::from(write("changed since"));
        ix.apply(&mut dirty).unwrap();
        newest_first();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unavailable_is_not_retried_per_doc() {
        let calls = Cell::new(0);
        let down = |_: Vec<String>| {
            calls.set(calls.get() + 1);
            Err(Unavailable("no memory".into()).into())
        };
        let a = vec!["a".to_string()];
        let out = embed_batch(&[&a, &a, &a], down);
        assert_eq!((calls.get(), out.len()), (1, 1));

        let waits: Vec<u64> =
            std::iter::successors(Some(backoff(Duration::ZERO)), |d| Some(backoff(*d)))
                .map(|d| d.as_secs() / 60)
                .take(7)
                .collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30]);
    }

    #[test]
    fn pruning_drops_only_what_the_settings_left_out() {
        let dir = std::env::temp_dir().join(format!("wg-prune-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("index.db")).unwrap();
        let mut conn = store.conn().unwrap();
        let stamp = Stamp {
            mtime: 0,
            size: 0,
            mods: 0,
        };
        for p in ["/n/a", "/n/secret/b", "/unplugged/c", "/removed/d", "/nx/e"] {
            store
                .put(&mut conn, Path::new(p), stamp, false, &[], &[])
                .unwrap();
        }
        // `/unplugged` isn't there, but it is still listed.
        let folders = ["/n".into(), "/unplugged/".into()];
        prune(&store, &folders, |p| p.starts_with("/n/secret")).unwrap();
        let mut left: Vec<_> = store.known(&conn).unwrap().into_keys().collect();
        left.sort();
        assert_eq!(left, ["/n/a", "/unplugged/c"].map(PathBuf::from));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_unavailable_model_skips_and_loses_nothing() {
        let dir = std::env::temp_dir().join(format!("wg-unavailable-{}", std::process::id()));
        let files = dir.join("files");
        std::fs::create_dir_all(&files).unwrap();
        let paths = [files.join("a.txt"), files.join("b.txt")];
        for p in &paths {
            std::fs::write(p, "some words").unwrap();
        }
        let down = Arc::new(AtomicBool::new(true));
        let gpu = down.clone();
        let embedder = Embedder::fake(move |inputs| {
            if gpu.load(Ordering::Relaxed) {
                Err(Unavailable("no memory".into()).into())
            } else {
                Ok(vec![vec![0.; embed::DIMS]; inputs.len()])
            }
        });
        let store = Store::open(&dir.join("index.db")).unwrap();
        let ctl = Control::default();
        let mut ix = Indexer {
            store: &store,
            conn: store.conn().unwrap(),
            embedder: &embedder,
            ctl: &ctl,
            pending: Vec::new(),
            did_embed: false,
        };
        let roots = [files];
        // The walk, then changed paths.
        for (mut rescan, mut dirty) in [(true, HashSet::new()), (false, HashSet::from(paths))] {
            down.store(true, Ordering::Relaxed);
            let before = dirty.len();
            let walk = rescan;
            let err = ix.pass(&roots, &mut rescan, &mut dirty).unwrap_err();
            assert!(err.is::<Unavailable>());
            assert_eq!((rescan, dirty.len()), (walk, before));
            let s = ctl.status();
            assert_eq!(s.done, s.total);
            assert!(store.known(&ix.conn).unwrap().is_empty());

            down.store(false, Ordering::Relaxed);
            ix.pass(&roots, &mut rescan, &mut dirty).unwrap();
            assert_eq!(store.known(&ix.conn).unwrap().len(), 2);
            assert!(!rescan && dirty.is_empty());
            // Counts are of the last pass alone; after a walk that's the (empty) changed files.
            let n = if walk { 0 } else { 2 };
            assert_eq!((ctl.status().done, ctl.status().total), (n, n));
            store.remove(&ix.conn, &roots[0]).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_panic_costs_only_its_file() {
        let dir = std::env::temp_dir().join(format!("wg-panic-{}", std::process::id()));
        let files = dir.join("files");
        std::fs::create_dir_all(&files).unwrap();
        // `panics.txt` panics in extraction, which is remembered; `short.txt` gets a vector that
        // panics in `put`, which is the index failing and isn't.
        for name in ["a.txt", "panics.txt", "short.txt", "z.txt"] {
            std::fs::write(files.join(name), "some words").unwrap();
        }
        let embedder = Embedder::fake(|inputs| {
            let vec = |i: &_| match format!("{i:?}").contains("short.txt") {
                true => vec![0.; 1],
                false => vec![0.; embed::DIMS],
            };
            Ok(inputs.iter().map(vec).collect())
        });
        let store = Store::open(&dir.join("index.db")).unwrap();
        let ctl = Control::default();
        let mut ix = Indexer {
            store: &store,
            conn: store.conn().unwrap(),
            embedder: &embedder,
            ctl: &ctl,
            pending: Vec::new(),
            did_embed: false,
        };
        ix.reconcile(std::slice::from_ref(&files)).unwrap();
        let mut left: Vec<_> = store.known(&ix.conn).unwrap().into_keys().collect();
        left.sort();
        let kept = ["a.txt", "panics.txt", "z.txt"].map(|n| files.join(n));
        assert_eq!(left, kept);
        assert_eq!((ctl.status().done, ctl.status().total), (4, 4));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_file_is_not_retried_until_something_changes() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("wg-remember-{}", std::process::id()));
        let files = dir.join("files");
        std::fs::create_dir_all(&files).unwrap();
        let blob = files.join("blob.txt");
        std::fs::write(&blob, "\0binary").unwrap();
        std::fs::write(files.join("a.txt"), "some words").unwrap();
        // Can't be opened, which says nothing about what is in it.
        let locked = files.join("locked.txt");
        std::fs::write(&locked, "some words").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root (as in CI's container) opens it anyway: then there is no such file to try.
        let again = usize::from(std::fs::File::open(&locked).is_err());
        if again == 0 {
            std::fs::remove_file(&locked).unwrap();
        }
        let embedder = Embedder::fake(|inputs| {
            let mut vec = vec![0.; embed::DIMS];
            vec[0] = 1.;
            Ok(vec![vec; inputs.len()])
        });
        let store = Store::open(&dir.join("index.db")).unwrap();
        let ctl = Control::default();
        let mut ix = Indexer {
            store: &store,
            conn: store.conn().unwrap(),
            embedder: &embedder,
            ctl: &ctl,
            pending: Vec::new(),
            did_embed: false,
        };
        // How many files a walk tries.
        let walk = |ix: &mut Indexer| {
            ix.reconcile(std::slice::from_ref(&files)).unwrap();
            ix.ctl.status().total
        };
        let found = |ix: &Indexer| {
            let none = Filter::default();
            let quick = store.quick(&ix.conn, "blob", Scope::Files, &none, 9);
            let mut query = vec![0.; embed::DIMS];
            query[0] = 1.;
            let meant = store.search(&ix.conn, &query, "", Scope::Files, &none, None, 9);
            let meant = meant.unwrap().into_iter().map(|h| h.path);
            (quick.unwrap().names.len(), meant.collect::<Vec<_>>())
        };

        assert_eq!(walk(&mut ix), 2 + again);
        assert_eq!(found(&ix), (1, vec![files.join("a.txt")]), "by name only");
        assert_eq!(walk(&mut ix), again, "only the locked one is tried again");
        // The file, the modality mask and the parsers.
        for change in [
            "",
            "UPDATE files SET mods = 8",
            "UPDATE files SET failed = 'old'",
        ] {
            match change {
                "" => std::fs::write(&blob, "\0binary still").unwrap(),
                sql => drop(
                    ix.conn
                        .execute(&format!("{sql} WHERE path LIKE '%blob.txt'"), []),
                ),
            }
            assert_eq!(walk(&mut ix), 1 + again, "{change}");
            assert_eq!(walk(&mut ix), again, "{change}");
        }
        // Readable now: indexed like any other, and no longer marked.
        std::fs::write(&blob, "readable words at long last").unwrap();
        assert_eq!(walk(&mut ix), 1 + again);
        assert_eq!(found(&ix).1.len(), 1, "a near-copy folds into a.txt");
        let marked = "SELECT COUNT(*) FROM files WHERE failed IS NOT NULL";
        let marked: i64 = ix.conn.query_row(marked, [], |r| r.get(0)).unwrap();
        assert_eq!(marked, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_pass_shows_and_does_not_end_the_indexer() {
        let dir = std::env::temp_dir().join(format!("wg-failed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("index.db")).unwrap();
        let broken = "ALTER TABLE files RENAME TO gone";
        store.conn().unwrap().execute(broken, []).unwrap();
        let embedder = Embedder::fake(|_| Ok(Vec::new()));
        let ctl = Arc::new(Control::default());
        std::thread::scope(|s| {
            let indexer = s.spawn(|| run(&store, &embedder, &[], &ctl, true));
            let until = Instant::now() + Duration::from_secs(10);
            while !ctl.status().failed && !indexer.is_finished() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            let seen = (ctl.status().failed, indexer.is_finished());
            ctl.reload(); // before asserting: the scope waits for the thread
            indexer.join().unwrap().unwrap();
            assert_eq!(seen, (true, false));
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn changes_seen_while_unplugged_index_once_back_on_ac() {
        let dir = std::env::temp_dir().join(format!("wg-unplugged-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, "some words").unwrap();
        let embedder = Embedder::fake(|inputs| Ok(vec![vec![0.; embed::DIMS]; inputs.len()]));
        let store = Store::open(&dir.join("index.db")).unwrap();
        let ctl = Control::default();
        ctl.set_limits(Limits {
            plugged_in_only: true,
            ..Limits::default()
        });
        ctl.set_power(Power {
            on_battery: true,
            ..Power::default()
        });
        let mut ix = Indexer {
            store: &store,
            conn: store.conn().unwrap(),
            embedder: &embedder,
            ctl: &ctl,
            pending: Vec::new(),
            did_embed: false,
        };
        let (mut rescan, mut dirty) = (false, HashSet::from([file]));
        ix.pass(&[], &mut rescan, &mut dirty).unwrap();
        assert!(store.known(&ix.conn).unwrap().is_empty());
        assert_eq!(dirty.len(), 1);

        ctl.set_power(Power::default());
        ix.pass(&[], &mut rescan, &mut dirty).unwrap();
        assert_eq!(store.known(&ix.conn).unwrap().len(), 1);
        assert!(dirty.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn filtered_watcher_skips_ignored_dirs_and_watches_new_subdirs() {
        let dir = std::env::temp_dir().join(format!("wg-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("repo");
        for sub in [
            "src",
            ".git/objects",
            "target/debug",
            "node_modules/pkg",
            "gen/out",
        ] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        std::fs::write(root.join(".gitignore"), "gen/\nignored_later/\n").unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(move |ev| {
            let _ = tx.send(ev);
        })
        .unwrap();
        let mut watched = BTreeSet::new();
        assert!(!watch_dirs(
            &mut watcher,
            std::slice::from_ref(&root),
            &mut watched,
            &|| false,
        ));
        assert!(watched.contains(&root));
        assert!(watched.contains(&root.join("src")));
        for skipped in [".git", "target", "node_modules", "gen"] {
            assert!(
                !watched.iter().any(|p| p.starts_with(root.join(skipped))),
                "{skipped} should not be watched: {watched:?}"
            );
        }

        // A dynamically created directory passes `dir_accepted` only if unskipped and not gitignored.
        let fresh = root.join("src/fresh");
        let fresh_gitignored = root.join("ignored_later");
        let fresh_target = root.join("src/target");
        for d in [&fresh, &fresh_gitignored, &fresh_target] {
            std::fs::create_dir_all(d).unwrap();
        }
        assert!(dir_accepted(&fresh));
        assert!(!dir_accepted(&fresh_gitignored));
        assert!(!dir_accepted(&fresh_target));
        assert!(!watch_dirs(
            &mut watcher,
            std::slice::from_ref(&fresh),
            &mut watched,
            &|| false,
        ));
        assert!(watched.contains(&fresh));

        // Subtree unwatch drops `/repo/src` and `/repo/src/fresh` while leaving siblings intact.
        unwatch_subtree(&mut watcher, &mut watched, &root.join("src"));
        assert!(!watched.contains(&root.join("src")));
        assert!(!watched.contains(&fresh));
        assert!(watched.contains(&root));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn btreeset_unwatch_subtree_leaves_similar_named_siblings() {
        let (tx, _rx) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(move |ev| {
            let _ = tx.send(ev);
        })
        .unwrap();
        let mut watched = BTreeSet::from([
            PathBuf::from("/a/b"),
            PathBuf::from("/a/b/c"),
            PathBuf::from("/a/b/d/e"),
            PathBuf::from("/a/b-other"),
            PathBuf::from("/a/ba"),
        ]);
        unwatch_subtree(&mut watcher, &mut watched, Path::new("/a/b"));
        assert_eq!(
            watched.into_iter().collect::<Vec<_>>(),
            [PathBuf::from("/a/b-other"), PathBuf::from("/a/ba")]
        );
    }

    #[test]
    fn interrupted_reconcile_walk_does_not_delete_known_files() {
        let dir = std::env::temp_dir().join(format!("wg-interrupt-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let files = dir.join("files");
        std::fs::create_dir_all(&files).unwrap();
        let kept = files.join("kept.txt");
        std::fs::write(&kept, "hello").unwrap();

        let embedder = Embedder::fake(|inputs| Ok(vec![vec![0.; embed::DIMS]; inputs.len()]));
        let store = Store::open(&dir.join("index.db")).unwrap();
        let ctl = Control::default();
        let mut ix = Indexer {
            store: &store,
            conn: store.conn().unwrap(),
            embedder: &embedder,
            ctl: &ctl,
            pending: Vec::new(),
            did_embed: false,
        };
        assert!(ix.reconcile(std::slice::from_ref(&files)).unwrap());
        assert_eq!(store.chunk_count(), 1);

        // Pausing during walk must return `Ok(false)` without removing stored entries.
        ctl.set_user_paused(true);
        assert!(!ix.reconcile(std::slice::from_ref(&files)).unwrap());
        assert_eq!(store.chunk_count(), 1);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn run_while_unplugged_skips_walk_and_embed_until_plugged_in() {
        let dir = std::env::temp_dir().join(format!("wg-run-unplugged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let files = dir.join("files");
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join("note.txt"), "hello battery").unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let embedder = Embedder::fake(move |inputs| {
            seen.fetch_add(1, Ordering::Relaxed);
            Ok(vec![vec![0.; embed::DIMS]; inputs.len()])
        });
        let store = Store::open(&dir.join("index.db")).unwrap();
        let ctl = Arc::new(Control::default());
        ctl.set_limits(Limits {
            plugged_in_only: true,
            ..Limits::default()
        });
        ctl.set_power(Power {
            on_battery: true,
            ..Power::default()
        });

        let roots = [files.clone()];
        std::thread::scope(|s| {
            let indexer = s.spawn(|| run(&store, &embedder, &roots, &ctl, true));
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(calls.load(Ordering::Relaxed), 0);
            assert!(store.known(&store.conn().unwrap()).unwrap().is_empty());

            ctl.set_power(Power::default());
            let until = Instant::now() + Duration::from_secs(10);
            while store.chunk_count() == 0 && !indexer.is_finished() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            let count = store.chunk_count();
            let finished = indexer.is_finished();
            ctl.reload();
            indexer.join().unwrap().unwrap();
            assert!(!finished);
            assert_eq!(count, 1);
            assert!(calls.load(Ordering::Relaxed) >= 1);
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn brief_unplug_blink_keeps_watcher_and_sustained_unplug_drops_it() {
        let dir = std::env::temp_dir().join(format!("wg-unplug-grace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let files = dir.join("files");
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join("a.txt"), "alpha").unwrap();

        let embedder = Embedder::fake(|inputs| Ok(vec![vec![0.; embed::DIMS]; inputs.len()]));
        let store = Store::open(&dir.join("index.db")).unwrap();
        let ctl = Arc::new(Control::default());
        ctl.set_limits(Limits {
            plugged_in_only: true,
            ..Limits::default()
        });
        let builds = AtomicUsize::new(0);
        let roots = [files.clone()];

        let wait_chunks =
            |target: usize, indexer: &std::thread::ScopedJoinHandle<'_, Result<()>>| {
                let until = Instant::now() + Duration::from_secs(10);
                while store.chunk_count() < target
                    && !indexer.is_finished()
                    && Instant::now() < until
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(!indexer.is_finished());
                assert_eq!(store.chunk_count(), target);
            };

        std::thread::scope(|s| {
            let indexer = s.spawn(|| {
                run_with(
                    &store,
                    &embedder,
                    &roots,
                    &ctl,
                    true,
                    Duration::from_millis(200),
                    &mut || {
                        builds.fetch_add(1, Ordering::Relaxed);
                    },
                )
            });

            wait_chunks(1, &indexer);
            assert_eq!(builds.load(Ordering::Relaxed), 1);

            // Brief unplug shorter than grace keeps the live watcher and catches changes made meanwhile.
            ctl.set_power(Power {
                on_battery: true,
                ..Power::default()
            });
            std::thread::sleep(Duration::from_millis(30));
            std::fs::write(files.join("b.txt"), "beta").unwrap();
            ctl.set_power(Power::default());

            wait_chunks(2, &indexer);
            assert_eq!(builds.load(Ordering::Relaxed), 1);

            // Sustained unplug past grace tears down the watcher; plugging back in rebuilds and rescans.
            ctl.set_power(Power {
                on_battery: true,
                ..Power::default()
            });
            std::thread::sleep(Duration::from_millis(350));
            std::fs::write(files.join("c.txt"), "gamma").unwrap();
            ctl.set_power(Power::default());

            wait_chunks(3, &indexer);
            assert_eq!(builds.load(Ordering::Relaxed), 2);

            // Sustained LowPaused (low battery) past grace also tears down watches.
            ctl.set_limits(Limits::default());
            ctl.set_power(Power {
                on_battery: true,
                percent: 10.0,
                saver: false,
            });
            std::thread::sleep(Duration::from_millis(350));
            std::fs::write(files.join("d.txt"), "delta").unwrap();
            ctl.set_power(Power::default());

            wait_chunks(4, &indexer);
            assert_eq!(builds.load(Ordering::Relaxed), 3);

            ctl.reload();
            indexer.join().unwrap().unwrap();
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
