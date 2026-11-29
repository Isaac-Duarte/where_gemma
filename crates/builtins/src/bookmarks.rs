//! Built-in search of local browser bookmarks and history (`web:`), Firefox and Chromium
//! families, Flatpaks included. Read-only: a live database is copied to a private directory and
//! the copy is read, so nothing here ever opens or locks a browser's own file.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use rusqlite::Connection;
use serde_json::Value;
use where_gemma_plugin::{Action, Item, Preview, Provider, SecondaryAction};

const MAX_RESULTS: usize = 50;
/// Newest history rows read per profile.
// shortcut: older visits aren't searched; search the copied database directly if that is missed.
const HISTORY: usize = 20_000;
/// Seconds from 1601, where Chromium counts from, to 1970.
const WEBKIT_EPOCH: i64 = 11_644_473_600;
const REFRESH_COOLDOWN: Duration = Duration::from_secs(60);

/// Profile roots of the Firefox family, under the home and under the XDG config directory.
const FIREFOX_HOME: [(&str, &str); 10] = [
    ("Firefox", ".mozilla/firefox"),
    ("Zen", ".zen"),
    ("LibreWolf", ".librewolf"),
    ("Waterfox", ".waterfox"),
    ("Firefox", ".var/app/org.mozilla.firefox/.mozilla/firefox"),
    (
        "Firefox",
        ".var/app/org.mozilla.firefox/config/mozilla/firefox",
    ),
    ("Zen", ".var/app/app.zen_browser.zen/.zen"),
    ("Zen", ".var/app/app.zen_browser.zen/config/zen"),
    (
        "LibreWolf",
        ".var/app/io.gitlab.librewolf-community/.librewolf",
    ),
    ("Waterfox", ".var/app/net.waterfox.waterfox/.waterfox"),
];
const FIREFOX_CONFIG: [(&str, &str); 2] = [("Firefox", "mozilla/firefox"), ("Zen", "zen")];

/// The same for the Chromium family.
const CHROMIUM_CONFIG: [(&str, &str); 11] = [
    ("Chrome", "google-chrome"),
    ("Chrome Beta", "google-chrome-beta"),
    ("Chrome Dev", "google-chrome-unstable"),
    ("Chromium", "chromium"),
    ("Brave", "BraveSoftware/Brave-Browser"),
    ("Brave Beta", "BraveSoftware/Brave-Browser-Beta"),
    ("Brave Nightly", "BraveSoftware/Brave-Browser-Nightly"),
    ("Brave Origin", "BraveSoftware/Brave-Origin"),
    ("Edge", "microsoft-edge"),
    ("Vivaldi", "vivaldi"),
    ("Helium", "net.imput.helium"),
];
const CHROMIUM_HOME: [(&str, &str); 7] = [
    ("Chrome", ".var/app/com.google.Chrome/config/google-chrome"),
    (
        "Chrome Dev",
        ".var/app/com.google.ChromeDev/config/google-chrome-unstable",
    ),
    ("Chromium", ".var/app/org.chromium.Chromium/config/chromium"),
    (
        "Chromium",
        ".var/app/io.github.ungoogled_software.ungoogled_chromium/config/chromium",
    ),
    (
        "Brave",
        ".var/app/com.brave.Browser/config/BraveSoftware/Brave-Browser",
    ),
    ("Edge", ".var/app/com.microsoft.Edge/config/microsoft-edge"),
    ("Vivaldi", ".var/app/com.vivaldi.Vivaldi/config/vivaldi"),
];

/// Where profiles are looked for and copies made. The default finds nothing.
#[derive(Clone, Default)]
pub struct BrowserEnv {
    pub home: PathBuf,
    pub config: PathBuf,
    /// Private copies of live databases go here, briefly.
    pub runtime: PathBuf,
}

