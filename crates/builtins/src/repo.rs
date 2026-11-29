//! Built-in git repository switcher (`repo:` / `repos:` / `r:`).

use std::cmp::Reverse;
use std::collections::HashSet;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use where_gemma_plugin::{Action, Item, Preview, Provider, SecondaryAction};

const MAX_DEPTH: usize = 5;
const MAX_RESULTS: usize = 50;
const REFLOG_TAIL_BYTES: u64 = 4096;
const REFRESH_COOLDOWN: Duration = Duration::from_secs(60);

pub type PathPredicate = Arc<dyn Fn(&Path) -> bool + Send + Sync>;
pub type ArgvBuilder = Arc<dyn Fn(&Path) -> Vec<String> + Send + Sync>;
pub type TerminalBuilder = Arc<dyn Fn(&Path) -> (Vec<String>, Option<String>) + Send + Sync>;

#[derive(Clone, Default)]
pub struct RepoEnv {
    pub roots: Vec<PathBuf>,
    pub excluded: Option<PathPredicate>,
    pub editor: Option<(String, ArgvBuilder)>,
    pub terminal: Option<TerminalBuilder>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Repo {
    name: String,
    path: PathBuf,
    branch: String,
    worktree: bool,
    remote: Option<String>,
    last_commit: Option<String>,
    mtime: i64,
}

pub struct Repos {
    env: RepoEnv,
    cache: RwLock<Vec<Repo>>,
    last_refresh: Mutex<Option<Instant>>,
}

impl Repos {
    pub fn new(env: RepoEnv) -> Self {
        Self {
            env,
            cache: RwLock::default(),
            last_refresh: Mutex::default(),
        }
    }
}

impl Provider for Repos {
    fn id(&self) -> &str {
        "repo"
    }

    fn name(&self) -> &str {
        "Repositories"
    }

    fn prefixes(&self) -> Vec<&str> {
        vec![":repo", ":repos", ":r"]
    }

    fn unscoped(&self) -> bool {
        false
    }

    fn on_demand(&self) -> bool {
        true
    }

    fn refresh(&self) {
        let mut last = self.last_refresh.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| t.elapsed() < REFRESH_COOLDOWN) {
            return;
        }
        let repos = scan_roots(&self.env.roots, self.env.excluded.as_deref());
        *self.cache.write().unwrap() = repos;
        *last = Some(Instant::now());
    }

    fn query(&self, query: &str, scoped: bool) -> Vec<Item> {
        if !scoped {
            return Vec::new();
        }
        let cached = self.cache.read().unwrap();
        let trimmed = query.trim().to_lowercase();
        let mut matched: Vec<(u8, usize, &Repo)> = cached
            .iter()
            .enumerate()
            .filter_map(|(i, repo)| match_tier(repo, &trimmed).map(|tier| (tier, i, repo)))
            .collect();
        matched.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| Reverse(a.2.mtime).cmp(&Reverse(b.2.mtime)))
                .then_with(|| a.2.name.to_lowercase().cmp(&b.2.name.to_lowercase()))
                .then_with(|| a.1.cmp(&b.1))
        });
        matched
            .into_iter()
            .take(MAX_RESULTS)
            .enumerate()
            .map(|(idx, (_, _, repo))| build_item(repo, idx, &self.env))
            .collect()
    }
}

fn match_tier(repo: &Repo, q: &str) -> Option<u8> {
    if q.is_empty() {
        return Some(0);
    }
    let name = repo.name.to_lowercase();
    let path = repo.path.to_string_lossy().to_lowercase();
    let branch = repo.branch.to_lowercase();
    if name == q {
        return Some(0);
    }
    if name.starts_with(q) {
        return Some(1);
    }
    let query_words: Vec<&str> = q.split_whitespace().collect();
    let name_words: Vec<&str> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if !query_words.is_empty()
        && query_words
            .iter()
            .all(|qw| name_words.iter().any(|nw| nw.starts_with(qw)))
    {
        return Some(2);
    }
    if name.contains(q) || query_words.iter().all(|qw| name.contains(qw)) {
        return Some(3);
    }
    if query_words
        .iter()
        .all(|qw| path.contains(qw) || branch.contains(qw))
    {
        return Some(4);
    }
    None
}

