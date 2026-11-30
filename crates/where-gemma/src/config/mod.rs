//! `~/.config/where-gemma/config.toml`: the folders to index, extra exclusions, the model path,
//! the indexing effort, the battery settings, the schedule. Read at startup and when the settings window saves;
//! hand edits apply on the next start.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, RwLock};
use std::time::Duration;

use anyhow::Context as _;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::{Deserialize, Deserializer};

pub mod power;
mod rules;
pub mod schedule;
pub mod triggers;
mod writer;

use power::Limits;
pub use rules::{BUILTIN_SKIPS, Folder, Kind, Kinds, Repos, Verdict, Why, explain};
use schedule::Block;
pub use writer::{Field, Settings, check, read, save_key, write};

const HEADER: &str = "\
# where-gemma settings, also in the tray menu's Settings window. Hand edits apply on restart:
# systemctl --user restart where-gemma
# folders: indexed recursively (code too; search it with the code: prefix). An entry is a path,
#          or a table with rules: { path = \"~/code\", repos = \"skip\" } leaves out git repositories;
#          kinds = [\"documents\", \"code\", \"images\", \"audio\", \"video\", \"mail\"] reads only those;
#          depth = 2 goes two levels down at most; exclude = [\"Spam/\"] is rooted at the folder.
# exclude: gitignore-style patterns on top of the built-in skips: names (node_modules),
#          globs (*.iso) or absolute paths (/home/me/Downloads/old).
# unskip:  built-in skips to walk after all: node_modules, target, __pycache__, venv, build,
#          dist, vendor. Hidden folders, .git and keys are never read.
# model:   EmbeddingGemma 2 GGUF (default ~/.local/share/where-gemma/embeddinggemma-2-BF16.gguf);
#          the WHERE_GEMMA_MODEL environment variable overrides it.
# effort:  how hard indexing works the machine: \"low\", \"medium\" (default) or \"high\". Lower
#          rests longer between batches. Searches are never slowed. Also in the tray menu.
# battery_full_above, battery_pause_below: percent (default 80 and 20). On battery, indexing is
#          light below the first and stops below the second.
# plugged_in_only: true indexes nothing while on battery (default false). Searching still works.
# clipboard_history: watch Wayland clipboard for semantic search with `cb:` (default true).
# theme:   \"dark\" (default), \"light\" or \"system\" (follows the desktop's colour scheme).
#          Also in Settings.
# search_engine: default web search engine for `:s` / `:search` and unscoped fallback
#          (default \"google\"; e.g. \"ddg\", \"github\", a custom engine name/prefix, or \"off\").
# triggers: replace a launcher command's built-in triggers; the first one is the one shown.
#          Commands: code, images, audio, video, programs, clipboard, recent, settings, pause,
#          resume, snooze, mode, theme, quit. Each starts with `:`, has no spaces and is unique
#          (search engine and plugin prefixes too). Also in Settings:
#          triggers = { code = [\":code\", \":src\"], clipboard = [\":cb\", \":k\"] }
# [[search_engines]]: custom or overridden web search shortcuts (put below top-level settings):
#
# [[search_engines]]
# name = \"Kagi\"
# prefix = \":k\"             # or prefixes = [\":k\", \":kagi\"]
# url = \"https://kagi.com/search?q={}\"
# [[schedule]]: daily blocks, local time, that set the effort or switch indexing off; outside
#          them `effort` applies. They may cross midnight, and the first match wins. Put them at
#          the end of the file, below every setting:
#
# [[schedule]]
# from = \"22:00\"
# to = \"08:00\"
# effort = \"high\"   # \"off\", \"low\", \"medium\" or \"high\"
";

/// The keys an array table (`[[schedule]]` / `[[search_engines]]`) above them would take in.
const TOP_KEYS: [&str; 11] = [
    "folders",
    "exclude",
    "unskip",
    "model",
    "battery_full_above",
    "battery_pause_below",
    "plugged_in_only",
    "clipboard_history",
    "theme",
    "search_engine",
    "triggers",
];

