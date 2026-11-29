//! `~/.config/where-gemma/config.toml`: the folders to index, extra exclusions, the model path,
//! the indexing effort, the battery settings, the schedule. Read at startup and when the settings window saves;
//! hand edits apply on the next start.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;

use anyhow::Context as _;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item, Table};

pub mod power;
pub mod schedule;

use power::Limits;
use schedule::Block;

const HEADER: &str = "\
# where-gemma settings, also in the tray menu's Settings window. Hand edits apply on restart:
# systemctl --user restart where-gemma
# folders: indexed recursively (code too; search it with the code: prefix).
# exclude: gitignore-style patterns on top of the built-in skips: names (node_modules),
#          globs (*.iso) or absolute paths (/home/me/Downloads/old).
# model:   EmbeddingGemma 2 GGUF (default ~/.local/share/where-gemma/embeddinggemma-2-BF16.gguf);
#          the WHERE_GEMMA_MODEL environment variable overrides it.
# effort:  how hard indexing works the machine: \"low\", \"medium\" (default) or \"high\". Lower
#          rests longer between batches. Searches are never slowed. Also in the tray menu.
# battery_full_above, battery_pause_below: percent (default 80 and 20). On battery, indexing is
#          light below the first and stops below the second.
# plugged_in_only: true indexes nothing while on battery (default false). Searching still works.
# theme:   \"dark\" (default), \"light\" or \"system\" (follows the desktop's colour scheme).
#          Also in Settings.
# [[schedule]]: daily blocks, local time, that set the effort or switch indexing off; outside
#          them `effort` applies. They may cross midnight, and the first match wins. Put them at
#          the end of the file, below every setting:
#
# [[schedule]]
# from = \"22:00\"
# to = \"08:00\"
# effort = \"high\"   # \"off\", \"low\", \"medium\" or \"high\"
";

/// The keys a `[[schedule]]` block above them would take in.
const TOP_KEYS: [&str; 7] = [
    "folders",
    "exclude",
    "model",
    "battery_full_above",
    "battery_pause_below",
    "plugged_in_only",
    "theme",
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

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub folders: Vec<String>,
    pub exclude: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Any value, so a misspelled one can't fail the whole file and put the default folders in
    /// place of the user's.
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<toml::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    battery_full_above: Option<toml::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    battery_pause_below: Option<toml::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugged_in_only: Option<toml::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schedule: Option<toml::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    theme: Option<toml::Value>,
    #[serde(skip)]
    home: PathBuf,
    #[serde(skip)]
    matcher: Option<Gitignore>,
}

static CONFIG: LazyLock<RwLock<Arc<Config>>> =
    LazyLock::new(|| RwLock::new(Arc::new(load(&dir(), &home()))));

pub fn get() -> Arc<Config> {
    CONFIG.read().unwrap().clone()
}

/// Reads the file again, after the settings window saved it.
pub fn reload() {
    let new = Arc::new(load(&dir(), &home()));
    *CONFIG.write().unwrap() = new;
}

pub fn path() -> PathBuf {
    dir().join("config.toml")
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

fn dir() -> PathBuf {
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
        self.folders.iter().map(|f| self.expand(f)).collect()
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
    let mut cfg = match std::fs::read_to_string(&file) {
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
                folders: default_folders(home),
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
                folders,
                ..Default::default()
            };
            if let Err(e) = save(&cfg, &file) {
                eprintln!("where-gemma: can't write {}: {e:#}", file.display());
            }
            cfg
        }
    };
    cfg.home = home.to_path_buf();
    // Rooted at `/` so a leading-slash pattern is an absolute path and a bare name matches anywhere.
    let mut b = GitignoreBuilder::new("/");
    for pat in &cfg.exclude {
        if let Err(e) = b.add_line(None, pat) {
            eprintln!("where-gemma: bad exclude pattern {pat:?}: {e}");
        }
    }
    cfg.matcher = b.build().ok();
    cfg
}

