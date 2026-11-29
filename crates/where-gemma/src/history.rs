//! What was searched, pinned and opened from the launcher: `searches.toml` in the data
//! directory, private to the user.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, mpsc};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::config::data_dir;
use crate::index::store::Hit;

const QUERIES: usize = 50;
const OPENED: usize = 200;
/// The most a file's use adds to its meaning score: a quarter of what marks a better match
/// (the keyword boost is 0.08, the name boost 0.15), so it only settles near-ties.
const FAVOR: f32 = 0.02;
/// Among name matches, where shorter is closer: the most characters use makes up for. A name
/// two or more characters longer can never pass.
const FAVOR_CHARS: f32 = 2.0;
/// Use counts half as much after this long.
const HALF_LIFE: f32 = 14.0 * 86_400.0;

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Searches {
    /// Queries a result was activated from, newest first.
    pub recent: Vec<String>,
    /// Pinned queries, in the order pinned.
    pub saved: Vec<String>,
    /// Files opened from the launcher, and when (unix seconds).
    pub opened: BTreeMap<String, i64>,
}

impl Searches {
    fn searched(&mut self, query: &str) {
        self.recent.retain(|q| q != query);
        self.recent.insert(0, query.to_string());
        self.recent.truncate(QUERIES);
    }

    fn toggle_saved(&mut self, query: &str) {
        match self.saved.iter().position(|q| q == query) {
            Some(i) => {
                self.saved.remove(i);
            }
            None => self.saved.push(query.to_string()),
        }
    }

    fn open_at(&mut self, path: &Path, now: i64) {
        self.opened.insert(path.to_string_lossy().into_owned(), now);
        while self.opened.len() > OPENED {
            let oldest = self.opened.iter().min_by_key(|(_, at)| **at);
            let Some(path) = oldest.map(|(path, _)| path.clone()) else {
                break;
            };
            self.opened.remove(&path);
        }
    }
}

fn file() -> PathBuf {
    data_dir().join("searches.toml")
}

fn read(file: &Path) -> Result<Searches> {
    match std::fs::read_to_string(file) {
        Ok(text) => toml::from_str(&text).context("parsing searches.toml"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Searches::default()),
        Err(e) => Err(e).context("reading searches.toml"),
    }
}

/// Reads, changes and replaces the file. One that can't be read is left as it is, so a bad
/// edit can't cost the saved searches.
fn update(file: &Path, change: impl FnOnce(&mut Searches)) -> Result<()> {
    static WRITE: Mutex<()> = Mutex::new(());
    let _one = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut searches = read(file)?;
    change(&mut searches);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let new = file.with_extension("new");
    let _ = std::fs::remove_file(&new);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&new)?
        .write_all(toml::to_string(&searches)?.as_bytes())?;
    std::fs::rename(new, file)?;
    Ok(())
}

static CACHE: LazyLock<Mutex<Option<(PathBuf, Searches)>>> = LazyLock::new(Mutex::default);
static WRITER: LazyLock<mpsc::Sender<(PathBuf, Searches)>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel::<(PathBuf, Searches)>();
    std::thread::Builder::new()
        .name("where-gemma-history".into())
        .spawn(move || {
            while let Ok(mut latest) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    latest = newer;
                }
                let (path, snapshot) = latest;
                if let Err(e) = update(&path, |disk| *disk = snapshot) {
                    eprintln!("where-gemma: search history not saved: {e:#}");
                }
            }
        })
        .expect("spawn history writer thread");
    tx
});

fn read_or_default(path: &Path) -> Searches {
    read(path).unwrap_or_else(|e| {
        eprintln!("where-gemma: {e:#}");
        Searches::default()
    })
}

pub fn load() -> Searches {
    let path = file();
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    match cache.as_ref() {
        Some((cached_path, searches)) if cached_path == &path => searches.clone(),
        _ => {
            let loaded = read_or_default(&path);
            *cache = Some((path, loaded.clone()));
            loaded
        }
    }
}

fn save(change: impl FnOnce(&mut Searches)) {
    let path = file();
    let snapshot = {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let needs_load = cache.as_ref().is_none_or(|(p, _)| p != &path);
        if needs_load {
            *cache = Some((path.clone(), read_or_default(&path)));
        }
        let searches = &mut cache.as_mut().unwrap().1;
        change(searches);
        searches.clone()
    };
    let _ = WRITER.send((path, snapshot));
}

pub fn searched(query: &str) {
    save(|s| s.searched(query));
}

