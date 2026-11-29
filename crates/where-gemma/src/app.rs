//! The shared core and the commands sent to the running app.

use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};

use crate::clipboard::{self, ClipHit, ClipboardStore};
use crate::config::power::Mode;
use crate::config::{self, data_dir, schedule};
use crate::history;
use crate::index::control::Control;
use crate::index::dates;
use crate::index::embed::{self, Embedder};
use crate::index::extract;
use crate::index::filter::{self, Filter};
use crate::index::store::{Hit, Quick, Scope, Store};

const RESULTS: usize = 40;
/// A grid of thumbnails holds many more than a list does.
const GRID_RESULTS: usize = 200;

/// Window app id, `.desktop` file and icon name, and the portal's app id.
pub const APP_ID: &str = "io.github.Isaac_Duarte.WhereGemma";

/// A request to the running instance, from the socket, the tray or the global shortcut.
#[derive(Debug, PartialEq)]
pub enum Cmd {
    Toggle,
    /// Open the launcher if it isn't open.
    Show,
    Find(String),
    Similar(PathBuf),
    /// Toggle the tray menu at the tray host's click position.
    Menu(i32, i32),
    // Nothing sends it yet: the tray menu quits by itself.
    #[expect(dead_code)]
    Quit,
}

impl Cmd {
    /// The socket wire form: `toggle`, `find <query>`, `similar <path>`.
    pub(crate) fn parse(msg: &str) -> Option<Self> {
        match msg.split_once(' ') {
            None if msg == "toggle" => Some(Self::Toggle),
            Some(("find", q)) => Some(Self::Find(q.to_string())),
            Some(("similar", p)) => Some(Self::Similar(PathBuf::from(p))),
            _ => None,
        }
    }

    pub(crate) fn to_msg(&self) -> String {
        match self {
            Self::Find(q) => format!("find {q}"),
            Self::Similar(p) => format!("similar {}", p.display()),
            _ => "toggle".into(),
        }
    }
}

pub struct Core {
    pub store: Arc<Store>,
    pub clipboard: Arc<ClipboardStore>,
    pub embedder: Embedder,
    pub control: Arc<Control>,
    pub plugins: Arc<crate::plugins::Registry>,
    /// There was no model file at start: nothing is embedded until a restart finds one.
    pub model_missing: bool,
}

/// The model the configuration asks for.
pub fn model_path() -> PathBuf {
    config::get().model(&data_dir())
}

/// What to say when there is no model file.
pub(crate) fn no_model() -> String {
    format!(
        "no model at {} (set `model` in {}, WHERE_GEMMA_MODEL, or link an EmbeddingGemma 2 GGUF there)",
        model_path().display(),
        config::path().display()
    )
}

/// Starts the app over in this process, to load a model just chosen. Returns only on failure.
pub fn restart() -> std::io::Error {
    match std::env::current_exe() {
        Ok(exe) => std::process::Command::new(exe).arg("daemon").exec(),
        Err(e) => e,
    }
}

impl Core {
    /// For the command line, which can do nothing without the model.
    pub(crate) fn open(db: &Path) -> Result<Self> {
        let core = Self::open_any(db)?;
        anyhow::ensure!(!core.model_missing, no_model());
        Ok(core)
    }

    /// For the app, which can still search names without the model.
    pub(crate) fn open_any(db: &Path) -> Result<Self> {
        let fallback = data_dir();
        let base = db.parent().unwrap_or(&fallback);
        std::fs::create_dir_all(base)?;
        let model = model_path();
        // Before the model: a database from a newer version is refused at once.
        let mut store = Store::open(db)?;
        let mut clipboard =
            ClipboardStore::open(&base.join("clipboard.db"), &base.join("clipboard"))?;
        let model_missing = !model.exists();
        let embedder = Embedder::spawn(model);
        store.model = embedder.identity().cloned();
        clipboard.model = embedder.identity().cloned();
        Ok(Self {
            store: Arc::new(store),
            clipboard: Arc::new(clipboard),
            model_missing,
            embedder,
            control: Arc::default(),
            plugins: Arc::new(crate::plugins::Registry::new()),
        })
    }

    /// For a process that indexes: drops the vectors another model made, and records this one.
    /// Does nothing while the model can't be read.
    pub(crate) fn adopt_model(&self) -> Result<()> {
        self.store.adopt_model()?;
        self.clipboard.adopt_model()
    }