/// `text` as a `Config`. A `[[schedule]]` block takes in the keys under it, so settings below one
/// pasted above them are lifted back out rather than lost, folders and all.
fn from_text(text: &str) -> Result<Config, toml::de::Error> {
    let mut table: toml::Table = toml::from_str(text)?;
    let mut stray = Vec::new();
    let blocks = table.get_mut("schedule").and_then(|s| s.as_array_mut());
    for block in blocks.into_iter().flatten() {
        if let Some(block) = block.as_table_mut() {
            stray.extend(TOP_KEYS.iter().filter_map(|&k| block.remove_entry(k)));
        }
    }
    for (key, value) in stray {
        eprintln!("where-gemma: `{key}` is inside a [[schedule]] block; move the block below it");
        table.entry(key).or_insert(value);
    }
    table.try_into()
}

/// Written whole to a temp file, then renamed over the old one.
fn save(cfg: &Config, file: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(file.parent().unwrap_or(Path::new(".")))?;
    let tmp = file.with_extension("toml.tmp");
    std::fs::write(&tmp, format!("{HEADER}\n{}", toml::to_string(cfg)?))?;
    std::fs::rename(tmp, file)?;
    Ok(())
}

/// What the settings window shows and changes, as written in the file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    pub folders: Vec<String>,
    pub exclude: Vec<String>,
    /// Empty for the default model.
    pub model: String,
    pub effort: Effort,
    pub full_above: u8,
    pub pause_below: u8,
    pub plugged_in_only: bool,
    pub schedule: Vec<Row>,
    pub theme: ThemeChoice,
}

/// The settings in the file as it is on disk now. An error if it doesn't parse, so that a broken
/// file is never written over.
pub fn read() -> anyhow::Result<Settings> {
    parse(&std::fs::read_to_string(path())?)
}

fn parse(text: &str) -> anyhow::Result<Settings> {
    let config = from_text(text)?;
    let limits = config.limits();
    Ok(Settings {
        effort: config.effort(),
        full_above: limits.full_above as u8,
        pause_below: limits.pause_below as u8,
        plugged_in_only: limits.plugged_in_only,
        schedule: config.rows(),
        theme: config.theme(),
        model: config.model.unwrap_or_default(),
        folders: config.folders,
        exclude: config.exclude,
    })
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
    .file_model(&crate::data_dir())
}

/// The setting `check` refused.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Field {
    Levels,
    /// A place in `Settings::schedule`.
    Block(usize),
    /// A place in `Settings::exclude`.
    Pattern(usize),
    Model,
}

/// Rejects what would break the next start or silently do nothing, saying which field it is.
pub fn check(old: &Settings, new: &Settings) -> Result<(), (Field, anyhow::Error)> {
    let levels = || {
        anyhow::ensure!(
            new.full_above <= 100 && new.pause_below <= 100,
            "the battery levels are whole numbers from 0 to 100"
        );
        anyhow::ensure!(
            new.pause_below < new.full_above,
            "the pause level must be below the full-speed level"
        );
        Ok(())
    };
    levels().map_err(|e| (Field::Levels, e))?;
    for (i, row) in new.schedule.iter().enumerate() {
        row.block()
            .with_context(|| format!("schedule block {}", i + 1))
            .map_err(|e| (Field::Block(i), e))?;
    }
    let mut patterns = GitignoreBuilder::new("/");
    for (i, p) in new.exclude.iter().enumerate() {
        patterns
            .add_line(None, p)
            .with_context(|| format!("bad exclude pattern {p:?}"))
            .map_err(|e| (Field::Pattern(i), e))?;
    }
    // A model that can't be opened would keep the app, and this window, from starting.
    let model = || {
        let model = model_file(&new.model);
        anyhow::ensure!(model.is_absolute(), "give the model's full path");
        let mut magic = [0; 4];
        std::fs::File::open(&model)
            .and_then(|mut f| f.read_exact(&mut magic))
            .with_context(|| format!("can't read the model {}", model.display()))?;
        anyhow::ensure!(&magic == b"GGUF", "{} isn't a GGUF model", model.display());
        Ok(())
    };
    if new.model != old.model {
        model().map_err(|e| (Field::Model, e))?;
    }
    Ok(())
}

/// Writes what differs between `old` and `new` into the file as it is on disk now, leaving the
/// rest alone, so a change made meanwhile (the tray's effort) isn't undone.
pub fn write(old: &Settings, new: &Settings) -> anyhow::Result<()> {
    edit(&path(), |doc| change(doc, old, new))
}