pub fn toggle_saved(query: &str) {
    save(|s| s.toggle_saved(query));
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn opened(path: &Path) {
    save(|s| s.open_at(path, now()));
}

impl Searches {
    /// 1 for a file opened just now, fading by half every `HALF_LIFE`; 0 for one never opened.
    fn freshness(&self, path: &Path, now: i64) -> f32 {
        let at = path.to_str().and_then(|p| self.opened.get(p));
        at.map_or(0.0, |at| {
            0.5f32.powf(now.saturating_sub(*at).max(0) as f32 / HALF_LIFE)
        })
    }

    fn favor_at(&self, hits: &mut [Hit], now: i64) {
        let score = |h: &Hit| h.score + FAVOR * self.freshness(&h.path, now);
        hits.sort_by(|a, b| score(b).total_cmp(&score(a)));
    }

    fn favor_names_at(&self, hits: &mut [Hit], now: i64) {
        let length = |h: &Hit| {
            let name = h.path.file_name().map_or(0, |n| n.len());
            name as f32 - FAVOR_CHARS * self.freshness(&h.path, now)
        };
        // A name hit's score is its date boost: those days stay first.
        hits.sort_by(|a, b| {
            let days = b.score.total_cmp(&a.score);
            days.then_with(|| length(a).total_cmp(&length(b)))
        });
    }

    /// Reorders meaning matches, best first, so a file in use wins a near-tie. Scores are
    /// left as they were.
    pub fn favor(&self, hits: &mut [Hit]) {
        self.favor_at(hits, now());
    }

    /// The same for name matches, which are ordered by the length of the name.
    pub fn favor_names(&self, hits: &mut [Hit]) {
        self.favor_names_at(hits, now());
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    use super::{OPENED, QUERIES, Searches, read, update};
    use crate::index::store::Hit;

    #[test]
    fn history_dedupes_and_caps_and_pins_toggle() {
        let mut s = Searches::default();
        for i in 0..QUERIES + 5 {
            s.searched(&format!("q{i}"));
        }
        s.searched("q10");
        assert_eq!(s.recent.len(), QUERIES);
        assert_eq!(s.recent[..2], ["q10", "q54"]);
        assert_eq!(s.recent.iter().filter(|q| *q == "q10").count(), 1);

        s.toggle_saved("ext:pdf in:Taxes");
        s.toggle_saved("code: retry");
        s.toggle_saved("ext:pdf in:Taxes");
        assert_eq!(s.saved, ["code: retry"]);

        for i in 0..=OPENED {
            s.open_at(Path::new(&format!("/f{i}")), i as i64);
        }
        assert_eq!(s.opened.len(), OPENED);
        assert!(!s.opened.contains_key("/f0"));
    }

    #[test]
    fn use_breaks_near_ties_but_a_clearly_better_match_still_wins() {
        const DAY: i64 = 86_400;
        let now = 100 * DAY;
        let order = |opened: &[(&str, i64)], files: &[(&str, f32)], by_name: bool| {
            let mut s = Searches::default();
            for (path, days_ago) in opened {
                s.open_at(Path::new(path), now - days_ago * DAY);
            }
            let mut hits: Vec<Hit> = files
                .iter()
                .map(|(path, score)| Hit {
                    path: path.into(),
                    loc: String::new(),
                    text: String::new(),
                    score: *score,
                    mtime: 0,
                    similar: Vec::new(),
                    matches: Vec::new(),
                })
                .collect();
            match by_name {
                true => s.favor_names_at(&mut hits, now),
                false => s.favor_at(&mut hits, now),
            }
            let paths = hits.iter().map(|h| h.path.to_str().unwrap().to_string());
            paths.collect::<Vec<_>>().join(" ")
        };

        let near = [("/a", 0.500), ("/b", 0.490)];
        assert_eq!(order(&[], &near, false), "/a /b");
        assert_eq!(order(&[("/b", 0)], &near, false), "/b /a");
        // Faded: two months on it no longer covers the gap.
        assert_eq!(order(&[("/b", 60)], &near, false), "/a /b");
        // Both used: the later one, and never past a gap wider than the boost.
        assert_eq!(order(&[("/a", 20), ("/b", 0)], &near, false), "/b /a");
        let clear = [("/a", 0.500), ("/b", 0.479), ("/c", 0.420)];
        assert_eq!(order(&[("/b", 0), ("/c", 0)], &clear, false), "/a /b /c");

        // Names come shortest first, then newest; use passes one at most a character shorter.
        let names = [("/d/tax.md", 0.), ("/d/taxi.md", 0.), ("/e/taxi.md", 0.)];
        assert_eq!(order(&[], &names, true), "/d/tax.md /d/taxi.md /e/taxi.md");
        assert_eq!(
            order(&[("/e/taxi.md", 0)], &names, true),
            "/e/taxi.md /d/tax.md /d/taxi.md"
        );
        let longer = [("/d/tax.md", 0.), ("/d/taxes.md", 0.)];
        assert_eq!(
            order(&[("/d/taxes.md", 0)], &longer, true),
            "/d/tax.md /d/taxes.md"
        );
    }

    #[test]
    fn the_file_is_private_and_a_broken_one_is_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("wg-history-{}", std::process::id()));
        let file = dir.join("searches.toml");
        update(&file, |s| s.searched("in:\"My Notes\" tax")).unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(read(&file).unwrap().recent, ["in:\"My Notes\" tax"]);

        std::fs::write(&file, "saved = [").unwrap();
        assert!(update(&file, |s| s.searched("x")).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "saved = [");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