fn build_item(repo: &Repo, idx: usize, env: &RepoEnv) -> Item {
    let path_str = repo.path.to_string_lossy().into_owned();
    let parent = repo.path.parent().map(tilde).unwrap_or_default();
    let mut sub = vec![repo.branch.clone()];
    if repo.worktree {
        sub.push("worktree".into());
    }
    if !parent.is_empty() {
        sub.push(parent);
    }

    let editor = env.editor.as_ref().and_then(|(name, build)| {
        let argv = build(&repo.path);
        (!argv.is_empty()).then(|| {
            (
                format!("Open in {name}"),
                Action::Launch {
                    argv,
                    cwd: Some(path_str.clone()),
                },
            )
        })
    });
    let terminal = env.terminal.as_ref().and_then(|build| {
        let (argv, cwd) = build(&repo.path);
        (!argv.is_empty()).then(|| ("Open in terminal".to_string(), Action::Launch { argv, cwd }))
    });
    let reveal = (
        "Show in folder".to_string(),
        Action::Open {
            target: path_str.clone(),
        },
    );

    let (primary_verb, action, secondary, mut extra_actions) = match (editor, terminal) {
        (Some((ev, ea)), Some((tv, ta))) => (
            ev,
            ea,
            Some(SecondaryAction {
                verb: tv,
                action: ta,
            }),
            vec![SecondaryAction {
                verb: reveal.0,
                action: reveal.1,
            }],
        ),
        (Some((ev, ea)), None) => (
            ev,
            ea,
            Some(SecondaryAction {
                verb: reveal.0,
                action: reveal.1,
            }),
            Vec::new(),
        ),
        (None, Some((tv, ta))) => (
            tv,
            ta,
            Some(SecondaryAction {
                verb: reveal.0,
                action: reveal.1,
            }),
            Vec::new(),
        ),
        (None, None) => (reveal.0, reveal.1, None, Vec::new()),
    };

    extra_actions.push(SecondaryAction {
        verb: "Copy path".into(),
        action: Action::Copy {
            text: path_str.clone(),
        },
    });
    if let Some(remote) = &repo.remote {
        extra_actions.push(SecondaryAction {
            verb: "Copy remote URL".into(),
            action: Action::Copy {
                text: remote.clone(),
            },
        });
    }

    let mut details = vec![
        format!("Path:   {}", tilde(&repo.path)),
        format!("Branch: {}", repo.branch),
    ];
    if repo.worktree {
        details.push("Type:   Worktree".into());
    }
    if let Some(remote) = &repo.remote {
        details.push(format!("Remote: {remote}"));
    }
    if let Some(commit) = &repo.last_commit {
        details.push(format!("Commit: {commit}"));
    }

    Item {
        id: path_str,
        title: repo.name.clone(),
        subtitle: sub.join(" · "),
        icon: "folder-git".into(),
        verb: primary_verb,
        priority: 10_000_i32.saturating_sub(idx as i32),
        preview: Some(Preview::Text {
            text: details.join("\n"),
            mono: true,
        }),
        action,
        secondary,
        extra_actions,
    }
}

fn scan_roots(
    roots: &[PathBuf],
    excluded: Option<&(dyn Fn(&Path) -> bool + Send + Sync)>,
) -> Vec<Repo> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for root in roots {
        if root.is_dir() {
            walk(root, 0, home.as_deref(), excluded, &mut seen, &mut out);
        }
    }
    out.sort_by(|a, b| {
        Reverse(a.mtime)
            .cmp(&Reverse(b.mtime))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.path.cmp(&b.path))
    });
    out
}