/// Sets one top-level `key` in the config file, leaving everything else alone.
pub fn save_key(key: &str, value: impl Into<toml_edit::Value>) -> anyhow::Result<()> {
    edit(&path(), |doc| set(doc, key, value.into()))
}

/// One write at a time: the settings window writes off the UI thread, and writers share a
/// temp file.
static WRITING: Mutex<()> = Mutex::new(());

/// Rewrites `file` through `change`; a file that doesn't parse is left alone.
fn edit(file: &Path, change: impl FnOnce(&mut DocumentMut)) -> anyhow::Result<()> {
    let _writing = WRITING.lock().unwrap();
    // Through a symlink, so the rename doesn't replace it. A missing file stays missing: one
    // holding only a setting or two would list no folders.
    let file = file.canonicalize().context("no config file")?;
    let mut doc: DocumentMut = std::fs::read_to_string(&file)?
        .parse()
        .context("the file isn't valid TOML")?;
    change(&mut doc);
    let tmp = file.with_extension("toml.tmp");
    std::fs::write(&tmp, doc.to_string())?;
    std::fs::rename(tmp, file)?;
    Ok(())
}

fn change(doc: &mut DocumentMut, old: &Settings, new: &Settings) {
    if new.folders != old.folders {
        set_list(doc, "folders", &old.folders, &new.folders);
    }
    if new.exclude != old.exclude {
        set_list(doc, "exclude", &old.exclude, &new.exclude);
    }
    if new.model != old.model {
        if new.model.is_empty() {
            doc.remove("model");
        } else {
            set(doc, "model", new.model.as_str().into());
        }
    }
    if new.effort != old.effort {
        set(doc, "effort", new.effort.name().into());
    }
    if new.full_above != old.full_above {
        set(doc, "battery_full_above", i64::from(new.full_above).into());
    }
    if new.pause_below != old.pause_below {
        set(
            doc,
            "battery_pause_below",
            i64::from(new.pause_below).into(),
        );
    }
    if new.plugged_in_only != old.plugged_in_only {
        set(doc, "plugged_in_only", new.plugged_in_only.into());
    }
    if new.schedule != old.schedule {
        set_schedule(doc, &old.schedule, &new.schedule);
    }
    if new.theme != old.theme {
        set(doc, "theme", new.theme.name().into());
    }
}

/// Edits, removes, adds and reorders `[[schedule]]` tables as the rows went from `old` to `new`.
/// Blocks the window doesn't show (bad ones), and any changed by hand meanwhile, stay as they are.
fn set_schedule(doc: &mut DocumentMut, old: &[Row], new: &[Row]) {
    let disk = parse(&doc.to_string()).map_or_else(|_| Vec::new(), |s| s.schedule);
    let item = doc.entry("schedule").or_insert(Item::None);
    let tables = std::mem::take(item)
        .into_array_of_tables()
        .unwrap_or_default();
    // Each table with its row's place in `new`; `None` for those left alone.
    let mut tables: Vec<(Option<usize>, Table)> = tables.into_iter().map(|t| (None, t)).collect();
    // Back to front, so removing one doesn't move those still to be visited.
    for was in old.iter().rev().filter(|r| disk.contains(r)) {
        let Some(at) = was.at else { continue };
        let Some(now) = new.iter().position(|r| r.at == was.at) else {
            tables.remove(at);
            continue;
        };
        if let Some((place, table)) = tables.get_mut(at) {
            *place = Some(now);
            set_block(table, Some(was), &new[now]);
        }
    }
    for (place, row) in new.iter().enumerate().filter(|(_, r)| r.at.is_none()) {
        let mut table = Table::new();
        set_block(&mut table, None, row);
        tables.push((Some(place), table));
    }
    let places: Vec<usize> = tables.iter().filter_map(|t| t.0).collect();
    if !places.is_sorted() {
        // The window's blocks trade places among themselves; the others keep theirs.
        let slots: Vec<usize> = (0..tables.len())
            .filter(|&i| tables[i].0.is_some())
            .collect();
        let mut moved: Vec<_> = slots
            .iter()
            .map(|&i| std::mem::take(&mut tables[i]))
            .collect();
        moved.sort_by_key(|t| t.0);
        for (slot, table) in slots.into_iter().zip(moved) {
            tables[slot] = table;
        }
        // Tables are written by position, so that has to stop telling them apart.
        let first = tables.iter().filter_map(|t| t.1.position()).min();
        for (_, table) in &mut tables {
            table.set_position(first);
        }
    }
    *item = Item::ArrayOfTables(tables.into_iter().map(|t| t.1).collect());
}