    /// One line for the tray and the launcher: the indexing mode, then progress and time left.
    pub fn status_line(&self) -> String {
        if self.model_missing {
            return "Model file missing".into();
        }
        let s = self.control.status();
        if s.failed && s.mode.runs() {
            return "Indexing failed, will retry".into();
        }
        if s.waiting && s.mode.runs() {
            return "Waiting for GPU memory".into();
        }
        let mode = match s.mode {
            Mode::Full => "Full".to_string(),
            Mode::Light if s.power.on_battery => "Light on battery".into(),
            Mode::Light => "Light (power saver)".into(),
            Mode::LowPaused => format!("Paused on battery ({:.0}%)", s.power.percent),
            Mode::Unplugged => format!("Paused until plugged in ({:.0}%)", s.power.percent),
            Mode::ScheduledOff => {
                let until = s.scheduled.map(|b| schedule::clock(b.until));
                format!("Off until {} (schedule)", until.unwrap_or_default())
            }
            Mode::UserPaused => "Paused".into(),
            Mode::Snoozed => {
                let until = s.snoozed.map(schedule::clock);
                format!("Snoozed until {}", until.unwrap_or_default())
            }
        };
        if s.done < s.total {
            let count = format!("{} / {}", thousands(s.done), thousands(s.total));
            let mut line = match s.mode {
                Mode::Full => format!("Indexing {count}"),
                _ => format!("{mode} · indexing {count}"),
            };
            if s.progress().is_some() {
                let left = s.eta.map_or_else(|| "estimating…".into(), time_left);
                line = format!("{line} · {left}");
            }
            line
        } else {
            format!("{mode} · {} passages", self.store.chunk_count())
        }
    }

    /// What the schedule is doing, where the status line doesn't say.
    pub fn schedule_note(&self) -> Option<String> {
        let s = self.control.status();
        let block = s.scheduled?;
        let until = schedule::clock(block.until);
        match block.effort {
            _ if block.overridden => Some(format!("Schedule overridden until {until}")),
            Some(effort) => Some(format!("Schedule: {} effort until {until}", effort.name())),
            None if s.mode != Mode::ScheduledOff => Some(format!("Schedule: off until {until}")),
            None => None,
        }
    }

    /// Name and keyword matches, without the model.
    pub fn quick(&self, query: &str) -> Result<Quick> {
        let (scope, filter, q) = parse_query(query);
        self.store.with_read_conn(|conn| {
            if q.is_empty() && !filter.is_empty() {
                return Ok(Quick {
                    names: Vec::new(),
                    words: self.store.filtered(conn, scope, &filter, results(scope))?,
                });
            }
            let q: String = q.chars().take(2000).collect();
            self.store.quick(conn, &q, scope, &filter, results(scope))
        })
    }

    /// Name matches alone, without FTS5 or the model.
    pub fn quick_names(&self, query: &str) -> Result<Vec<Hit>> {
        let (scope, filter, q) = parse_query(query);
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let q: String = q.chars().take(2000).collect();
        self.store.with_read_conn(|conn| {
            self.store
                .quick_names(conn, &q, scope, &filter, results(scope))
        })
    }