fn walk(
    dir: &Path,
    depth: usize,
    home: Option<&Path>,
    excluded: Option<&(dyn Fn(&Path) -> bool + Send + Sync)>,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<Repo>,
) {
    if excluded.is_some_and(|ex| ex(dir)) {
        return;
    }
    let is_home = home.is_some_and(|h| dir == h);
    if !is_home && dir.join(".git").exists() {
        if let Some(repo) = read_repo(dir)
            && seen.insert(repo.path.clone())
        {
            out.push(repo);
        }
        return;
    }
    if depth >= MAX_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if skip_dir(&name) {
            continue;
        }
        walk(&entry.path(), depth + 1, home, excluded, seen, out);
    }
}

fn skip_dir(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "node_modules" | "target" | "__pycache__" | "venv" | "build" | "dist" | "vendor"
        )
}

fn read_repo(dir: &Path) -> Option<Repo> {
    let dot_git = dir.join(".git");
    let (git_dir, common_dir, worktree) = if dot_git.is_dir() {
        (dot_git.clone(), dot_git, false)
    } else if dot_git.is_file() {
        let raw = std::fs::read_to_string(&dot_git).ok()?;
        let line = raw.lines().next()?.trim();
        let rel = line.strip_prefix("gitdir:")?.trim();
        let resolved = resolve_path(dir, rel);
        let commondir_file = resolved.join("commondir");
        let worktree =
            commondir_file.exists() || resolved.components().any(|c| c.as_os_str() == "worktrees");
        let common = std::fs::read_to_string(commondir_file)
            .ok()
            .map(|c| resolve_path(&resolved, c.trim()))
            .unwrap_or_else(|| resolved.clone());
        (resolved, common, worktree)
    } else {
        return None;
    };

    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| dir.to_string_lossy().into_owned());
    let branch = parse_head(&git_dir.join("HEAD")).unwrap_or_else(|| "(unknown)".into());
    let remote = parse_origin_remote(&common_dir.join("config"));
    let last_commit = parse_last_commit(&git_dir.join("logs/HEAD"));
    let mtime = [
        dir.to_path_buf(),
        git_dir.join("HEAD"),
        git_dir.join("index"),
        git_dir.join("FETCH_HEAD"),
    ]
    .iter()
    .filter_map(|p| file_mtime(p))
    .max()
    .unwrap_or(0);

    Some(Repo {
        name,
        path: dir.to_path_buf(),
        branch,
        worktree,
        remote,
        last_commit,
        mtime,
    })
}

fn resolve_path(base: &Path, target: &str) -> PathBuf {
    let p = Path::new(target);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    };
    clean_path(&joined)
}

fn clean_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            c => out.push(c),
        }
    }
    out
}

fn parse_head(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if let Some(target) = trimmed.strip_prefix("ref:") {
        let target = target.trim();
        return Some(
            target
                .strip_prefix("refs/heads/")
                .unwrap_or(target)
                .to_string(),
        );
    }
    if trimmed.len() >= 7 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(format!("@{}", &trimmed[..7]));
    }
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn parse_origin_remote(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let mut in_origin = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_origin = trimmed == r#"[remote "origin"]"#;
            continue;
        }
        if in_origin
            && let Some((k, v)) = trimmed.split_once('=')
            && k.trim() == "url"
        {
            let url = v.trim();
            if !url.is_empty() {
                return Some(url.to_string());
            }
        }
    }
    None
}

