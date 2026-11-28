//! Brings the index in line with the folders, then keeps it there with inotify, as far as the
//! battery policy (`power::Mode`) allows.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::Result;
use notify::{EventKindMask, RecursiveMode, Watcher as _};
use rusqlite::Connection;

use crate::embed::{self, Embedder, Part};
use crate::extract::{self, Piece};
use crate::power::{self, Mode, Power};
use crate::store::{Stamp, Store};

/// A file event, or `None` when the mode changed.
type Msg = Option<notify::Result<notify::Event>>;

/// Changed paths remembered while paused; past this, the walk on resume is cheaper.
const MAX_DIRTY: usize = 10_000;

/// Indexer status and controls, shared by the indexer, the power watcher, the launcher and the tray.
pub struct Control {
    done: AtomicUsize,
    total: AtomicUsize,
    state: Mutex<State>,
    tx: mpsc::Sender<Msg>,
    rx: Mutex<mpsc::Receiver<Msg>>,
}

struct State {
    power: Power,
    user_paused: bool,
    mode: Mode,
}

#[derive(Clone, Copy, Debug)]
pub struct Status {
    pub mode: Mode,
    pub power: Power,
    /// Files handled out of `total` in the current pass.
    pub done: usize,
    pub total: usize,
}

impl Default for Control {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            done: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
            state: Mutex::new(State {
                power: Power::default(),
                user_paused: false,
                mode: Mode::Full,
            }),
            tx,
            rx: Mutex::new(rx),
        }
    }
}

impl Control {
    pub fn status(&self) -> Status {
        let s = self.state.lock().unwrap();
        Status {
            mode: s.mode,
            power: s.power,
            done: self.done.load(Ordering::Relaxed),
            total: self.total.load(Ordering::Relaxed),
        }
    }

    pub fn set_user_paused(&self, paused: bool) {
        self.update(|s| s.user_paused = paused);
    }

    pub fn set_power(&self, power: Power) -> Mode {
        self.update(|s| s.power = power)
    }

    fn mode(&self) -> Mode {
        self.state.lock().unwrap().mode
    }

    fn update(&self, f: impl FnOnce(&mut State)) -> Mode {
        let mut s = self.state.lock().unwrap();
        f(&mut s);
        let mode = power::next(s.mode, s.power, s.user_paused);
        if mode != s.mode {
            eprintln!("where-gemma: indexing {:?} -> {mode:?}", s.mode);
            s.mode = mode;
            let _ = self.tx.send(None);
        }
        mode
    }
}

/// Initial scan, then watch forever (unless `watch` is false).
pub fn run(
    store: &Store,
    embedder: &Embedder,
    roots: &[PathBuf],
    ctl: &Control,
    watch: bool,
) -> Result<()> {
    let mut ix = Indexer {
        store,
        conn: store.conn()?,
        embedder,
        ctl,
        pending: Vec::new(),
    };
    if !watch {
        ix.reconcile(roots)?;
        return Ok(());
    }

    let rx = ctl.rx.lock().unwrap();
    let tx = ctl.tx.clone();
    // CORE leaves out access events: a file merely opened under a root doesn't wake us.
    let mut watcher = notify::RecommendedWatcher::new(
        move |ev| {
            let _ = tx.send(Some(ev));
        },
        notify::Config::default().with_event_kinds(EventKindMask::CORE),
    )?;
    // Watch before scanning so changes made during the scan aren't missed.
    for root in roots {
        if let Err(e) = watcher.watch(root, RecursiveMode::Recursive) {
            eprintln!("where-gemma: can't watch {}: {e}", root.display());
        }
    }

    // Deferred work needs no queue: the walk compares stamps, so it finds whatever was skipped.
    let mut rescan = true;
    let mut dirty = HashSet::new();
    loop {
        let mode = ctl.mode();
        if mode == Mode::Full && rescan {
            rescan = !ix.reconcile(roots)?;
        }
        if matches!(mode, Mode::Full | Mode::Light) {
            rescan |= ix.apply(&mut dirty)?;
        } else if dirty.len() > MAX_DIRTY {
            dirty.clear();
            rescan = true;
        }

        let Ok(first) = rx.recv() else { break };
        // Debounce: gather a burst, then handle each path once. Light waits longer so a run of
        // saves costs one GPU wake.
        let quiet = if ctl.mode() == Mode::Light { 30_000 } else { 1500 };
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
        while let Ok(m) = rx.recv_timeout(Duration::from_millis(quiet)) {
            add(m);
        }
    }
    Ok(())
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
        self.ctl.done.store(0, Ordering::Relaxed);
        self.ctl.total.store(todo.len(), Ordering::Relaxed);
        for path in &todo {
            if self.ctl.mode() != Mode::Full {
                self.flush();
                let done = self.ctl.done.load(Ordering::Relaxed);
                self.ctl.total.store(done, Ordering::Relaxed);
                return Ok(false);
            }
            self.index(path);
        }
        self.flush();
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

        let mut deferred = false;
        let mut rest = changed.into_iter();
        while let Some(path) = rest.next() {
            match self.ctl.mode() {
                Mode::Full => {}
                Mode::Light if extract::heavy(&path) => {
                    deferred = true;
                    continue;
                }
                Mode::Light => {}
                Mode::LowPaused | Mode::UserPaused => {
                    dirty.insert(path);
                    dirty.extend(rest);
                    break;
                }
            }
            if self.changed(&path) {
                self.ctl.total.fetch_add(1, Ordering::Relaxed);
                self.index(&path);
            }
        }
        self.flush();
        Ok(deferred)
    }

    fn changed(&self, path: &Path) -> bool {
        let stored = self
            .conn
            .query_row(
                "SELECT mtime, size, mods FROM files WHERE path = ?1",
                [path.to_string_lossy()],
                |r| {
                    Ok(Stamp {
                        mtime: r.get(0)?,
                        size: r.get(1)?,
                        mods: r.get(2)?,
                    })
                },
            )
            .ok();
        stored != stat(path)
    }

    /// Text-only files join the pending batch; media is embedded now. Errors are per file.
    fn index(&mut self, path: &Path) {
        let res = (|| -> Result<Option<Doc>> {
            let Some(stamp) = stat(path) else {
                return Ok(None);
            };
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
            let code = extract::is_code(path);
            self.store
                .put(&mut self.conn, path, stamp, code, &pieces, &vecs)?;
            Ok(None)
        })();
        match res {
            Ok(Some(doc)) => {
                self.pending.push(doc);
                let inputs: usize = self.pending.iter().map(|d| d.texts.len()).sum();
                if inputs >= embed::MAX_BATCH {
                    self.flush();
                }
            }
            res => self.finish(path, res.map(drop)),
        }
    }

    /// Embeds the pending files in one call, so the GPU wakes once per batch, not per file.
    fn flush(&mut self) {
        let docs = std::mem::take(&mut self.pending);
        let texts: Vec<&[String]> = docs.iter().map(|d| d.texts.as_slice()).collect();
        let vecs = embed_batch(&texts, |t| self.embedder.embed(t));
        for (doc, vecs) in docs.iter().zip(vecs) {
            let code = extract::is_code(&doc.path);
            let res = vecs.and_then(|v| {
                self.store
                    .put(&mut self.conn, &doc.path, doc.stamp, code, &doc.pieces, &v)
            });
            self.finish(&doc.path, res);
        }
    }

    fn finish(&self, path: &Path, res: Result<()>) {
        if let Err(e) = res {
            eprintln!("where-gemma: skip {}: {e:#}", path.display());
        }
        self.ctl.done.fetch_add(1, Ordering::Relaxed);
    }
}