/// The longest single rest, however long the batch took.
const MAX_REST: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Effort {
    Low,
    #[default]
    Medium,
    High,
}

impl Effort {
    pub const ALL: [Self; 3] = [Self::Low, Self::Medium, Self::High];

    /// As written in the config file.
    pub fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    /// Wall time per unit of model time: 1 is flat out.
    pub fn slowdown(self) -> u32 {
        match self {
            Self::Low => 4,
            Self::Medium => 2,
            Self::High => 1,
        }
    }

    /// How long to rest after a batch that took `busy`.
    pub fn rest(self, busy: Duration) -> Duration {
        (busy * (self.slowdown() - 1)).min(MAX_REST)
    }

    /// Text pieces per model call; shorter calls leave the desktop more gaps.
    pub fn batch(self) -> usize {
        match self {
            Self::Low => 16,
            _ => crate::index::embed::MAX_BATCH,
        }
    }
}

/// One `[[schedule]]` block as the settings window shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    /// Which `[[schedule]]` table of the file; `None` for one not saved yet.
    pub at: Option<usize>,
    pub from: String,
    pub to: String,
    /// `None` is off.
    pub effort: Option<Effort>,
}

impl Row {
    /// An error if the times don't make a block.
    pub fn block(&self) -> anyhow::Result<Block> {
        let minutes = |time: &str| {
            schedule::minutes(time)
                .with_context(|| format!("{time:?} isn't a time like {}", schedule::show(22 * 60)))
        };
        let (from, to) = (minutes(&self.from)?, minutes(&self.to)?);
        anyhow::ensure!(
            from != to,
            "a block from {0} to {0} is empty",
            schedule::show(from)
        );
        Ok(Block {
            from,
            to,
            effort: self.effort,
        })
    }

    /// The `effort` the file writes.
    fn level(&self) -> &'static str {
        self.effort.map_or("off", Effort::name)
    }

    fn read(at: usize, block: &toml::Value) -> anyhow::Result<Self> {
        // TOML 1.1 reads an unquoted 22:00 as a time, not a string.
        let field = |key| {
            let v = block.get(key).with_context(|| format!("no `{key}`"))?;
            anyhow::Ok(v.as_str().map_or_else(|| v.to_string(), |s| s.to_string()))
        };
        let level = field("effort")?;
        let named = |e: &Effort| level.eq_ignore_ascii_case(e.name());
        let effort = Effort::ALL.into_iter().find(named);
        anyhow::ensure!(
            effort.is_some() || level.eq_ignore_ascii_case("off"),
            "effort = {level:?} isn't \"off\", \"low\", \"medium\" or \"high\""
        );
        let mut row = Self {
            at: Some(at),
            from: field("from")?,
            to: field("to")?,
            effort,
        };
        let block = row.block()?;
        (row.from, row.to) = (schedule::hhmm(block.from), schedule::hhmm(block.to));
        Ok(row)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeChoice {
    #[default]
    Dark,
    Light,
    /// The desktop's light or dark.
    System,
}

impl ThemeChoice {
    pub const ALL: [Self; 3] = [Self::Dark, Self::Light, Self::System];

    /// As written in the config file.
    pub fn name(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::System => "system",
        }
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(deserialize_with = "folders")]
    pub folders: Vec<Folder>,
    pub exclude: Vec<String>,
    /// `BUILTIN_SKIPS` walked after all.
    pub unskip: Vec<String>,
    pub model: Option<String>,
    /// Any value, so a misspelled one can't fail the whole file and put the default folders in
    /// place of the user's.
    effort: Option<toml::Value>,
    battery_full_above: Option<toml::Value>,
    battery_pause_below: Option<toml::Value>,
    plugged_in_only: Option<toml::Value>,
    clipboard_history: Option<toml::Value>,
    schedule: Option<toml::Value>,
    theme: Option<toml::Value>,
    search_engine: Option<toml::Value>,
    search_engines: Option<toml::Value>,
    triggers: Option<toml::Value>,
    /// The `triggers` that keep the rules.
    #[serde(skip)]
    overrides: triggers::Triggers,
    #[serde(skip)]
    home: PathBuf,
    #[serde(skip)]
    matcher: Option<Gitignore>,
    /// Each folder expanded, and its `exclude` patterns rooted there.
    #[serde(skip)]
    rules: Vec<(PathBuf, Option<Gitignore>)>,
}