    pub fn search(&self, query: &str) -> Result<Vec<Hit>> {
        let (scope, filter, q) = parse_query(query);
        if scope == Scope::Recent {
            return self.recent(&q, &filter);
        }
        if q.is_empty() {
            if filter.is_empty() {
                return Ok(Vec::new());
            }
            return self
                .store
                .with_read_conn(|conn| self.store.filtered(conn, scope, &filter, results(scope)));
        }
        let q: String = q.chars().take(2000).collect();
        let prompt = embed::query_prompt(&q, scope == Scope::Code);
        let v = if self.store.is_loaded() {
            self.embedder.embed(vec![prompt])?.remove(0)
        } else {
            let (vecs, mem_res) = std::thread::scope(|s| {
                let load = s.spawn(|| {
                    self.store
                        .with_read_conn(|conn| self.store.ensure_mem(conn))
                });
                let vecs = self.embedder.embed(vec![prompt]);
                let mem_res = load
                    .join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("index load failed")));
                (vecs, mem_res)
            });
            let v = vecs?.remove(0);
            mem_res?;
            v
        };
        self.store.with_read_conn(|conn| {
            self.store
                .search(conn, &v, &q, scope, &filter, None, results(scope))
        })
    }

    /// `recent:`: newest first by opening or change, never by meaning.
    fn recent(&self, words: &str, filter: &Filter) -> Result<Vec<Hit>> {
        let opened = history::load().opened;
        self.store
            .with_read_conn(|conn| self.store.recent(conn, words, filter, &opened, RESULTS))
    }

    /// Search by example: the file's first piece, embedded as a document.
    pub fn search_like(&self, path: &Path) -> Result<Vec<Hit>> {
        anyhow::ensure!(
            extract::indexable(path),
            "can't read {} yet",
            path.display()
        );
        let piece = extract::pieces(path)?
            .into_iter()
            .next()
            .context("nothing to read in that file")?;
        let title = path.file_name().unwrap_or_default().to_string_lossy();
        let input = match piece.media {
            Some(part) => vec![part],
            None => vec![embed::Part::Text(embed::document_prompt(
                &title,
                &piece.text,
            ))],
        };
        let v = self.embedder.embed_parts(vec![input])?.remove(0);
        // Search the index the example itself would be in.
        let scope = match extract::in_code_index(path) {
            true => Scope::Code,
            false => Scope::Files,
        };
        self.store.with_read_conn(|conn| {
            self.store
                .search(conn, &v, "", scope, &Filter::default(), Some(path), RESULTS)
        })
    }

    /// Search by example from raw clipboard image bytes.
    pub fn search_like_image(&self, bytes: &[u8], scope: Scope) -> Result<Vec<Hit>> {
        anyhow::ensure!(
            embed::supports(embed::Modality::Image),
            "image search needs an mmproj file beside the model"
        );
        let v = self
            .embedder
            .embed_parts(vec![vec![embed::Part::ImageBytes(bytes.to_vec())]])?
            .remove(0);
        self.store.with_read_conn(|conn| {
            self.store.search(
                conn,
                &v,
                "",
                scope,
                &Filter::default(),
                None,
                results(scope),
            )
        })
    }

    /// Keyword and filter matches in clipboard history, without the model.
    pub fn quick_clipboard(&self, query: &str) -> Result<Vec<ClipHit>> {
        let (_, filter, q) = parse_query(query);
        let conn = self.clipboard.conn()?;
        if q.is_empty() {
            return self.clipboard.recent(&conn, &filter, RESULTS);
        }
        let q: String = q.chars().take(2000).collect();
        self.clipboard.quick(&conn, &q, &filter, RESULTS)
    }

    /// Semantic + keyword search over clipboard history, embedding any pending items first.
    pub fn search_clipboard(&self, query: &str) -> Result<Vec<ClipHit>> {
        let (_, filter, q) = parse_query(query);
        let conn = self.clipboard.conn()?;
        if q.is_empty() {
            return self.clipboard.recent(&conn, &filter, RESULTS);
        }
        let q: String = q.chars().take(2000).collect();
        if let Err(e) = clipboard::embed_pending(
            &self.clipboard,
            &self.embedder,
            embed::supports(embed::Modality::Image),
            20,
        ) {
            if e.is::<embed::Unavailable>() {
                return Err(e);
            }
            eprintln!("where-gemma: clipboard catch-up skipped: {e:#}");
        }
        let v = self
            .embedder
            .embed(vec![embed::query_prompt(&q, false)])?
            .remove(0);
        self.clipboard.search(&conn, &v, &q, &filter, RESULTS)
    }
}

/// `33796` as `33,796`.
pub fn thousands(n: usize) -> String {
    let mut s = n.to_string();
    for i in (1..=s.len().saturating_sub(3)).rev().step_by(3) {
        s.insert(i, ',');
    }
    s
}

/// Rounded coarsely, so the estimate holds still and doesn't promise more than it knows.
pub fn time_left(left: Duration) -> String {
    let min = left.as_secs_f64() / 60.;
    if min < 1. {
        "less than a minute left".into()
    } else if min < 10. {
        format!("about {min:.0} min left")
    } else if min < 57.5 {
        format!("about {:.0} min left", (min / 5.).round() * 5.)
    } else {
        format!("about {:.0} h left", (min / 60.).round().max(1.))
    }
}

