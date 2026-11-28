//! Brings the index in line with the folders, then keeps it there with inotify.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::Result;
use notify::{RecursiveMode, Watcher as _};
use rusqlite::Connection;

use crate::embed::{self, Embedder, Part};
use crate::extract;
use crate::store::{Stamp, Store};

#[derive(Default)]
pub struct Progress {
    pub done: AtomicUsize,
    pub total: AtomicUsize,
    pub paused: AtomicBool,
}

/// Initial scan, then watch forever (unless `watch` is false).
pub fn run(
    store: &Store,
    embedder: &Embedder,
    roots: &[PathBuf],
    progress: &Progress,
    watch: bool,
) -> Result<()> {
    let mut conn = store.conn()?;
    let (tx, rx) = mpsc::channel();
    // Watch before scanning so changes made during the scan aren't missed.
    let mut watcher = notify::recommended_watcher(tx)?;
    if watch {
        for root in roots {
            if let Err(e) = watcher.watch(root, RecursiveMode::Recursive) {
                eprintln!("where-gemma: can't watch {}: {e}", root.display());
            }
        }
    }

    let known = store.known(&conn)?;
    let mut seen = HashSet::new();
    let mut todo = Vec::new();
    for root in roots {
        walk(root, &mut |p| {
            seen.insert(p.to_path_buf());
            if known.get(p) != stat(p).as_ref() {
                todo.push(p.to_path_buf());
            }
        });
    }
    for gone in known.keys().filter(|p| !seen.contains(*p)) {
        store.remove(&conn, gone)?;
    }
    progress.total.store(todo.len(), Ordering::Relaxed);
    for path in &todo {
        wait_while_paused(progress);
        index_file(store, &mut conn, embedder, path);
        progress.done.fetch_add(1, Ordering::Relaxed);
    }
    if !watch {
        return Ok(());
    }

    // Debounce: gather a burst of events, then handle each path once.
    while let Ok(first) = rx.recv() {
        let mut paths = HashSet::new();
        let mut add = |ev: notify::Result<notify::Event>| {
            if let Ok(ev) = ev {
                paths.extend(ev.paths);
            }
        };
        add(first);
        while let Ok(ev) = rx.recv_timeout(Duration::from_millis(1500)) {
            add(ev);
        }
        for path in paths {
            wait_while_paused(progress);
            if path
                .ancestors()
                .filter_map(|a| a.file_name()?.to_str())
                .any(extract::skip_dir)
            {
                continue;
            }
            if path.is_dir() {
                walk(&path, &mut |p| {
                    index_if_changed(store, &mut conn, embedder, p)
                });
            } else if path.exists() {
                index_if_changed(store, &mut conn, embedder, &path);
            } else {
                store.remove(&conn, &path)?;
            }
        }
    }
    Ok(())
}

fn wait_while_paused(progress: &Progress) {
    while progress.paused.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn index_if_changed(store: &Store, conn: &mut Connection, embedder: &Embedder, path: &Path) {
    if !extract::indexable(path) {
        return;
    }
    let indexed = conn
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
    if indexed != stat(path) {
        index_file(store, conn, embedder, path);
    }
}

/// Errors are per file and non-fatal: log and move on.
fn index_file(store: &Store, conn: &mut Connection, embedder: &Embedder, path: &Path) {
    let res = (|| -> Result<()> {
        let Some(stamp) = stat(path) else {
            return Ok(());
        };
        let mut pieces = extract::pieces(path)?;
        let title = path.file_name().unwrap_or_default().to_string_lossy();
        let inputs = pieces
            .iter_mut()
            .map(|p| match p.media.take() {
                Some(part) => vec![part],
                None => vec![Part::Text(embed::document_prompt(&title, &p.text))],
            })
            .collect();
        let vecs = embedder.embed_parts(inputs)?;
        store.put(conn, path, stamp, extract::is_code(path), &pieces, &vecs)
    })();
    if let Err(e) = res {
        eprintln!("where-gemma: skip {}: {e:#}", path.display());
    }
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

/// Every indexable file under `dir`, skipping hidden and build directories. Symlinks aren't followed.
fn walk(dir: &Path, f: &mut dyn FnMut(&Path)) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        let path = entry.path();
        if ft.is_dir() {
            if !extract::skip_dir(&entry.file_name().to_string_lossy()) {
                walk(&path, f);
            }
        } else if ft.is_file() && extract::indexable(&path) {
            f(&path);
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

pub fn start(store: Arc<Store>, embedder: Embedder, progress: Arc<Progress>) {
    std::thread::Builder::new()
        .name("indexer".into())
        .spawn(move || {
            if let Err(e) = run(&store, &embedder, &roots(), &progress, true) {
                eprintln!("where-gemma: indexer stopped: {e:#}");
            }
        })
        .expect("spawn indexer");
}
