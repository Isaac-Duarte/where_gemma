//! `~/.config/where-gemma/config.toml`: the folders to index, extra exclusions, the model path.
//! Read once at startup; hand edits apply on the next start.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::{Deserialize, Serialize};

const HEADER: &str = "\
# where-gemma settings. Changes apply on restart: systemctl --user restart where-gemma
# folders: indexed recursively (code too; search it with the code: prefix).
# exclude: gitignore-style patterns on top of the built-in skips: names (node_modules),
#          globs (*.iso) or absolute paths (/home/me/Downloads/old).
# model:   EmbeddingGemma 2 GGUF (default ~/.local/share/where-gemma/embeddinggemma-2-BF16.gguf);
#          the WHERE_GEMMA_MODEL environment variable overrides it.
";

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub folders: Vec<String>,
    pub exclude: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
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
}