fn parse_last_commit(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len > REFLOG_TAIL_BYTES {
        file.seek(SeekFrom::Start(len - REFLOG_TAIL_BYTES)).ok()?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let last = text.lines().rfind(|l| !l.trim().is_empty())?;
    let (_, msg) = last.rsplit_once('\t')?;
    let msg = msg.trim();
    (!msg.is_empty()).then(|| msg.to_string())
}

fn file_mtime(path: &Path) -> Option<i64> {
    std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

fn tilde(path: &Path) -> String {
    let s = path.to_string_lossy();
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && s.starts_with(&home) => {
            format!("~{}", &s[home.len()..])
        }
        _ => s.into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wg-repo-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scans_normal_and_worktree_repos_and_skips_excluded_and_hidden() {
        let root = temp_dir("scan");

        // Normal repo
        let r1 = root.join("alpha");
        std::fs::create_dir_all(r1.join(".git/logs")).unwrap();
        std::fs::write(r1.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            r1.join(".git/config"),
            "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = git@github.com:u/alpha.git\n",
        )
        .unwrap();
        std::fs::write(
            r1.join(".git/logs/HEAD"),
            "0000 1111 A 1 +0\tinitial commit\n1111 2222 A 2 +0\tcommit: Add filters\n",
        )
        .unwrap();

        // Worktree repo with `.git` file pointing into main repo's worktrees dir
        let wt_meta = r1.join(".git/worktrees/wt-feature");
        std::fs::create_dir_all(&wt_meta).unwrap();
        std::fs::write(
            wt_meta.join("HEAD"),
            "abcdef1234567890abcdef1234567890abcdef12\n",
        )
        .unwrap();
        std::fs::write(wt_meta.join("commondir"), "../..\n").unwrap();
        let r2 = root.join("sub/alpha-wt");
        std::fs::create_dir_all(&r2).unwrap();
        std::fs::write(r2.join(".git"), format!("gitdir: {}\n", wt_meta.display())).unwrap();

        // Hidden, build-output, and excluded repos must be ignored.
        std::fs::create_dir_all(root.join(".hidden/.git")).unwrap();
        std::fs::create_dir_all(root.join("target/nested/.git")).unwrap();
        std::fs::create_dir_all(root.join("ignored-repo/.git")).unwrap();
        // Nested repo inside alpha must not be scanned because descent stops at `.git`.
        std::fs::create_dir_all(r1.join("submod/.git")).unwrap();

        let env = RepoEnv {
            roots: vec![root.clone()],
            excluded: Some(Arc::new(|p| {
                p.file_name().is_some_and(|n| n == "ignored-repo")
            })),
            editor: Some((
                "Zed".into(),
                Arc::new(|p| vec!["zed".into(), p.to_string_lossy().into_owned()]),
            )),
            terminal: Some(Arc::new(|p| {
                let s = p.to_string_lossy().into_owned();
                (
                    vec!["konsole".into(), "--workdir".into(), s.clone()],
                    Some(s),
                )
            })),
        };
        let provider = Repos::new(env);
        provider.refresh();

        // Unscoped query returns nothing.
        assert!(provider.query("alpha", false).is_empty());

        let all = provider.query("", true);
        assert_eq!(all.len(), 2);
        let alpha = all.iter().find(|i| i.title == "alpha").unwrap();
        assert_eq!(alpha.verb, "Open in Zed");
        assert!(alpha.subtitle.starts_with("main · "));
        assert_eq!(
            alpha.secondary.as_ref().map(|s| s.verb.as_str()),
            Some("Open in terminal")
        );
        assert!(
            alpha
                .extra_actions
                .iter()
                .any(|a| a.verb == "Show in folder")
        );
        assert!(alpha.extra_actions.iter().any(|a| a.verb == "Copy path"));
        assert!(alpha.extra_actions.iter().any(|a| {
            a.verb == "Copy remote URL"
                && a.action
                    == Action::Copy {
                        text: "git@github.com:u/alpha.git".into(),
                    }
        }));
        match &alpha.preview {
            Some(Preview::Text { text, mono }) => {
                assert!(*mono);
                assert!(text.contains("Branch: main"));
                assert!(text.contains("Remote: git@github.com:u/alpha.git"));
                assert!(text.contains("Commit: commit: Add filters"));
            }
            other => panic!("unexpected preview: {other:?}"),
        }

        let wt = all.iter().find(|i| i.title == "alpha-wt").unwrap();
        assert!(wt.subtitle.starts_with("@abcdef1 · worktree · "));

        // Query ranking: exact name `alpha` comes before `alpha-wt`.
        let ranked = provider.query("alpha", true);
        assert_eq!(ranked[0].title, "alpha");
        assert_eq!(ranked[1].title, "alpha-wt");
        // Detached SHA / worktree branch search works too.
        let by_branch = provider.query("abcdef1", true);
        assert_eq!(by_branch.len(), 1);
        assert_eq!(by_branch[0].title, "alpha-wt");

        std::fs::remove_dir_all(&root).unwrap();
    }
}