/// One embed call for every doc's texts. If it fails, retries doc by doc, so a bad file only
/// skips itself.
fn embed_batch(
    docs: &[&[String]],
    embed: impl Fn(Vec<String>) -> Result<Vec<Vec<f32>>>,
) -> Vec<Result<Vec<Vec<f32>>>> {
    if docs.len() > 1 {
        let all = docs.concat();
        let n = all.len();
        if let Ok(mut vecs) = embed(all)
            && vecs.len() == n
        {
            return docs
                .iter()
                .map(|d| Ok(vecs.drain(..d.len()).collect()))
                .collect();
        }
    }
    docs.iter().map(|d| embed(d.to_vec())).collect()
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

/// Indexable files under `dir`, `depth` levels deep, honoring .gitignore and our skip rules.
/// Symlinks aren't followed.
fn walk(dir: &Path, depth: Option<usize>, f: &mut dyn FnMut(&Path)) {
    let walker = ignore::WalkBuilder::new(dir)
        .max_depth(depth)
        .filter_entry(|e| {
            !(e.file_type().is_some_and(|t| t.is_dir())
                && extract::skip_dir(&e.file_name().to_string_lossy()))
        })
        .build();
    for entry in walker.flatten() {
        if entry.file_type().is_some_and(|t| t.is_file()) && extract::indexable(entry.path()) {
            f(entry.path());
        }
    }
}

/// XDG user dirs plus any extra lines in `~/.config/where-gemma/folders`.
pub fn roots() -> Vec<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or(home.join(".config"));
    let file = config.join("where-gemma/folders");
    if !file.exists() {
        let dirs = std::fs::read_to_string(config.join("user-dirs.dirs")).unwrap_or_default();
        let mut defaults: Vec<String> = [
            "DOCUMENTS",
            "DOWNLOAD",
            "DESKTOP",
            "PICTURES",
            "MUSIC",
            "VIDEOS",
        ]
        .iter()
        .filter_map(|k| {
            let line = dirs
                .lines()
                .find(|l| l.starts_with(&format!("XDG_{k}_DIR=")))?;
            let v = line.split_once('=')?.1.trim_matches('"');
            Some(v.replace("$HOME", &home.to_string_lossy()))
        })
        .filter(|d| Path::new(d) != home)
        .collect();
        if defaults.is_empty() {
            defaults = [
                "Documents",
                "Downloads",
                "Desktop",
                "Pictures",
                "Music",
                "Videos",
            ]
            .iter()
            .map(|d| home.join(d).to_string_lossy().into_owned())
            .collect();
        }
        let _ = std::fs::create_dir_all(file.parent().unwrap());
        let body = format!(
            "# One folder per line. Code (code: prefix) is indexed from these too.\n{}\n",
            defaults.join("\n")
        );
        let _ = std::fs::write(&file, body);
    }
    std::fs::read_to_string(&file)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            l.strip_prefix("~/")
                .map_or_else(|| PathBuf::from(l), |rest| home.join(rest))
        })
        .filter(|p| p.is_dir())
        .collect()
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
            if let Err(e) = run(&store, &embedder, &roots(), &ctl, true) {
                eprintln!("where-gemma: indexer stopped: {e:#}");
            }
        })
        .expect("spawn indexer");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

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
}