/// `folders`, skipping (and reporting) entries that make no sense rather than failing the file.
fn folders<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Folder>, D::Error> {
    let entries = Vec::<toml::Value>::deserialize(d)?;
    Ok(entries.iter().filter_map(Folder::read).collect())
}

static CONFIG: LazyLock<RwLock<Arc<Config>>> = LazyLock::new(|| RwLock::new(Arc::new(initial())));

#[cfg(not(test))]
fn initial() -> Config {
    load(&config_dir(), &home())
}

/// Tests index their temp dirs, and never read or write the real file.
#[cfg(test)]
fn initial() -> Config {
    let folder = Folder::new(std::env::temp_dir().display().to_string());
    finish(
        Config {
            folders: vec![folder],
            ..Default::default()
        },
        &home(),
    )
}

pub fn get() -> Arc<Config> {
    CONFIG.read().unwrap().clone()
}

/// Reads the file again, after the settings window saved it.
pub fn reload() {
    let new = Arc::new(load(&config_dir(), &home()));
    *CONFIG.write().unwrap() = new;
}

pub fn path() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share")
        })
        .join("where-gemma")
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"))
        .join("where-gemma")
}

impl Config {
    /// The folders that exist, with `~/` expanded.
    pub fn roots(&self) -> Vec<PathBuf> {
        let mut folders = self.listed();
        folders.retain(|p| p.is_dir());
        folders
    }

    /// Every folder listed, there or not, with `~/` expanded.
    pub fn listed(&self) -> Vec<PathBuf> {
        self.folders.iter().map(|f| self.expand(&f.path)).collect()
    }

    /// The config a draft would make, without touching the disk, so unapplied edits can be
    /// previewed.
    pub fn from_settings(s: &Settings) -> Config {
        let draft = Config {
            folders: s.folders.clone(),
            exclude: s.exclude.clone(),
            unskip: s.unskip.clone(),
            ..Default::default()
        };
        finish(draft, &home())
    }

    /// The battery settings; the defaults for values that make no sense together or alone.
    pub fn limits(&self) -> Limits {
        let percent = |v: &Option<toml::Value>, default: f64| match v {
            None => default,
            Some(v) => v
                .as_integer()
                .filter(|n| (0..=100).contains(n))
                .map_or_else(
                    || {
                        eprintln!("where-gemma: battery limit {v} isn't 0 to 100; using {default}");
                        default
                    },
                    |n| n as f64,
                ),
        };
        let plugged_in_only = self.plugged_in_only.as_ref().is_some_and(|v| {
            v.as_bool().unwrap_or_else(|| {
                eprintln!("where-gemma: plugged_in_only = {v} isn't true or false; using false");
                false
            })
        });
        let d = Limits {
            plugged_in_only,
            ..Limits::default()
        };
        let limits = Limits {
            full_above: percent(&self.battery_full_above, d.full_above),
            pause_below: percent(&self.battery_pause_below, d.pause_below),
            plugged_in_only,
        };
        if limits.pause_below < limits.full_above {
            limits
        } else {
            eprintln!(
                "where-gemma: battery_pause_below isn't under battery_full_above; using {} and {}",
                d.pause_below, d.full_above
            );
            d
        }
    }

    /// The schedule blocks that make sense, first match first.
    pub fn schedule(&self) -> Vec<Block> {
        self.rows().iter().filter_map(|r| r.block().ok()).collect()
    }