impl BrowserEnv {
    pub fn current() -> Self {
        let var = |name| {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let home = var("HOME").unwrap_or_default();
        Self {
            config: var("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config")),
            runtime: var("XDG_RUNTIME_DIR").unwrap_or_else(std::env::temp_dir),
            home,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// Firefox's `places.sqlite`: bookmarks and history together.
    Places,
    /// Chromium's `Bookmarks` JSON.
    Marks,
    /// Chromium's `History` database.
    History,
}

struct Source {
    browser: &'static str,
    kind: Kind,
    path: PathBuf,
}

#[derive(Clone)]
struct Entry {
    title: String,
    url: String,
    /// Title and URL, lowercased once for matching.
    lower: String,
    browser: &'static str,
    bookmark: bool,
    /// Unix seconds of the last visit or use.
    visited: i64,
}

impl Entry {
    /// `None` for what shouldn't be handed to `xdg-open`: bookmarklets, internal pages.
    fn new(
        title: String,
        url: String,
        browser: &'static str,
        bookmark: bool,
        visited: i64,
    ) -> Option<Self> {
        let web = ["http://", "https://", "ftp://", "file://"];
        if !web.iter().any(|scheme| url.starts_with(scheme)) {
            return None;
        }
        let title = title.trim().to_string();
        let lower = format!("{title}\n{url}").to_lowercase();
        Some(Self {
            title,
            url,
            lower,
            browser,
            bookmark,
            visited,
        })
    }
}

/// Size and mtime of a database and its write-ahead log: changed means read again.
type Stamp = [Option<(u64, SystemTime)>; 2];

fn stamp(path: &Path) -> Stamp {
    [path.to_path_buf(), beside(path, "-wal")].map(|p| {
        std::fs::metadata(p)
            .ok()
            .and_then(|m| Some((m.len(), m.modified().ok()?)))
    })
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn sources(env: &BrowserEnv) -> Vec<Source> {
    let mut out = Vec::new();
    let roots = |base: &Path, list: &[(&'static str, &str)]| -> Vec<(&'static str, PathBuf)> {
        // A relative base would search the working directory.
        list.iter()
            .filter(|_| base.is_absolute())
            .map(|(browser, dir)| (*browser, base.join(dir)))
            .collect()
    };
    let profiles = |root: &Path| -> Vec<PathBuf> {
        let dirs = std::fs::read_dir(root).into_iter().flatten().flatten();
        let mut dirs: Vec<PathBuf> = dirs.map(|d| d.path()).filter(|p| p.is_dir()).collect();
        dirs.sort();
        dirs
    };
    let mut add = |browser, kind, path: PathBuf| {
        if path.is_file() {
            out.push(Source {
                browser,
                kind,
                path,
            });
        }
    };
    let firefox = [
        roots(&env.home, &FIREFOX_HOME),
        roots(&env.config, &FIREFOX_CONFIG),
    ];
    for (browser, root) in firefox.concat() {
        for profile in profiles(&root) {
            add(browser, Kind::Places, profile.join("places.sqlite"));
        }
    }
    let chromium = [
        roots(&env.config, &CHROMIUM_CONFIG),
        roots(&env.home, &CHROMIUM_HOME),
    ];
    for (browser, root) in chromium.concat() {
        for profile in profiles(&root) {
            add(browser, Kind::Marks, profile.join("Bookmarks"));
            add(browser, Kind::History, profile.join("History"));
        }
    }
    out
}

/// A private copy of a database and its logs, removed when dropped.
// shortcut: the whole file is copied (to tmpfs) whenever it changed; with a profile of hundreds
// of MB, copy to the cache directory instead.
struct Snapshot(PathBuf);

impl Snapshot {
    fn of(db: &Path, runtime: &Path) -> std::io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = runtime.join(format!(
            "where-gemma-bm-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        // Fails if anything is already there, so nobody can have planted it.
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let copy = Self(dir);
        std::fs::copy(db, copy.db())?;
        for log in ["-wal", "-journal"] {
            match std::fs::copy(beside(db, log), beside(&copy.db(), log)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        Ok(copy)
    }

    fn db(&self) -> PathBuf {
        self.0.join("db")
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Rows of (title, url, unix seconds, is a bookmark).
fn rows(conn: &Connection, sql: &str, browser: &'static str) -> rusqlite::Result<Vec<Entry>> {
    let mut stmt = conn.prepare(sql)?;
    let found = stmt.query_map([], |r| {
        Ok(Entry::new(
            r.get::<_, Option<String>>(0)?.unwrap_or_default(),
            r.get(1)?,
            browser,
            r.get(3)?,
            r.get::<_, Option<i64>>(2)?.unwrap_or_default(),
        ))
    })?;
    // A row that doesn't decode costs only itself.
    Ok(found.flatten().flatten().collect())
}

/// The entries of a Chromium `Bookmarks` file.
fn chromium_marks(json: &Value, browser: &'static str, out: &mut Vec<Entry>) {
    let text = |key| json.get(key).and_then(Value::as_str).unwrap_or_default();
    if text("type") == "url" {
        let micros = ["date_last_used", "date_added"]
            .into_iter()
            .find_map(|key| text(key).parse::<i64>().ok().filter(|t| *t > 0))
            .unwrap_or_default();
        out.extend(Entry::new(
            text("name").into(),
            text("url").into(),
            browser,
            true,
            micros / 1_000_000 - WEBKIT_EPOCH,
        ));
        return;
    }
    let children = json.get("children").and_then(Value::as_array);
    for child in children.into_iter().flatten() {
        chromium_marks(child, browser, out);
    }
}

fn read(source: &Source, runtime: &Path) -> Result<Vec<Entry>, Box<dyn std::error::Error>> {
    let browser = source.browser;
    if source.kind == Kind::Marks {
        let json: Value = serde_json::from_slice(&std::fs::read(&source.path)?)?;
        let mut out = Vec::new();
        let roots = json.get("roots").and_then(Value::as_object);
        for root in roots.into_iter().flat_map(|r| r.values()) {
            chromium_marks(root, browser, &mut out);
        }
        return Ok(out);
    }
    let copy = Snapshot::of(&source.path, runtime)?;
    // Writable, as the copy's log has to be replayed.
    let conn = Connection::open(copy.db())?;
    let found = match source.kind {
        Kind::Places => {
            let mut all = rows(
                &conn,
                "SELECT COALESCE(NULLIF(b.title, ''), p.title), p.url,
                        COALESCE(p.last_visit_date, b.dateAdded) / 1000000, 1
                 FROM moz_bookmarks b JOIN moz_places p ON p.id = b.fk
                 WHERE b.type = 1 ORDER BY b.title IS NULL",
                browser,
            )?;
            all.extend(rows(
                &conn,
                &format!(
                    "SELECT title, url, last_visit_date / 1000000, 0 FROM moz_places
                     WHERE visit_count > 0 AND hidden = 0
                     ORDER BY last_visit_date DESC LIMIT {HISTORY}"
                ),
                browser,
            )?);
            all
        }
        _ => rows(
            &conn,
            &format!(
                "SELECT title, url, last_visit_time / 1000000 - {WEBKIT_EPOCH}, 0 FROM urls
                 WHERE hidden = 0 ORDER BY last_visit_time DESC LIMIT {HISTORY}"
            ),
            browser,
        )?,
    };
    Ok(found)
}

/// One entry per URL: bookmarks first, then history, each newest first.
fn merge<'a>(all: impl Iterator<Item = &'a Entry>) -> Vec<Entry> {
    let mut all: Vec<&Entry> = all.collect();
    // Stable, so among equals a source's titled bookmark stays ahead of its tag rows.
    all.sort_by_key(|e| (!e.bookmark, std::cmp::Reverse(e.visited)));
    let mut seen = HashSet::new();
    all.retain(|e| seen.insert(e.url.as_str()));
    all.into_iter().cloned().collect()
}

pub struct Bookmarks {
    env: BrowserEnv,
    /// What each source held when last read. Locked for the length of a refresh.
    loaded: Mutex<HashMap<PathBuf, (Stamp, Vec<Entry>)>>,
    /// When sources were last checked so active typing doesn't copy 100 MB+ browser DBs repeatedly.
    last_refresh: Mutex<Option<Instant>>,
    /// The merged entries queries read; never locked while files are.
    entries: RwLock<Arc<Vec<Entry>>>,
}

impl Bookmarks {
    pub fn new(env: BrowserEnv) -> Self {
        Self {
            env,
            loaded: Mutex::default(),
            last_refresh: Mutex::default(),
            entries: RwLock::default(),
        }
    }

    fn refresh_inner(&self, force: bool) {
        let mut last = self.last_refresh.lock().unwrap_or_else(|e| e.into_inner());
        if !force && last.is_some_and(|t| t.elapsed() < REFRESH_COOLDOWN) {
            return;
        }
        let mut loaded = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
        let sources = sources(&self.env);
        let before = loaded.len();
        loaded.retain(|path, _| sources.iter().any(|s| &s.path == path));
        let mut changed = loaded.len() != before;
        for source in &sources {
            let now = stamp(&source.path);
            if loaded.get(&source.path).is_some_and(|(was, _)| *was == now) {
                continue;
            }
            match read(source, &self.env.runtime) {
                Ok(entries) => {
                    loaded.insert(source.path.clone(), (now, entries));
                    changed = true;
                }
                // Keeps what was read before; the next refresh tries again.
                Err(e) => eprintln!(
                    "where-gemma: {} {:?} not read: {e}",
                    source.browser, source.kind
                ),
            }
        }
        if changed {
            // In source order, so equal entries merge the same way every time.
            let all = sources.iter().filter_map(|s| loaded.get(&s.path));
            let merged = merge(all.flat_map(|(_, entries)| entries));
            *self.entries.write().unwrap() = Arc::new(merged);
        }
        *last = Some(Instant::now());
    }

    #[cfg(test)]
    fn refresh_now(&self) {
        self.refresh_inner(true);
    }
}

impl Provider for Bookmarks {
    fn id(&self) -> &str {
        "web"
    }

    fn name(&self) -> &str {
        "Web"
    }

    fn prefixes(&self) -> Vec<&str> {
        vec![":web", ":bookmarks"]
    }

    fn unscoped(&self) -> bool {
        false
    }

    fn on_demand(&self) -> bool {
        true
    }

    /// Reads the sources that changed since last time, rate-limited by `REFRESH_COOLDOWN`.
    fn refresh(&self) {
        self.refresh_inner(false);
    }

    fn query(&self, query: &str, scoped: bool) -> Vec<Item> {
        if !scoped {
            return Vec::new();
        }
        let entries = self.entries.read().unwrap().clone();
        let query = query.to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        let starts = |e: &Entry, word: &str| {
            let title = e
                .lower
                .split_once('\n')
                .map_or(e.lower.as_str(), |(t, _)| t);
            title
                .split(|c: char| !c.is_alphanumeric())
                .any(|t| t.starts_with(word))
        };
        let mut found: Vec<((bool, bool, usize), &Entry)> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| words.iter().all(|w| e.lower.contains(w)))
            .map(|(i, e)| {
                let key = (!e.bookmark, !words.iter().all(|w| starts(e, w)), i);
                (key, e)
            })
            .collect();
        if found.len() > MAX_RESULTS {
            found.select_nth_unstable_by_key(MAX_RESULTS - 1, |&(key, _)| key);
            found.truncate(MAX_RESULTS);
        }
        found.sort_unstable_by_key(|&(key, _)| key);
        found
            .into_iter()
            .enumerate()
            .map(|(idx, (_, e))| item(e, idx))
            .collect()
    }
}

fn item(entry: &Entry, idx: usize) -> Item {
    let (what, icon) = match entry.bookmark {
        true => ("Bookmark", "bookmark"),
        false => ("History", "globe"),
    };
    let title = match entry.title.is_empty() {
        true => entry.url.clone(),
        false => entry.title.clone(),
    };
    let host = entry.url.split_once("://").map_or("", |(_, rest)| rest);
    Item {
        id: entry.url.clone(),
        title,
        subtitle: format!("{what} · {host}"),
        icon: icon.into(),
        verb: "Open".into(),
        priority: 10_000_i32.saturating_sub(idx as i32),
        preview: Some(Preview::Text {
            text: format!("{}\n\n{what} in {}", entry.url, entry.browser),
            mono: false,
        }),
        action: Action::Open {
            target: entry.url.clone(),
        },
        secondary: Some(SecondaryAction {
            verb: "Copy URL".into(),
            action: Action::Copy {
                text: entry.url.clone(),
            },
        }),
        extra_actions: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn titles(found: &[Item]) -> Vec<&str> {
        found.iter().map(|i| i.title.as_str()).collect()
    }

    #[test]
    fn reads_both_families_from_copies_with_bookmarks_first() {
        let root = std::env::temp_dir().join(format!("wg-bm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let firefox = root.join("config/mozilla/firefox/abc.default");
        let brave =
            root.join("home/.var/app/com.brave.Browser/config/BraveSoftware/Brave-Browser/Default");
        let runtime = root.join("run");
        for dir in [&firefox, &brave, &runtime] {
            std::fs::create_dir_all(dir).unwrap();
        }
        // Left open and uncheckpointed, as a running browser leaves it: the rows are in the WAL.
        let places = Connection::open(firefox.join("places.sqlite")).unwrap();
        places
            .execute_batch(
                "PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;
                 CREATE TABLE moz_places(id INTEGER PRIMARY KEY, url TEXT, title TEXT,
                   visit_count INT, hidden INT, last_visit_date INT);
                 CREATE TABLE moz_bookmarks(id INTEGER PRIMARY KEY, type INT, fk INT, title TEXT,
                   dateAdded INT);
                 INSERT INTO moz_places VALUES
                   (1, 'https://rust.example/book', 'The Book', 3, 0, 5000000),
                   (2, 'https://rust.example/news', 'Rust news', 1, 0, 9000000),
                   (3, 'place:sort=8', 'Most visited', 1, 0, 9000000);
                 INSERT INTO moz_bookmarks VALUES (1, 1, 1, 'Rust book', 1), (2, 1, 1, NULL, 1);",
            )
            .unwrap();
        std::fs::write(
            brave.join("Bookmarks"),
            r#"{"roots":{"bookmark_bar":{"type":"folder","children":[
                {"type":"url","name":"Crates for Rust","url":"https://crates.example/","date_added":"13350000000000000"},
                {"type":"url","name":"Rust bookmarklet","url":"javascript:alert(1)"}]}}}"#,
        )
        .unwrap();
        let history = Connection::open(brave.join("History")).unwrap();
        history
            .execute_batch(
                "CREATE TABLE urls(url TEXT, title TEXT, last_visit_time INT, hidden INT);
                 INSERT INTO urls VALUES ('https://docs.example/rust', 'Docs', 13360000000000000, 0);",
            )
            .unwrap();

        let provider = Bookmarks::new(BrowserEnv {
            home: root.join("home"),
            config: root.join("config"),
            runtime: runtime.clone(),
        });
        assert!(
            provider.query("rust", true).is_empty(),
            "nothing read unasked"
        );
        provider.refresh();
        // Both bookmarks before any history, whatever the dates; once per URL.
        assert_eq!(
            titles(&provider.query("rust", true)),
            ["Crates for Rust", "Rust book", "Rust news", "Docs"]
        );
        assert_eq!(titles(&provider.query("rust BOOK", true)), ["Rust book"]);
        assert!(provider.query("rust", false).is_empty());
        assert_eq!(
            std::fs::read_dir(&runtime).unwrap().count(),
            0,
            "copies removed"
        );

        // An immediate refresh within cooldown skips re-copying; forced refresh picks up changes.
        places
            .execute(
                "INSERT INTO moz_places VALUES (4, 'https://new.example/', 'Rust new', 1, 0, 99000000)",
                [],
            )
            .unwrap();
        provider.refresh();
        assert_eq!(provider.query("rust new", true).len(), 1);
        provider.refresh_now();
        assert_eq!(provider.query("rust new", true).len(), 2);
        assert!(BrowserEnv::default().home.as_os_str().is_empty());
        assert!(sources(&BrowserEnv::default()).is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }
}