/// The scope and inline filters a query names, and its remaining search words. In a file
/// search a plain date phrase leaves the words too, and only ranks (`Filter::prefer`).
pub(crate) fn parse_query(query: &str) -> (Scope, Filter, String) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    parse_query_at(query, now)
}

fn parse_query_at(query: &str, now: i64) -> (Scope, Filter, String) {
    let (scope, rest) = Scope::split(query).unwrap_or((Scope::Files, query));
    let (mut filter, mut words) = filter::parse(rest, now);
    // Not `code:`, where the words describe what the code does ("delete logs from last week").
    if matches!(
        scope,
        Scope::Files | Scope::Images | Scope::Audio | Scope::Video
    ) && let Some((days, rest)) = dates::phrase(&words, now)
    {
        // Only the date, or with words any such file fits ("my photos"): the date is the point.
        let date_only = rest.split_whitespace().count() == words.split_whitespace().count();
        filter.date_first = date_only || rest.split_whitespace().all(any_file);
        (filter.prefer, words) = (Some(days), rest);
    }
    (scope, filter, words)
}

/// A word that names no file in particular, only a kind ("photos", "videos").
fn any_file(word: &str) -> bool {
    const ANY: &[&str] = &[
        "photo",
        "photos",
        "picture",
        "pictures",
        "pic",
        "pics",
        "image",
        "images",
        "video",
        "videos",
        "clip",
        "clips",
        "screenshot",
        "screenshots",
        "recording",
        "recordings",
        "file",
        "files",
        "document",
        "documents",
        "doc",
        "docs",
        "my",
        "the",
        "all",
        "any",
        "some",
    ];
    ANY.contains(&word.to_lowercase().as_str())
}

fn results(scope: Scope) -> usize {
    match scope.is_grid() {
        true => GRID_RESULTS,
        false => RESULTS,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_messages_round_trip() {
        for cmd in [
            Cmd::Toggle,
            Cmd::Find("tax forms 2025".into()),
            Cmd::Similar("/home/u/My Notes/a b.pdf".into()),
        ] {
            assert_eq!(Cmd::parse(&cmd.to_msg()), Some(cmd));
        }
        assert_eq!(Cmd::parse("bogus"), None);
        assert_eq!(Cmd::parse("quit"), None, "the socket can't quit the app");
    }

    #[test]
    fn date_words_rank_file_searches_only() {
        let now = 1_796_000_000;
        let parsed = |q: &str| {
            let (_, filter, words) = parse_query_at(q, now);
            (words, filter.prefer.is_some(), filter.after.is_some())
        };
        let is = |words: &str, prefer, after| (words.to_string(), prefer, after);
        for scope in ["", ":images ", ":i ", ":audio ", ":v "] {
            let query = format!("{scope}invoice from last spring");
            assert_eq!(parsed(&query), is("invoice", true, false), "{scope}");
        }
        for scope in [":code ", ":cb ", ":recent ", ":p "] {
            let query = format!("{scope}invoice from last spring");
            let kept = is("invoice from last spring", false, false);
            assert_eq!(parsed(&query), kept, "{scope}");
        }
        // Beside the strict filters, which stay filters.
        assert_eq!(
            parsed("invoice from last spring last:7d"),
            is("invoice", true, true)
        );
        assert_eq!(
            parsed("spring boot tutorial"),
            is("spring boot tutorial", false, false)
        );
        let first = |q: &str| parse_query_at(q, now).1.date_first;
        for q in [
            ":images my photos from last summer",
            "from last summer",
            "videos from 2024",
        ] {
            assert!(first(q), "{q}");
        }
        for q in ["invoice from last spring", "beach photos from last summer"] {
            assert!(!first(q), "{q}");
        }
    }

    #[test]
    fn counts_and_time_left_read_well() {
        let counts = [0, 999, 1000, 33_796, 1_234_567].map(thousands);
        assert_eq!(counts, ["0", "999", "1,000", "33,796", "1,234,567"]);
        let left =
            [20, 200, 25 * 60 + 40, 58 * 60, 7000].map(|s| time_left(Duration::from_secs(s)));
        assert_eq!(
            left,
            [
                "less than a minute left",
                "about 3 min left",
                "about 25 min left",
                "about 1 h left",
                "about 2 h left",
            ]
        );
    }
}