    /// The `[[schedule]]` blocks; one that makes no sense is reported and skipped.
    fn rows(&self) -> Vec<Row> {
        let Some(v) = &self.schedule else {
            return Vec::new();
        };
        let Some(blocks) = v.as_array() else {
            eprintln!("where-gemma: schedule isn't a list of [[schedule]] blocks; ignoring it");
            return Vec::new();
        };
        let read = |(i, block)| {
            Row::read(i, block)
                .map_err(|e| eprintln!("where-gemma: skipping schedule block {}: {e:#}", i + 1))
                .ok()
        };
        blocks.iter().enumerate().filter_map(read).collect()
    }

    /// `WHERE_GEMMA_MODEL`, else `model`, else the GGUF in the data dir.
    pub fn model(&self, data: &Path) -> PathBuf {
        std::env::var_os("WHERE_GEMMA_MODEL")
            .map(PathBuf::from)
            .unwrap_or_else(|| self.file_model(data))
    }

    /// The model the file asks for: `model`, else the GGUF in the data dir.
    fn file_model(&self, data: &Path) -> PathBuf {
        self.model
            .as_deref()
            .map(|m| self.expand(m))
            .unwrap_or_else(|| data.join("embeddinggemma-2-BF16.gguf"))
    }

    pub fn effort(&self) -> Effort {
        let Some(v) = &self.effort else {
            return Effort::default();
        };
        let named = |e: &Effort| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case(e.name()));
        Effort::ALL.into_iter().find(named).unwrap_or_else(|| {
            eprintln!(
                "where-gemma: effort = {v} isn't \"low\", \"medium\" or \"high\"; using medium"
            );
            Effort::default()
        })
    }

    pub fn clipboard_history(&self) -> bool {
        let Some(v) = &self.clipboard_history else {
            return true;
        };
        v.as_bool().unwrap_or_else(|| {
            eprintln!("where-gemma: clipboard_history = {v} isn't true or false; using true");
            true
        })
    }

    pub fn theme(&self) -> ThemeChoice {
        let Some(v) = &self.theme else {
            return ThemeChoice::default();
        };
        let named = |t: &ThemeChoice| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case(t.name()));
        ThemeChoice::ALL.into_iter().find(named).unwrap_or_else(|| {
            eprintln!(
                "where-gemma: theme = {v} isn't \"dark\", \"light\" or \"system\"; using dark"
            );
            ThemeChoice::default()
        })
    }

    pub fn web_search(&self) -> where_gemma_builtins::WebSearchEnv {
        let default_engine = self.search_engine.as_ref().and_then(|v| {
            v.as_str().map(str::to_string).or_else(|| {
                eprintln!("where-gemma: search_engine = {v} isn't a string; using default");
                None
            })
        });
        let engines = match &self.search_engines {
            None => Vec::new(),
            Some(v) => match v.as_array() {
                Some(items) => items
                    .iter()
                    .enumerate()
                    .filter_map(|(i, item)| {
                        read_search_engine(item)
                            .map_err(|e| {
                                eprintln!(
                                    "where-gemma: skipping search_engines entry {}: {e:#}",
                                    i + 1
                                )
                            })
                            .ok()
                    })
                    .collect(),
                None => {
                    eprintln!(
                        "where-gemma: search_engines isn't a list of [[search_engines]] blocks; ignoring it"
                    );
                    Vec::new()
                }
            },
        };
        where_gemma_builtins::WebSearchEnv {
            default_engine,
            engines,
        }
    }

    /// What launcher command `name` is typed as, the shown one first.
    pub fn triggers(&self, name: &str) -> Vec<String> {
        self.overrides
            .get(name)
            .cloned()
            .unwrap_or_else(|| triggers::defaults(name))
    }

    /// The `triggers` that keep the rules, reporting the rest.
    fn read_triggers(&self) -> triggers::Triggers {
        if self.triggers.is_none() {
            return triggers::Triggers::new();
        }
        let taken = triggers::plugin_prefixes(self.web_search());
        triggers::read(self.triggers.as_ref(), &taken)
    }

    /// True if `path` (absolute) or one of its parents matches an `exclude` pattern.
    pub fn excluded(&self, path: &Path, is_dir: bool) -> bool {
        self.matcher
            .as_ref()
            .is_some_and(|m| m.matched_path_or_any_parents(path, is_dir).is_ignore())
    }

    fn expand(&self, p: &str) -> PathBuf {
        p.strip_prefix("~/")
            .map_or_else(|| PathBuf::from(p), |rest| self.home.join(rest))
    }
}

