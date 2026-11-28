//! `~/.config/where-gemma/config.toml`: the folders to index, extra exclusions, the model path,
//! the indexing effort. Read once at startup; hand edits apply on the next start.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::Context as _;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::{Deserialize, Serialize};

const HEADER: &str = "\
# where-gemma settings. Changes apply on restart: systemctl --user restart where-gemma
# folders: indexed recursively (code too; search it with the code: prefix).
# exclude: gitignore-style patterns on top of the built-in skips: names (node_modules),
#          globs (*.iso) or absolute paths (/home/me/Downloads/old).
# model:   EmbeddingGemma 2 GGUF (default ~/.local/share/where-gemma/embeddinggemma-2-BF16.gguf);
#          the WHERE_GEMMA_MODEL environment variable overrides it.
# effort:  how hard indexing works the machine: \"low\", \"medium\" (default) or \"high\". Lower
#          rests longer between batches. Searches are never slowed. Also in the tray menu.
";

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
            _ => crate::embed::MAX_BATCH,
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
    #[serde(skip)]
    home: PathBuf,
    #[serde(skip)]
    matcher: Option<Gitignore>,
}

static CONFIG: LazyLock<Config> = LazyLock::new(|| load(&dir(), &home()));

pub fn get() -> &'static Config {
    &CONFIG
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
        self.folders
            .iter()
            .map(|f| self.expand(f))
            .filter(|p| p.is_dir())
            .collect()
    }

    /// `WHERE_GEMMA_MODEL`, else `model`, else the GGUF in the data dir.
    pub fn model(&self, data: &Path) -> PathBuf {
        std::env::var_os("WHERE_GEMMA_MODEL")
            .map(PathBuf::from)
            .or_else(|| self.model.as_deref().map(|m| self.expand(m)))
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
        Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
            eprintln!("where-gemma: {}: {e}; using defaults", file.display());
            Config {
                folders: default_folders(home),
                ..Default::default()
            }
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

/// Written whole to a temp file, then renamed over the old one.
fn save(cfg: &Config, file: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(file.parent().unwrap_or(Path::new(".")))?;
    let tmp = file.with_extension("toml.tmp");
    std::fs::write(&tmp, format!("{HEADER}\n{}", toml::to_string(cfg)?))?;
    std::fs::rename(tmp, file)?;
    Ok(())
}

/// Sets `effort` in the config file as it is on disk now, leaving every other line alone.
pub fn save_effort(effort: Effort) -> anyhow::Result<()> {
    // Through a symlink, so the rename doesn't replace it. A missing file stays missing: one
    // holding only `effort` would list no folders.
    let file = path().canonicalize().context("no config file")?;
    let new = with_effort(&std::fs::read_to_string(&file)?, effort)?;
    let tmp = file.with_extension("toml.tmp");
    std::fs::write(&tmp, new)?;
    std::fs::rename(tmp, file)?;
    Ok(())
}

/// `text` with its `effort` line replaced, or added. An error if the result wouldn't parse.
fn with_effort(text: &str, effort: Effort) -> anyhow::Result<String> {
    let mut lines: Vec<String> = text.split_inclusive('\n').map(String::from).collect();
    let set = format!("effort = \"{}\"", effort.name());
    let found = lines
        .iter()
        // Top-level keys come before the first [table].
        .take_while(|l| !l.trim_start().starts_with('['))
        .position(|l| {
            let rest = l.trim_start().strip_prefix("effort");
            rest.is_some_and(|r| r.trim_start().starts_with('='))
        });
    if let Some(i) = found {
        let line = lines[i].trim_end();
        let comment = line.find('#').map(|at| format!("   {}", &line[at..]));
        let end = &lines[i][line.len()..];
        lines[i] = format!("{set}{}{end}", comment.unwrap_or_default());
    } else {
        // Below the header comments and above every key, so it's top-level.
        let at = lines
            .iter()
            .take_while(|l| l.trim().is_empty() || l.trim_start().starts_with('#'))
            .count();
        if let Some(last) = lines[..at].last_mut()
            && !last.ends_with('\n')
        {
            last.push('\n');
        }
        lines.insert(at, format!("{set}\n"));
    }
    let new = lines.concat();
    let table: toml::Table = toml::from_str(&new).context("the file isn't valid TOML")?;
    anyhow::ensure!(
        table.get("effort").and_then(|v| v.as_str()) == Some(effort.name()),
        "can't place the effort line; edit it by hand"
    );
    Ok(new)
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
    fn effort_rests_in_proportion() {
        let rests = |busy| Effort::ALL.map(|e| e.rest(Duration::from_secs(busy)).as_secs());
        assert_eq!(rests(10), [30, 10, 0]);
        assert_eq!(rests(100), [60, 60, 0], "capped");
    }

    #[test]
    fn saving_effort_changes_only_its_line() {
        use Effort::{High, Low};
        let mine = "# mine\n\nfolders = [\n  \"~/Notes\", # keep\n]\n";
        let added = with_effort(mine, Low).unwrap();
        assert_eq!(
            added,
            mine.replace("\nfolders", "\neffort = \"low\"\nfolders")
        );
        assert_eq!(
            with_effort(&added, High).unwrap(),
            added.replace("\"low\"", "\"high\"")
        );
        // A misspelled value keeps the folders, and is replaced in place with its comment.
        let typo = "folders = [\"/srv\"]\neffort = \"lwo\" # quiet\nmodel = \"m\"";
        let cfg: Config = toml::from_str(typo).unwrap();
        assert_eq!((cfg.folders.len(), cfg.effort()), (1, Effort::Medium));
        assert_eq!(
            with_effort(typo, Low).unwrap(),
            typo.replace("\"lwo\" # quiet", "\"low\"   # quiet")
        );
        // A broken file is left alone.
        assert!(with_effort("folders = [", Low).is_err());
    }
}
