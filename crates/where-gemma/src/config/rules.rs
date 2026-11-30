//! What gets indexed: the per-folder rules of `folders`, and the one function that decides,
//! saying why.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use ignore::Match;
use ignore::gitignore::Gitignore;

use super::{Config, tilde};
use crate::index::embed::Modality;
use crate::index::extract;

/// Directories never walked unless `unskip` names them: build output and dependency caches.
pub const BUILTIN_SKIPS: [&str; 7] = [
    "node_modules",
    "target",
    "__pycache__",
    "venv",
    "build",
    "dist",
    "vendor",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Documents,
    Code,
    Images,
    Audio,
    Video,
    Mail,
}

/// Which kinds a folder reads, by `Kind as usize`.
pub type Kinds = [bool; 6];

impl Kind {
    pub const ALL: [Self; 6] = [
        Self::Documents,
        Self::Code,
        Self::Images,
        Self::Audio,
        Self::Video,
        Self::Mail,
    ];

    /// As written in the config file.
    pub fn name(self) -> &'static str {
        match self {
            Self::Documents => "documents",
            Self::Code => "code",
            Self::Images => "images",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Mail => "mail",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Documents => "Documents",
            Self::Code => "Code",
            Self::Images => "Images",
            Self::Audio => "Audio",
            Self::Video => "Video",
            Self::Mail => "Mail",
        }
    }

    /// What `path` is, if it is a format where-gemma reads.
    pub fn of(path: &Path) -> Option<Self> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        Some(match extract::modality(path)? {
            Modality::Image => Self::Images,
            Modality::Audio => Self::Audio,
            Modality::Video => Self::Video,
            Modality::Text if matches!(ext.as_deref(), Some("eml" | "mbox")) => Self::Mail,
            Modality::Text if extract::is_code(path) => Self::Code,
            Modality::Text => Self::Documents,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Repos {
    #[default]
    Index,
    Skip,
}

/// One `folders` entry and its rules.
#[derive(Clone, Debug, PartialEq)]
pub struct Folder {
    /// As written, `~/` and all.
    pub path: String,
    pub kinds: Kinds,
    /// Levels below the folder; `None` is unlimited.
    pub depth: Option<u32>,
    pub repos: Repos,
    /// Gitignore-style, rooted at the folder.
    pub exclude: Vec<String>,
}

impl Folder {
    /// Everything in `path`, as a plain string in the file means.
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kinds: [true; 6],
            depth: None,
            repos: Repos::Index,
            exclude: Vec::new(),
        }
    }

    /// As the file has it: a plain string while every rule is the default.
    pub(super) fn value(&self) -> toml_edit::Value {
        if *self == Self::new(self.path.clone()) {
            return self.path.as_str().into();
        }
        let mut t = toml_edit::InlineTable::new();
        t.insert("path", self.path.as_str().into());
        if self.kinds != [true; 6] {
            let on = Kind::ALL.into_iter().filter(|k| self.kinds[*k as usize]);
            t.insert(
                "kinds",
                on.map(Kind::name).collect::<toml_edit::Array>().into(),
            );
        }
        if let Some(depth) = self.depth {
            t.insert("depth", i64::from(depth).into());
        }
        if self.repos == Repos::Skip {
            t.insert("repos", "skip".into());
        }
        if !self.exclude.is_empty() {
            t.insert(
                "exclude",
                self.exclude.iter().collect::<toml_edit::Array>().into(),
            );
        }
        t.into()
    }

    /// One `folders` entry. A bad rule is reported and left at its default; an entry without a
    /// path is reported and skipped.
    pub(super) fn read(v: &toml::Value) -> Option<Self> {
        if let Some(path) = v.as_str() {
            return Some(Self::new(path));
        }
        let Some(path) = v.get("path").and_then(toml::Value::as_str) else {
            eprintln!("where-gemma: folders entry {v} has no path; skipping it");
            return None;
        };
        let mut f = Self::new(path);
        let bad = |key: &str, value: &toml::Value, want: &str| {
            eprintln!("where-gemma: {path}: {key} = {value} isn't {want}; using the default");
        };
        for (key, value) in v.as_table().into_iter().flatten() {
            match key.as_str() {
                "path" => {}
                "kinds" => {
                    let named = |n: &toml::Value| {
                        let is =
                            |k: &Kind| n.as_str().is_some_and(|s| s.eq_ignore_ascii_case(k.name()));
                        Kind::ALL.into_iter().find(is)
                    };
                    let kinds: Option<Vec<Kind>> =
                        value.as_array().and_then(|a| a.iter().map(named).collect());
                    match kinds.filter(|k| !k.is_empty()) {
                        Some(kinds) => f.kinds = Kind::ALL.map(|k| kinds.contains(&k)),
                        None => bad(
                            key,
                            value,
                            "a list of documents, code, images, audio, video, mail",
                        ),
                    }
                }
                "depth" => match value.as_integer().and_then(|n| u32::try_from(n).ok()) {
                    Some(n) if n >= 1 => f.depth = Some(n),
                    _ => bad(key, value, "a whole number from 1"),
                },
                "repos" => match value.as_str().map(str::to_ascii_lowercase).as_deref() {
                    Some("index") => {}
                    Some("skip") => f.repos = Repos::Skip,
                    _ => bad(key, value, "\"index\" or \"skip\""),
                },
                "exclude" => {
                    let patterns: Option<Vec<String>> = value
                        .as_array()
                        .and_then(|a| a.iter().map(|p| p.as_str().map(String::from)).collect());
                    match patterns {
                        Some(patterns) => f.exclude = patterns,
                        None => bad(key, value, "a list of patterns"),
                    }
                }
                _ => eprintln!("where-gemma: {path}: unknown key `{key}`; ignoring it"),
            }
        }
        Some(f)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub index: bool,
    pub why: Why,
}

/// Which rule decided, in the order they are asked; the first "out" wins.
#[derive(Clone, Debug, PartialEq)]
pub enum Why {
    /// Under no listed folder.
    Outside,
    /// A `.git` below the folder.
    Git,
    /// Another name starting with `.` below the folder.
    Hidden(String),
    /// A file `skip_file` takes for a key or password.
    Secret,
    /// The global `exclude` pattern.
    Excluded(String),
    /// A folder's own `exclude` pattern, and the folder as written.
    FolderExcluded { pattern: String, folder: String },
    /// A `BUILTIN_SKIPS` directory not in `unskip`.
    BuiltinSkip(String),
    /// Past the folder's `depth`.
    TooDeep(u32),
    /// Inside the repository at this root, in a `repos = "skip"` folder.
    Repo(PathBuf),
    /// A kind the folder leaves out.
    KindOff(Kind),
    /// Not a format where-gemma reads.
    Unreadable,
    /// Left out by this `.gitignore`; only `explain` asks.
    GitIgnored(PathBuf),
    /// A directory the walk goes into.
    Dir,
    /// A file that is read, and what it is.
    In(Kind),
}

impl Why {
    /// "Out · .git is never read", "In · Code", "Out · built-in skip: target".
    pub fn short(&self) -> String {
        let why = match self {
            Self::Dir => return "In · folder".into(),
            Self::In(kind) => return format!("In · {}", kind.label()),
            Self::Outside => "not in a listed folder".into(),
            Self::Git => ".git is never read".into(),
            Self::Hidden(_) => "hidden".into(),
            Self::Secret => "looks like a key or password".into(),
            Self::Excluded(pattern) => format!("excluded: {pattern}"),
            Self::FolderExcluded { pattern, folder } => format!("excluded in {folder}: {pattern}"),
            Self::BuiltinSkip(name) => format!("built-in skip: {name}"),
            Self::TooDeep(1) => "deeper than 1 level".into(),
            Self::TooDeep(n) => format!("deeper than {n} levels"),
            Self::Repo(root) => format!("in the repository {}", tilde(root)),
            Self::KindOff(kind) => format!("{} off in this folder", kind.label()),
            Self::Unreadable => "not a file type where-gemma reads".into(),
            Self::GitIgnored(file) => format!("ignored by {}", tilde(file)),
        };
        format!("Out · {why}")
    }

    /// What an estimate counts left-out entries under: ".git", "target", "*.iso".
    pub fn label(&self) -> String {
        match self {
            Self::Git => ".git".into(),
            Self::Hidden(_) => "hidden".into(),
            Self::Secret => "keys".into(),
            Self::Excluded(pattern) | Self::FolderExcluded { pattern, .. } => pattern.clone(),
            Self::BuiltinSkip(name) => name.clone(),
            Self::TooDeep(_) => "depth".into(),
            Self::Repo(_) => "repositories".into(),
            Self::KindOff(kind) => kind.name().into(),
            Self::Unreadable => "other files".into(),
            Self::GitIgnored(_) => ".gitignore".into(),
            Self::Outside => "outside".into(),
            Self::Dir | Self::In(_) => "in".into(),
        }
    }
}

impl Config {
    /// Whether `path` (absolute) is indexed, and the rule that says so.
    pub fn verdict(&self, path: &Path, is_dir: bool) -> Verdict {
        self.judge(path, is_dir, &|dir| dir.join(".git").exists())
    }

    /// `verdict`, asking `has_git` whether a directory holds a `.git`, so a walk can remember.
    pub(crate) fn judge(
        &self,
        path: &Path,
        is_dir: bool,
        has_git: &dyn Fn(&Path) -> bool,
    ) -> Verdict {
        let out = |why| Verdict { index: false, why };
        // The most specific listed folder's rules apply.
        let Some((folder, (root, matcher))) = self
            .folders
            .iter()
            .zip(&self.rules)
            .filter(|(_, (root, _))| path.starts_with(root))
            .max_by_key(|(_, (root, _))| root.components().count())
        else {
            return out(Why::Outside);
        };
        let names: Vec<_> = path
            .strip_prefix(root)
            .unwrap_or(path)
            .iter()
            .map(|n| n.to_string_lossy())
            .collect();
        if let Some(name) = names.iter().find(|n| n.starts_with('.')) {
            return out(match name.as_ref() {
                ".git" => Why::Git,
                _ => Why::Hidden(name.to_string()),
            });
        }
        if !is_dir && extract::skip_file(path) {
            return out(Why::Secret);
        }
        if let Some(pattern) = matched(self.matcher.as_ref(), path, is_dir) {
            return out(Why::Excluded(pattern));
        }
        if let Some(pattern) = matched(matcher.as_ref(), path, is_dir) {
            let folder = folder.path.clone();
            return out(Why::FolderExcluded { pattern, folder });
        }
        let dirs = &names[..names.len() - usize::from(!is_dir && !names.is_empty())];
        let skipped = |n: &&Cow<str>| {
            let n: &str = n;
            BUILTIN_SKIPS.contains(&n) && !self.unskip.iter().any(|u| *u == n)
        };
        if let Some(name) = dirs.iter().find(skipped) {
            return out(Why::BuiltinSkip(name.to_string()));
        }
        // A directory at the limit holds only files past it.
        if let Some(depth) = folder.depth
            && names.len() + usize::from(is_dir) > depth as usize
        {
            return out(Why::TooDeep(depth));
        }
        if folder.repos == Repos::Skip
            && let Some(repo) = path
                .ancestors()
                .skip(usize::from(!is_dir))
                .take_while(|dir| *dir != self.home)
                .find(|dir| has_git(dir))
        {
            return out(Why::Repo(repo.to_path_buf()));
        }
        if is_dir {
            return Verdict {
                index: true,
                why: Why::Dir,
            };
        }
        match Kind::of(path) {
            Some(kind) if !folder.kinds[kind as usize] => out(Why::KindOff(kind)),
            Some(kind) => Verdict {
                index: true,
                why: Why::In(kind),
            },
            None => out(Why::Unreadable),
        }
    }
}

/// The pattern of `matcher` that leaves `path` or a parent out.
fn matched(matcher: Option<&Gitignore>, path: &Path, is_dir: bool) -> Option<String> {
    match matcher?.matched_path_or_any_parents(path, is_dir) {
        Match::Ignore(glob) => Some(glob.original().to_string()),
        _ => None,
    }
}

/// `verdict`, then whether a `.gitignore` leaves the path out, for the "why" tester.
// shortcut: only .gitignore files from the nearest repository root down; the walker also reads
// .ignore, .git/info/exclude and the global excludes. Add those if the tester disagrees with it.
pub fn explain(config: &Config, path: &Path) -> Verdict {
    let is_dir = path.is_dir();
    let verdict = config.verdict(path, is_dir);
    if !verdict.index {
        return verdict;
    }
    // The walker reads .gitignore only inside a repository.
    let Some(repo) = path.ancestors().skip(1).find(|d| d.join(".git").exists()) else {
        return verdict;
    };
    // Nearest first: a deeper .gitignore overrides.
    for dir in path.ancestors().skip(1).take_while(|d| d.starts_with(repo)) {
        let file = dir.join(".gitignore");
        if !file.is_file() {
            continue;
        }
        match Gitignore::new(&file)
            .0
            .matched_path_or_any_parents(path, is_dir)
        {
            Match::Ignore(_) => {
                return Verdict {
                    index: false,
                    why: Why::GitIgnored(file),
                };
            }
            Match::Whitelist(_) => return verdict,
            Match::None => {}
        }
    }
    verdict
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;

    #[test]
    fn rules_decide_in_order_and_say_why() {
        let home = std::env::temp_dir().join(format!("wg-rules-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let files = [
            "repo/src/main.rs",
            "repo/.git/config",
            "repo/target/x",
            "repo/README.md",
            "repo/notes.txt",
            "Documents/vendor/invoice.pdf",
            ".ssh/id_rsa",
            ".thumbnails/a.png",
            "Documents/keys/server.pem",
        ];
        for f in files {
            let path = home.join(f);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        std::fs::write(home.join("repo/.gitignore"), "notes.txt\n").unwrap();
        let config = |rules: fn(&mut Folder), unskip: &[&str]| {
            let mut folder = Folder::new(home.display().to_string());
            rules(&mut folder);
            let settings = Settings {
                folders: vec![folder],
                unskip: unskip.iter().map(|s| s.to_string()).collect(),
                ..Settings::default()
            };
            Config::from_settings(&settings)
        };
        let shorts = |config: &Config| {
            files.map(|f| {
                let v = config.verdict(&home.join(f), false);
                assert_eq!(v.index, v.why.short().starts_with("In"), "{f}");
                v.why.short()
            })
        };
        let defaults = [
            "In · Code",
            "Out · .git is never read",
            "Out · built-in skip: target",
            "In · Documents",
            "In · Documents",
            "Out · built-in skip: vendor",
            "Out · hidden",
            "Out · hidden",
            "Out · looks like a key or password",
        ];
        assert_eq!(shorts(&config(|_| {}, &[])), defaults);
        assert_eq!(
            config(|_| {}, &[])
                .verdict(Path::new("/elsewhere/a.md"), false)
                .why,
            Why::Outside
        );
        // .gitignore is the walker's, so only the tester says so.
        let notes = home.join("repo/notes.txt");
        assert_eq!(
            explain(&config(|_| {}, &[]), &notes).why,
            Why::GitIgnored(home.join("repo/.gitignore"))
        );

        let mut want = defaults;
        want[5] = "In · Documents";
        assert_eq!(shorts(&config(|_| {}, &["vendor"])), want);

        let repo = format!("Out · in the repository {}", tilde(&home.join("repo")));
        let mut want = defaults;
        for i in [0, 3, 4] {
            want[i] = repo.as_str();
        }
        assert_eq!(shorts(&config(|f| f.repos = Repos::Skip, &[])), want);

        let mut want = defaults;
        want[0] = "Out · Code off in this folder";
        assert_eq!(
            shorts(&config(
                |f| f.kinds = Kind::ALL.map(|k| k == Kind::Documents),
                &[]
            )),
            want
        );

        let mut want = defaults;
        for i in [0, 3, 4] {
            want[i] = "Out · deeper than 1 level";
        }
        let shallow = config(|f| f.depth = Some(1), &[]);
        assert_eq!(shorts(&shallow), want);
        assert!(shallow.verdict(&home.join("top.md"), false).index);
        assert!(
            !shallow.verdict(&home.join("repo"), true).index,
            "holds only what is too deep"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn folder_rules_read_back_and_bad_ones_keep_their_defaults() {
        let read = |text: &str| {
            let v: toml::Table = toml::from_str(&format!("v = {text}")).unwrap();
            Folder::read(&v["v"])
        };
        assert_eq!(read("\"~/Notes\""), Some(Folder::new("~/Notes")));
        let mail = read("{ path = \"~/Mail\", kinds = [\"Mail\"], depth = 3, repos = \"skip\", exclude = [\"Spam/\"] }").unwrap();
        assert_eq!(mail.kinds, Kind::ALL.map(|k| k == Kind::Mail));
        assert_eq!(
            (mail.depth, mail.repos, mail.exclude.as_slice()),
            (Some(3), Repos::Skip, &["Spam/".to_string()][..])
        );
        assert_eq!(
            mail.value().to_string(),
            "{ path = \"~/Mail\", kinds = [\"mail\"], depth = 3, repos = \"skip\", exclude = [\"Spam/\"] }"
        );
        let bad = read(
            "{ path = \"~/x\", kinds = [\"pics\"], depth = 0, repos = \"no\", exclude = \"a\" }",
        );
        assert_eq!(bad, Some(Folder::new("~/x")));
        assert_eq!(Folder::new("~/x").value().to_string(), "\"~/x\"");
        assert_eq!(read("{ kinds = [\"code\"] }"), None);
    }
}