/// Reads `dir/config.toml`, creating it on first run from the old `folders` file or the XDG
/// user dirs. A broken file is reported and left alone; the defaults apply until it's fixed.
fn load(dir: &Path, home: &Path) -> Config {
    let file = dir.join("config.toml");
    let cfg = match std::fs::read_to_string(&file) {
        Ok(text) => from_text(&text).unwrap_or_else(|e| {
            // A typo in a block (`effort = off`) mustn't cost the folders above it.
            let above = text
                .split_once("\n[[schedule]]")
                .and_then(|(above, _)| from_text(above).ok())
                .filter(|c| !c.folders.is_empty());
            let instead = match above {
                Some(_) => "ignoring the schedule",
                None => "using defaults",
            };
            eprintln!("where-gemma: {}: {e}; {instead}", file.display());
            above.unwrap_or_else(|| Config {
                folders: default_folders(home).into_iter().map(Folder::new).collect(),
                ..Default::default()
            })
        }),
        Err(_) => {
            let folders = std::fs::read_to_string(dir.join("folders"))
                .map(|old| {
                    old.lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty() && !l.starts_with('#'))
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_else(|_| default_folders(home));
            let cfg = Config {
                folders: folders.into_iter().map(Folder::new).collect(),
                ..Default::default()
            };
            if let Err(e) = save(&cfg, &file) {
                eprintln!("where-gemma: can't write {}: {e:#}", file.display());
            }
            cfg
        }
    };
    finish(cfg, home)
}

/// `cfg` with `~/` meaning `home` and its patterns compiled.
fn finish(mut cfg: Config, home: &Path) -> Config {
    cfg.home = home.to_path_buf();
    cfg.overrides = cfg.read_triggers();
    let matcher = |root: &Path, patterns: &[String]| {
        let mut b = GitignoreBuilder::new(root);
        for pat in patterns {
            if let Err(e) = b.add_line(None, pat) {
                eprintln!("where-gemma: bad exclude pattern {pat:?}: {e}");
            }
        }
        b.build().ok()
    };
    // Rooted at `/` so a leading-slash pattern is an absolute path and a bare name matches anywhere.
    cfg.matcher = matcher(Path::new("/"), &cfg.exclude);
    cfg.rules = (cfg.listed().into_iter().zip(&cfg.folders))
        .map(|(root, f)| {
            let m = matcher(&root, &f.exclude);
            (root, m)
        })
        .collect();
    cfg
}

/// `text` as the config it makes, for tests elsewhere.
#[cfg(test)]
pub fn parsed(text: &str) -> Config {
    finish(from_text(text).unwrap(), &home())
}

/// `text` as a `Config`. An array table (`[[schedule]]` / `[[search_engines]]`) takes in keys
/// under it, so settings below one pasted above them are lifted back out rather than lost.
fn from_text(text: &str) -> Result<Config, toml::de::Error> {
    let mut table: toml::Table = toml::from_str(text)?;
    let mut stray = Vec::new();
    for section in ["schedule", "search_engines"] {
        let blocks = table.get_mut(section).and_then(|s| s.as_array_mut());
        for block in blocks.into_iter().flatten() {
            if let Some(block) = block.as_table_mut() {
                stray.extend(
                    TOP_KEYS
                        .iter()
                        .filter_map(|&k| block.remove_entry(k).map(|(k, v)| (section, k, v))),
                );
            }
        }
    }
    for (section, key, value) in stray {
        eprintln!("where-gemma: `{key}` is inside a [[{section}]] block; move the block below it");
        table.entry(key).or_insert(value);
    }
    table.try_into()
}

fn read_search_engine(
    block: &toml::Value,
) -> anyhow::Result<where_gemma_builtins::SearchEngineConfig> {
    let str_field = |key| -> anyhow::Result<String> {
        block
            .get(key)
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .with_context(|| format!("missing `{key}`"))
    };
    let name = str_field("name")?;
    let url = str_field("url")?;
    anyhow::ensure!(
        url.starts_with("https://") || url.starts_with("http://"),
        "url must start with http:// or https://"
    );
    anyhow::ensure!(url.contains("{}"), "url must contain `{{}}` for the query");
    let mut prefixes = Vec::new();
    if let Some(p) = block.get("prefix").and_then(toml::Value::as_str)
        && !p.trim().is_empty()
    {
        prefixes.push(p.trim().to_string());
    }
    if let Some(arr) = block.get("prefixes").and_then(toml::Value::as_array) {
        for item in arr {
            if let Some(p) = item.as_str()
                && !p.trim().is_empty()
            {
                prefixes.push(p.trim().to_string());
            }
        }
    }
    anyhow::ensure!(!prefixes.is_empty(), "missing `prefix` or `prefixes`");
    let id = block
        .get("id")
        .and_then(toml::Value::as_str)
        .unwrap_or_default()
        .to_string();
    Ok(where_gemma_builtins::SearchEngineConfig {
        id,
        name,
        prefixes,
        url,
    })
}

/// Written whole to a temp file, then renamed over the old one.
fn save(cfg: &Config, file: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(file.parent().unwrap_or(Path::new(".")))?;
    let tmp = file.with_extension("toml.tmp");
    let mut doc = toml_edit::DocumentMut::new();
    doc["folders"] = toml_edit::value(
        cfg.folders
            .iter()
            .map(Folder::value)
            .collect::<toml_edit::Array>(),
    );
    doc["exclude"] = toml_edit::value(cfg.exclude.iter().collect::<toml_edit::Array>());
    std::fs::write(&tmp, format!("{HEADER}\n{doc}"))?;
    std::fs::rename(tmp, file)?;
    Ok(())
}

/// `path` as the file writes it: under the home directory, `~/…`.
pub fn tilde(path: &Path) -> String {
    match path.strip_prefix(home()) {
        Ok(rest) if !rest.as_os_str().is_empty() => format!("~/{}", rest.display()),
        _ => path.display().to_string(),
    }
}

/// `path` as the settings write it, with `~/` expanded.
pub fn untilde(path: &str) -> PathBuf {
    Config {
        home: home(),
        ..Default::default()
    }
    .expand(path)
}

/// The file a `model` setting asks for; empty is the default.
// Not `Config::model`: the environment variable would have its file looked at instead.
pub fn model_file(setting: &str) -> PathBuf {
    Config {
        model: (!setting.is_empty()).then(|| setting.to_string()),
        home: home(),
        ..Default::default()
    }
    .file_model(&data_dir())
}

/// The XDG user dirs (`~/`-relative), or the usual English names without `user-dirs.dirs`.
fn default_folders(home: &Path) -> Vec<String> {
    let keys = [
        "DOCUMENTS",
        "DOWNLOAD",
        "DESKTOP",
        "PICTURES",
        "MUSIC",
        "VIDEOS",
    ];
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or(home.join(".config"));
    let dirs = std::fs::read_to_string(config.join("user-dirs.dirs")).unwrap_or_default();
    let found: Vec<String> = keys
        .iter()
        .filter_map(|k| {
            let line = dirs
                .lines()
                .find(|l| l.starts_with(&format!("XDG_{k}_DIR=")))?;
            let v = line.split_once('=')?.1.trim_matches('"');
            let v = v
                .strip_prefix("$HOME/")
                .map_or(v.to_string(), |r| format!("~/{r}"));
            (v != "$HOME").then_some(v)
        })
        .collect();
    if !found.is_empty() {
        return found;
    }
    [
        "Documents",
        "Downloads",
        "Desktop",
        "Pictures",
        "Music",
        "Videos",
    ]
    .iter()
    .map(|d| format!("~/{d}"))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_the_folders_file_then_reads_config_toml() {
        let dir = std::env::temp_dir().join(format!("wg-config-{}", std::process::id()));
        let home = Path::new("/home/u");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("folders"), "# comment\n~/Notes\n\n/srv/docs\n").unwrap();

        let paths = |cfg: &Config| {
            cfg.folders
                .iter()
                .map(|f| f.path.clone())
                .collect::<Vec<_>>()
        };
        let cfg = load(&dir, home);
        assert_eq!(paths(&cfg), ["~/Notes", "/srv/docs"]);
        assert_eq!(cfg.expand("~/Notes"), Path::new("/home/u/Notes"));

        // The second start reads the written file, plus hand edits.
        let text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(text.starts_with("# where-gemma settings"));
        std::fs::write(
            dir.join("config.toml"),
            format!("{text}\nexclude = [\"node_modules\", \"*.iso\", \"/srv/docs/old\"]\nmodel = \"~/m.gguf\"\n")
                .replace("exclude = []\n", ""),
        )
        .unwrap();
        let cfg = load(&dir, home);
        assert_eq!(paths(&cfg), ["~/Notes", "/srv/docs"]);
        assert_eq!(cfg.model.as_deref(), Some("~/m.gguf"));
        assert!(cfg.excluded(Path::new("/home/u/Notes/app/node_modules/x.js"), false));
        assert!(cfg.excluded(Path::new("/home/u/Notes/disk.iso"), false));
        assert!(cfg.excluded(Path::new("/srv/docs/old/a.txt"), false));
        assert!(!cfg.excluded(Path::new("/srv/docs/new/a.txt"), false));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn theme_is_dark_unless_the_file_says_otherwise() {
        let theme = |text: &str| toml::from_str::<Config>(text).unwrap().theme();
        assert_eq!(theme(""), ThemeChoice::Dark);
        assert_eq!(theme("theme = \"Light\""), ThemeChoice::Light);
        assert_eq!(theme("theme = \"system\""), ThemeChoice::System);
        // A bad value doesn't fail the file.
        assert_eq!(theme("theme = \"drak\""), ThemeChoice::Dark);
        assert_eq!(theme("theme = 3"), ThemeChoice::Dark);
    }

    #[test]
    fn effort_rests_in_proportion() {
        let rests = |busy| Effort::ALL.map(|e| e.rest(Duration::from_secs(busy)).as_secs());
        assert_eq!(rests(10), [30, 10, 0]);
        assert_eq!(rests(100), [60, 60, 0], "capped");
    }

    #[test]
    fn web_search_reads_default_and_custom_engines() {
        let cfg = from_text(
            r#"
search_engine = "kagi"

[[search_engines]]
name = "Kagi"
prefix = "k:"
url = "https://kagi.com/search?q={}"

[[search_engines]]
name = "Crates"
prefixes = ["cr:", "crates:"]
url = "https://crates.io/search?q={}"

[[search_engines]]
name = "Broken"
prefix = "bad:"
url = "https://example.com/no-placeholder"
"#,
        )
        .unwrap();
        let ws = cfg.web_search();
        assert_eq!(ws.default_engine.as_deref(), Some("kagi"));
        assert_eq!(ws.engines.len(), 2);
        assert_eq!(ws.engines[0].name, "Kagi");
        assert_eq!(ws.engines[0].prefixes, ["k:"]);
        assert_eq!(ws.engines[1].prefixes, ["cr:", "crates:"]);
    }
}
