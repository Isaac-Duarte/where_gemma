//! Brings the index in line with the folders, then keeps it there with inotify, as far as the
//! battery policy (`power::Mode`) allows.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::Result;
use notify::{EventKindMask, RecursiveMode, Watcher as _};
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

/// Initial scan, then watch forever (unless `watch` is false).
pub fn run(
    store: &Store,
    embedder: &Embedder,
    roots: &[PathBuf],
    ctl: &Arc<Control>,
    watch: bool,
) -> Result<()> {
    let pace = ctl.clone();
    let embedder = embedder.background(move |busy| pace.rest(busy));
    let mut ix = Indexer {
        store,
        conn: store.conn()?,
        embedder: &embedder,
        ctl,
        pending: Vec::new(),
    };
    if !watch {
        ix.reconcile(roots)?;
        return Ok(());
    }

    // A panic in an earlier run poisons the lock; the receiver itself is fine.
    let rx = ctl.rx.lock().unwrap_or_else(PoisonError::into_inner);
    let tx = ctl.tx.clone();
    // CORE leaves out access events: a file merely opened under a root doesn't wake us.
    let mut watcher = notify::RecommendedWatcher::new(
        move |ev| {
            let _ = tx.send(Some(ev));
        },
        notify::Config::default().with_event_kinds(EventKindMask::CORE),
    )?;
    // Left from watching other folders; the walk below finds anything they meant.
    while rx.try_recv().is_ok() {}
    // Watch before scanning so changes made during the scan aren't missed.
    for root in roots {
        if let Err(e) = watcher.watch(root, RecursiveMode::Recursive) {
            eprintln!("where-gemma: can't watch {}: {e}", root.display());
        }
    }

    // Deferred work needs no queue: the walk compares stamps, so it finds whatever was skipped.
    let mut rescan = true;
    let mut dirty = HashSet::new();
    // After a failed pass: when to try again, and the wait that led there.
    let (mut retry, mut delay) = (None::<Instant>, Duration::ZERO);
    while !ctl.reloading() {
        if retry.is_none_or(|at| Instant::now() >= at) {
            ctl.waiting.store(false, Ordering::Relaxed);
            ctl.failed.store(false, Ordering::Relaxed);
            match ix.pass(roots, &mut rescan, &mut dirty) {
                Ok(()) => (retry, delay) = (None, Duration::ZERO),
                Err(e) => {
                    delay = backoff(delay);
                    eprintln!(
                        "where-gemma: {e:#}; retrying in {} min",
                        delay.as_secs() / 60
                    );
                    retry = Some(Instant::now() + delay);
                    let gpu = e.is::<Unavailable>();
                    let shown = if gpu { &ctl.waiting } else { &ctl.failed };
                    shown.store(true, Ordering::Relaxed);
                }
            }
            ix.embedder.release();
        }
        // Paused or waiting for long: the walk is cheaper than the list.
        if dirty.len() > MAX_DIRTY {
            dirty.clear();
            rescan = true;
        }

        let first = match retry {
            Some(at) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let first = match first {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        // Debounce: gather a burst, then handle each path once. Light waits longer so a run of
        // saves costs one GPU wake.
        let quiet = if ctl.mode() == Mode::Light {
            30_000
        } else {
            1500
        };
        let mut add = |m: Msg| match m {
            Some(Ok(ev)) => {
                rescan |= ev.need_rescan();
                dirty.extend(ev.paths);
            }
            Some(Err(e)) => {
                eprintln!("where-gemma: watch: {e}");
                rescan = true;
            }
            None => {}
        };
        add(first);
        while !ctl.reloading()
            && let Ok(m) = rx.recv_timeout(Duration::from_millis(quiet))
        {
            add(m);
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
        let known = self.store.known(&self.conn)?;
        let mut seen = HashSet::new();
        let mut todo = Vec::new();
        for root in roots {
            walk(root, None, &mut |p| {
                seen.insert(p.to_path_buf());
                if known.get(p) != stat(p).as_ref() {
                    todo.push(p.to_path_buf());
                }
            });
        }
        for gone in known.keys().filter(|p| !seen.contains(*p)) {
            self.store.remove(&self.conn, gone)?;
        }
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
    /// True if Light skipped heavy files, which the next walk picks up.
    fn apply(&mut self, dirty: &mut HashSet<PathBuf>) -> Result<bool> {
        let mut changed = Vec::new();
        let mut by_dir: HashMap<PathBuf, HashSet<PathBuf>> = HashMap::new();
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
                walk(&path, None, &mut |p| changed.push(p.to_path_buf()));
            } else if !path.exists() {
                self.store.remove(&self.conn, &path)?;
            } else if let Some(dir) = path.parent() {
                by_dir.entry(dir.to_path_buf()).or_default().insert(path);
            }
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

        let mut deferred = false;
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
    let conn = store.conn()?;
    for path in store.known(&conn)?.into_keys() {
        if !folders.iter().any(|f| path.starts_with(f)) || excluded(&path) {
            store.remove(&conn, &path)?;
        }
    }
    Ok(())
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

/// Indexable files under `dir`, `depth` levels deep, honoring .gitignore, our skip rules and the
/// config's `exclude`.
/// Symlinks aren't followed.
fn walk(dir: &Path, depth: Option<usize>, f: &mut dyn FnMut(&Path)) {
    let walker = ignore::WalkBuilder::new(dir)
        .max_depth(depth)
        .filter_entry(|e| {
            let is_dir = e.file_type().is_some_and(|t| t.is_dir());
            !(is_dir && extract::skip_dir(&e.file_name().to_string_lossy()))
                && !config::get().excluded(e.path(), is_dir)
        })
        .build();
    for entry in walker.flatten() {
        if entry.file_type().is_some_and(|t| t.is_file()) && extract::indexable(entry.path()) {
            f(entry.path());
        }
    }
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
    use std::sync::atomic::AtomicBool;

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
}