/// Writes the keys of `row` that differ from `was`.
fn set_block(table: &mut Table, was: Option<&Row>, row: &Row) {
    let Ok(block) = row.block() else { return };
    if was.is_none_or(|w| w.from != row.from) {
        set(table, "from", schedule::hhmm(block.from).into());
    }
    if was.is_none_or(|w| w.to != row.to) {
        set(table, "to", schedule::hhmm(block.to).into());
    }
    if was.is_none_or(|w| w.effort != row.effort) {
        set(table, "effort", row.level().into());
    }
}

/// Sets a `key`, keeping the comment beside its old value.
fn set(table: &mut Table, key: &str, mut value: toml_edit::Value) {
    if let Some(old) = table.get(key).and_then(|i| i.as_value()) {
        *value.decor_mut() = old.decor().clone();
    }
    table[key] = Item::Value(value);
}

/// Like `set`, but takes out and adds only what changed from `old` to `new`, in place: an entry
/// added by hand meanwhile stays, and so do the comment lines above the others.
/// shortcut: toml_edit files a comment after an entry's comma under the next one, so removing
/// that one drops it; move such comments over first if anyone loses one.
fn set_list(doc: &mut DocumentMut, key: &str, old: &[String], new: &[String]) {
    let Some(array) = doc.get_mut(key).and_then(|i| i.as_array_mut()) else {
        return set(doc, key, new.iter().collect::<toml_edit::Array>().into());
    };
    // An entry changed in its place (a folder located again) keeps the comment above it.
    for (was, now) in old.iter().zip(new) {
        if new.contains(was) || old.contains(now) {
            continue;
        }
        let at = array.iter().position(|v| v.as_str() == Some(was));
        if let Some(i) = at
            && let Some(decor) = array.get(i).map(|v| v.decor().clone())
        {
            let mut value = toml_edit::Value::from(now.as_str());
            *value.decor_mut() = decor;
            array.replace_formatted(i, value);
        }
    }
    array.retain(|v| {
        v.as_str()
            .is_none_or(|s| !old.iter().any(|o| o == s) || new.iter().any(|n| n == s))
    });
    for entry in new.iter().filter(|n| !old.contains(n)) {
        if !array.iter().any(|v| v.as_str() == Some(entry)) {
            array.push(entry);
        }
    }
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

        let cfg = load(&dir, home);
        assert_eq!(cfg.folders, ["~/Notes", "/srv/docs"]);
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
        assert_eq!(cfg.folders, ["~/Notes", "/srv/docs"]);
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
    fn saving_changes_only_what_differs() {
        let mine = "# mine\n\nfolders = [\n  # keep\n  \"~/Notes\",\n  \"/srv/old\",\n]\neffort = \"lwo\" # quiet\n";
        let edited = |old: &Settings, new: &Settings| {
            let mut doc: DocumentMut = mine.parse().unwrap();
            change(&mut doc, old, new);
            doc.to_string()
        };
        let old = parse(mine).unwrap();
        assert_eq!(
            (old.effort, old.full_above, old.pause_below),
            (Effort::Medium, 80, 20)
        );
        assert_eq!(edited(&old, &old), mine, "nothing changed");

        let mut new = old.clone();
        new.folders = vec!["~/Notes".into(), "/srv/new".into()];
        new.exclude = vec!["*.iso".into()];
        new.effort = Effort::Low;
        new.pause_below = 30;
        new.plugged_in_only = true;
        let text = edited(&old, &new);
        for kept in [
            "# mine\n",
            "# keep\n  \"~/Notes\",",
            "effort = \"low\" # quiet\n",
        ] {
            assert!(text.contains(kept), "{kept:?} in {text}");
        }
        assert!(!text.contains("/srv/old") && !text.contains("battery_full_above"));
        assert_eq!(parse(&text).unwrap(), new);

        // An entry added by hand since the window read the file stays.
        let mut stale = old.clone();
        stale.folders = vec!["~/Notes".into()];
        let mut removed = stale.clone();
        removed.folders.clear();
        assert_eq!(
            parse(&edited(&stale, &removed)).unwrap().folders,
            ["/srv/old"]
        );

        // A wrong switch value reads as off and keeps the rest.
        let typo = parse("folders = [\"/srv\"]\nplugged_in_only = \"yes\"\n").unwrap();
        assert_eq!((typo.folders.len(), typo.plugged_in_only), (1, false));

        // A broken file is never written over, and bad values are refused before writing.
        assert!(parse("folders = [").is_err());
        let model = std::env::temp_dir().join(format!("wg-model-{}", std::process::id()));
        std::fs::write(&model, "GGUF and the rest").unwrap();
        new.model = model.display().to_string();
        assert!(check(&old, &new).is_ok());
        std::fs::remove_file(model).unwrap();
        new.model = old.model.clone();
        let at = |new: &Settings| check(&old, new).err().map(|(field, _)| field);
        new.pause_below = 90;
        assert_eq!(at(&new), Some(Field::Levels));
        new.pause_below = 20;
        new.full_above = u8::MAX;
        assert_eq!(at(&new), Some(Field::Levels), "not a number");
        new.full_above = 80;
        for model in ["/no/such/model.gguf", "Cargo.toml", "/etc/hostname"] {
            new.model = model.into();
            assert_eq!(at(&new), Some(Field::Model), "{model}");
        }
        new.model = old.model.clone();
        new.exclude = vec!["*.iso".into(), "a{".into()];
        assert_eq!(at(&new), Some(Field::Pattern(1)));
    }

    #[test]
    fn the_theme_and_a_folder_located_again_are_written_in_place() {
        let mine =
            "folders = [\n  # scans\n  \"/mnt/old\",\n  \"~/Notes\",\n]\ntheme = \"Light\" # day\n";
        let old = parse(mine).unwrap();
        assert_eq!(old.theme, ThemeChoice::Light);
        let mut new = old.clone();
        new.theme = ThemeChoice::System;
        new.folders[0] = "/mnt/new".into();
        let mut doc: DocumentMut = mine.parse().unwrap();
        change(&mut doc, &old, &new);
        assert_eq!(
            doc.to_string(),
            mine.replace("/mnt/old", "/mnt/new")
                .replace("\"Light\"", "\"system\"")
        );
    }

    #[test]
    fn reordered_blocks_take_their_comments_and_leave_the_bad_ones() {
        let block = |note: &str, from: &str, effort: &str| {
            format!(
                "\n# {note}\n[[schedule]]\nfrom = \"{from}\"\nto = \"23:00\"\neffort = \"{effort}\"\n"
            )
        };
        let [one, bad, two, three] = [
            block("one", "01:00", "low"),
            block("bad", "23:00", "low"),
            block("two", "02:00", "high"),
            block("three", "03:00", "off"),
        ];
        let mine = format!("folders = [\"/srv\"]\n{one}{bad}{two}{three}");
        let old = parse(&mine).unwrap();
        let written = |new: &Settings| {
            let mut doc: DocumentMut = mine.parse().unwrap();
            change(&mut doc, &old, new);
            doc.to_string()
        };

        // Three moves to the top: the block that makes no sense stays second.
        let mut new = old.clone();
        new.schedule.rotate_right(1);
        assert_eq!(
            written(&new),
            format!("folders = [\"/srv\"]\n{three}{bad}{one}{two}")
        );

        // A new block ahead of the old ones, one of them removed and one edited.
        new.schedule.remove(1);
        new.schedule[1].effort = Some(Effort::Medium);
        new.schedule.insert(
            0,
            Row {
                at: None,
                from: "04:00".into(),
                to: "05:00".into(),
                effort: None,
            },
        );
        let text = written(&new);
        let froms: Vec<_> = parse(&text)
            .unwrap()
            .schedule
            .iter()
            .map(|r| (r.from.clone(), r.effort))
            .collect();
        assert_eq!(
            froms,
            [
                ("04:00".to_string(), None),
                ("03:00".to_string(), None),
                ("02:00".to_string(), Some(Effort::Medium)),
            ],
            "{text}"
        );
        for kept in ["# bad\n", "# two\n", "# three\n", "folders = [\"/srv\"]\n"] {
            assert!(text.contains(kept), "{kept:?} in {text}");
        }
        assert!(!text.contains("# one"), "{text}");
    }

    #[test]
    fn bad_schedule_blocks_cost_neither_the_file_nor_their_neighbors() {
        use Effort::{High, Low};
        let mine = "folders = [\"/srv\"]\n\
            \n[[schedule]] # nights\nfrom = 22:00\nto = \"8:00\"\neffort = \"High\" # go\n\
            \n[[schedule]]\nfrom = \"9:00\"\nto = \"9:00\"\neffort = \"low\"\n\
            \n[[schedule]]\nfrom = \"12:00\"\nto = \"13:00\"\neffort = \"off\"\n";
        let old = parse(mine).unwrap();
        assert_eq!(old.folders, ["/srv"]);
        let row = |at, from: &str, to: &str, effort| Row {
            at,
            from: from.into(),
            to: to.into(),
            effort,
        };
        assert_eq!(
            old.schedule,
            [
                row(Some(0), "22:00", "08:00", Some(High)),
                row(Some(2), "12:00", "13:00", None),
            ]
        );

        // The window edits one, removes one and adds one; the bad block and comments stay, and a
        // setting added meanwhile goes above the tables.
        let mut new = old.clone();
        new.schedule[0].effort = Some(Low);
        new.schedule.remove(1);
        new.schedule.push(row(None, "18:00", "19:30", None));
        new.plugged_in_only = true;
        let mut doc: DocumentMut = mine.parse().unwrap();
        change(&mut doc, &old, &new);
        let text = doc.to_string();
        for kept in [
            "[[schedule]] # nights\nfrom = 22:00\n",
            "effort = \"low\" # go\n",
            "to = \"9:00\"\n",
        ] {
            assert!(text.contains(kept), "{kept:?} in {text}");
        }
        let saved = parse(&text).unwrap();
        assert_eq!((saved.folders.len(), saved.plugged_in_only), (1, true));
        let times = |s: &Settings| {
            let row = |r: &Row| (r.from.clone(), r.effort);
            s.schedule.iter().map(row).collect::<Vec<_>>()
        };
        assert_eq!(times(&saved), times(&new));
        assert!(check(&old, &new).is_ok());
        new.schedule[0].to = "late".into();
        assert!(check(&old, &new).is_err());

        // The tray's saver puts a new key above the tables, and leaves their `effort` alone.
        let mut doc: DocumentMut = mine.parse().unwrap();
        set(&mut doc, "effort", "medium".into());
        let text = doc.to_string();
        assert!(
            text.find("effort = \"medium\"") < text.find("[[schedule]]"),
            "{text}"
        );
        assert!(text.contains("effort = \"High\" # go"), "{text}");

        // A block pasted above the settings doesn't take them with it.
        let above = "[[schedule]]\nfrom = \"1:00\"\nto = \"2:00\"\neffort = \"off\"\n\nfolders = [\"/srv\"]\n";
        let cfg = from_text(above).unwrap();
        assert_eq!((cfg.folders.len(), cfg.schedule().len()), (1, 1));

        // Nor does a syntax error in one, at the next start.
        let dir = std::env::temp_dir().join(format!("wg-schedule-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let broken = mine.replace("\"off\"", "off");
        std::fs::write(dir.join("config.toml"), broken).unwrap();
        let cfg = load(&dir, Path::new("/home/u"));
        assert_eq!(
            (cfg.folders.clone(), cfg.schedule().len()),
            (vec!["/srv".to_string()], 0)
        );
        std::fs::remove_dir_all(&dir).unwrap();

        // The commented example in the header is a block once uncommented.
        let example: String = HEADER
            .split_once("#\n# [[schedule]]")
            .map(|(_, rest)| format!("[[schedule]]{rest}"))
            .unwrap()
            .replace("\n# ", "\n");
        assert_eq!(from_text(&example).unwrap().schedule().len(), 1);
    }
}
