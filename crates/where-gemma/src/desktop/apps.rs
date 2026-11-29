//! Installed applications: their desktop entries (Desktop Entry Specification, parsed here as
//! only one group and a dozen keys matter), matching them by name as you type, and starting one.
//! KDE's settings modules and the session actions are listed and started the same way.

mod system;

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use anyhow::{Context as _, Result};

use crate::config::data_dir;
use crate::desktop::{data_dirs, home, kde_setting, open};
use crate::index::extract;

/// Unscoped, only this many apps sit above the files.
const FEW: usize = 3;

/// What an entry is; among equal matches they are listed in this order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    #[default]
    App,
    /// A page of KDE's System Settings.
    Settings,
    /// Lock, sleep, restart, shut down, log out.
    Session,
}

#[derive(Clone, Debug, Default)]
pub struct App {
    pub kind: Kind,
    /// The desktop file id: its path under `applications/`, with `-` for `/`.
    pub id: String,
    pub file: PathBuf,
    pub name: String,
    pub generic: String,
    pub comment: String,
    /// For a session action, its other names, which count as names.
    keywords: Vec<String>,
    /// `Exec=` with the string escapes undone, quoting still on. Empty if only D-Bus starts it.
    exec: String,
    pub icon: String,
    pub terminal: bool,
    dbus: bool,
    /// `Path=`, the working directory.
    dir: Option<PathBuf>,
    /// Times started from here.
    uses: u32,
}

/// What of the session decides which entries show, and in which language.
struct Session {
    locales: Vec<String>,
    desktops: Vec<String>,
}

impl Session {
    fn current() -> Self {
        let var = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
        let locale = var("LC_ALL")
            .or_else(|| var("LC_MESSAGES"))
            .or_else(|| var("LANG"));
        let desktops = var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        Self {
            locales: locales(&locale.unwrap_or_default()),
            desktops: desktops.split(':').map(str::to_string).collect(),
        }
    }
}

/// The `[…]` suffixes a key is looked up under, best first, for a locale like `sr_RS.UTF-8@latin`.
fn locales(locale: &str) -> Vec<String> {
    let (locale, modifier) = match locale.split_once('@') {
        Some((locale, modifier)) => (locale, Some(modifier)),
        None => (locale, None),
    };
    let locale = locale.split('.').next().unwrap_or_default();
    let (lang, country) = match locale.split_once('_') {
        Some((lang, country)) => (lang, Some(country)),
        None => (locale, None),
    };
    if matches!(lang, "" | "C" | "POSIX") {
        return Vec::new();
    }
    [
        country
            .zip(modifier)
            .map(|(c, m)| format!("{lang}_{c}@{m}")),
        country.map(|c| format!("{lang}_{c}")),
        modifier.map(|m| format!("{lang}@{m}")),
        Some(lang.to_string()),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Undoes the escapes every string value may carry. Others are left for whoever reads on.
fn unescape(value: &str) -> String {
    let mut out = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            other => {
                out.push('\\');
                out.extend(other);
            }
        }
    }
    out
}

/// A `;`-separated value, where `\;` is a semicolon.
fn list(value: &str) -> Vec<String> {
    let mut items = vec![String::new()];
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        let last = items.len() - 1;
        match c {
            ';' => items.push(String::new()),
            '\\' => match chars.next() {
                Some(';') => items[last].push(';'),
                other => {
                    items[last].push('\\');
                    items[last].extend(other);
                }
            },
            c => items[last].push(c),
        }
    }
    items.retain(|i| !i.is_empty());
    items.iter().map(|i| unescape(i)).collect()
}

/// Whether `program`, a path or a name on `PATH`, can be run.
fn runnable(program: &str) -> bool {
    let executable = |p: PathBuf| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    match program.starts_with('/') {
        true => executable(program.into()),
        false => std::env::var_os("PATH")
            .is_some_and(|path| std::env::split_paths(&path).any(|d| executable(d.join(program)))),
    }
}

/// The entry, if it is an application a menu would show here.
fn parse(text: &str, id: String, file: PathBuf, session: &Session) -> Option<App> {
    let keys: HashMap<&str, &str> = text
        .lines()
        .map(str::trim)
        .skip_while(|l| *l != "[Desktop Entry]")
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(key, value)| (key.trim_end(), value.trim_start()))
        .collect();
    let get = |key: &str| keys.get(key).map(|v| unescape(v));
    let localized = |key: &str| {
        session
            .locales
            .iter()
            .find_map(|l| keys.get(format!("{key}[{l}]").as_str()))
            .or_else(|| keys.get(key))
            .copied()
    };
    let yes = |key: &str| keys.get(key) == Some(&"true");
    // KDE's menu hides these, but its search offers them. One that wants a file (the VPN
    // importer) is a file handler, not a page.
    let settings = keys.get("X-KDE-AliasFor") == Some(&"systemsettings")
        && !keys.get("Exec").is_some_and(|e| e.contains('%'));

    let only = keys.get("OnlyShowIn").map(|v| list(v));
    let not = keys.get("NotShowIn").map(|v| list(v)).unwrap_or_default();
    // The first of the session's desktops that either list names decides.
    let shown = session.desktops.iter().find_map(|desktop| {
        if only.as_ref().is_some_and(|only| only.contains(desktop)) {
            Some(true)
        } else {
            not.contains(desktop).then_some(false)
        }
    });
    if keys.get("Type") != Some(&"Application")
        || (yes("NoDisplay") && !settings)
        || keys
            .get("X-KDE-OnlyShowOnQtPlatforms")
            .is_some_and(|p| !p.contains("wayland"))
        || yes("Hidden")
        || !shown.unwrap_or(only.is_none())
        || get("TryExec").is_some_and(|t| !t.is_empty() && !runnable(&t))
    {
        return None;
    }
    let exec = get("Exec").unwrap_or_default();
    let dbus = yes("DBusActivatable");
    if exec.is_empty() && !dbus {
        return None;
    }
    Some(App {
        kind: match settings {
            true => Kind::Settings,
            false => Kind::App,
        },
        id,
        file,
        name: unescape(localized("Name")?),
        generic: match settings {
            true => "System Settings".into(),
            false => localized("GenericName").map(unescape).unwrap_or_default(),
        },
        comment: localized("Comment").map(unescape).unwrap_or_default(),
        keywords: localized("Keywords").map(list).unwrap_or_default(),
        exec,
        icon: localized("Icon").map(unescape).unwrap_or_default(),
        terminal: yes("Terminal"),
        dbus,
        dir: get("Path").filter(|p| !p.is_empty()).map(PathBuf::from),
        uses: 0,
    })
}

/// Calls `found` with the id and path of every `.desktop` file under `dir`.
fn walk(dir: &Path, prefix: &str, depth: u8, found: &mut impl FnMut(String, PathBuf)) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        // `is_dir` follows links, as Flatpak's exports need; the depth stops a loop.
        if path.is_dir() {
            if depth < 4 {
                walk(&path, &format!("{prefix}{name}-"), depth + 1, found);
            }
        } else if name.ends_with(".desktop") {
            found(format!("{prefix}{name}"), path);
        }
    }
}

/// The apps of these data directories. The first to have an id owns it, even to hide it.
fn entries(dirs: &[PathBuf], session: &Session) -> Vec<App> {
    let mut seen = HashSet::new();
    let mut apps = Vec::new();
    for dir in dirs {
        walk(&dir.join("applications"), "", 0, &mut |id, path| {
            if seen.insert(id.clone())
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                apps.extend(parse(&text, id, path, session));
            }
        });
    }
    apps
}

/// Every installed app and settings page, alphabetically, and the session actions. Reads
/// hundreds of files: never on the UI thread.
pub fn scan() -> Vec<Arc<App>> {
    let session = Session::current();
    let mut apps = entries(&data_dirs(), &session);
    system::describe(&mut apps, &session.locales);
    apps.extend(system::session_actions());
    // Starting where-gemma from where-gemma would only reopen it.
    let own = format!("{}.desktop", crate::app::APP_ID);
    apps.retain(|app| app.id != own);
    let uses = uses();
    for app in &mut apps {
        app.uses = uses.get(&app.id).copied().unwrap_or(0);
    }
    apps.sort_by_cached_key(|app| (app.name.to_lowercase(), app.id.clone()));
    apps.into_iter().map(Arc::new).collect()
}

/// Refreshes launch counts from `launches.toml` without re-parsing desktop entries.
pub fn with_uses(old: &[Arc<App>]) -> Vec<Arc<App>> {
    let uses = uses();
    old.iter()
        .map(|app| {
            let mut updated = (**app).clone();
            updated.uses = uses.get(&updated.id).copied().unwrap_or(0);
            Arc::new(updated)
        })
        .collect()
}

fn uses_file() -> PathBuf {
    data_dir().join("launches.toml")
}

fn uses() -> HashMap<String, u32> {
    let text = std::fs::read_to_string(uses_file()).unwrap_or_default();
    toml::from_str(&text).unwrap_or_default()
}

fn count_use(id: &str) -> Result<()> {
    let mut uses = uses();
    let n = uses.entry(id.to_string()).or_default();
    *n = n.saturating_add(1);
    let file = uses_file();
    let new = file.with_extension("new");
    std::fs::create_dir_all(data_dir())?;
    std::fs::write(&new, toml::to_string(&uses)?)?;
    std::fs::rename(new, file)?;
    Ok(())
}

/// How well a query names an app, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Exact,
    /// The name, or for an app a word of it, starts with the query.
    Prefix,
    /// A word of a settings page's or session action's name does: listed, never what Enter
    /// means, since "time" or "down" are more likely a file.
    Word,
    /// The generic name or keywords have words that do.
    Keyword,
    /// Inside a word of the name, or in the comment.
    Weak,
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
}

/// `query` is trimmed, lowercase and not empty.
fn rank(app: &App, query: &str) -> Option<Rank> {
    let name = app.name.to_lowercase();
    let other: &[String] = match app.kind {
        Kind::Session => &app.keywords,
        _ => &[],
    };
    let mut names = std::iter::once(&name).chain(other);
    if names.clone().any(|n| n == query) {
        return Some(Rank::Exact);
    }
    if names.any(|n| n.starts_with(query)) {
        return Some(Rank::Prefix);
    }
    // Every word of the query starts some word of these.
    let start = |texts: &[&str]| {
        let mut asked = words(query).peekable();
        asked.peek().is_some()
            && asked.all(|q| {
                let mut all = texts.iter().flat_map(|t| words(t));
                all.any(|w| w.starts_with(q))
            })
    };
    if start(&[&name]) {
        return Some(match app.kind {
            Kind::App => Rank::Prefix,
            _ => Rank::Word,
        });
    }
    match app.kind {
        // One keyword at a time: a page has a hundred, and any few words are among them.
        Kind::Settings => {
            let mut keys = app.keywords.iter();
            keys.any(|k| start(&[&name, k])).then_some(Rank::Keyword)
        }
        Kind::Session => None,
        Kind::App => {
            let keys = format!("{name} {} {}", app.generic, app.keywords.join(" ")).to_lowercase();
            if start(&[&keys]) {
                Some(Rank::Keyword)
            } else if name.contains(query) || start(&[&keys, &app.comment.to_lowercase()]) {
                Some(Rank::Weak)
            } else {
                None
            }
        }
    }
}

/// The apps to list for `query`, and whether the first is a good enough match to be what Enter
/// means. `all` (the `programs:` scope) lists every matching app; otherwise a few clear matches,
/// settings pages and session actions among them, so files aren't pushed out.
pub fn find(apps: &[Arc<App>], query: &str, all: bool) -> (Vec<Arc<App>>, bool) {
    let query = query.trim().to_lowercase();
    let listed = |app: &&Arc<App>| !all || app.kind == Kind::App;
    if query.is_empty() {
        let every = apps.iter().filter(|app| all && listed(app));
        return (every.cloned().collect(), all);
    }
    let len = query.chars().count();
    let mut found: Vec<(Rank, &Arc<App>)> = apps
        .iter()
        .filter(listed)
        .filter_map(|app| Some((rank(app, &query)?, app)))
        .filter(|(rank, app)| {
            all || match rank {
                Rank::Exact => true,
                // Two letters are too few to put a power action under Enter.
                Rank::Prefix => len >= if app.kind == Kind::App { 2 } else { 3 },
                Rank::Word | Rank::Keyword => len >= 3,
                Rank::Weak => false,
            }
        })
        .collect();
    found.sort_by_cached_key(|(rank, app)| {
        let name = app.name.to_lowercase();
        // As for files: the shorter name is the closer match.
        let start = !name.starts_with(&query);
        (*rank, app.kind, Reverse(app.uses), start, name.len(), name)
    });
    if !all {
        found.truncate(FEW);
    }
    let good = found.first().is_some_and(|(rank, _)| *rank <= Rank::Prefix);
    (
        found.into_iter().map(|(_, app)| app.clone()).collect(),
        good,
    )
}

/// The argv of `Exec=` with no files to give it: the file codes go, the others are filled in.
fn command(app: &App) -> Vec<String> {
    let mut argv = Vec::new();
    for arg in open::split_exec(&app.exec) {
        if arg == "%i" {
            if !app.icon.is_empty() {
                argv.extend(["--icon".to_string(), app.icon.clone()]);
            }
            continue;
        }
        let (mut out, mut coded) = (String::new(), false);
        let mut chars = arg.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            match chars.next() {
                Some('%') => out.push('%'),
                code => {
                    coded = true;
                    match code {
                        Some('c') => out.push_str(&app.name),
                        Some('k') => out.push_str(&app.file.to_string_lossy()),
                        _ => {}
                    }
                }
            }
        }
        // An argument that was only a dropped code goes with it.
        if !(coded && out.is_empty()) {
            argv.push(out);
        }
    }
    argv
}

fn resolved_terminal() -> Vec<String> {
    let chosen = kde_setting("General", "TerminalApplication").map(|t| open::split_exec(&t));
    chosen.filter(|t| !t.is_empty()).unwrap_or_else(|| {
        let known = ["konsole", "xdg-terminal-exec"];
        let installed = known.into_iter().find(|t| extract::on_path(t));
        vec![installed.unwrap_or(known[0]).to_string()]
    })
}

/// The terminal KDE is set to use, with the flag that takes a command.
fn terminal() -> Vec<String> {
    let mut argv = resolved_terminal();
    let name = argv[0].rsplit('/').next().unwrap_or_default();
    let flag = match name {
        "ptyxis" | "gnome-terminal" => "--",
        _ => "-e",
    };
    argv.push(flag.to_string());
    argv
}

fn terminal_dir_argv(base: &[String], dir: &Path) -> Vec<String> {
    let mut argv = base.to_vec();
    let Some(first) = argv.first() else {
        return argv;
    };
    let name = first
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let d = dir.to_string_lossy().into_owned();
    match name.as_str() {
        "konsole" => argv.extend(["--workdir".into(), d]),
        "kitty" => argv.extend(["--directory".into(), d]),
        "alacritty" | "foot" => argv.extend(["--working-directory".into(), d]),
        "ghostty" | "ptyxis" => argv.push(format!("--working-directory={d}")),
        "wezterm" => argv.extend(["start".into(), "--cwd".into(), d]),
        _ => {}
    }
    argv
}

/// Returns `(argv, Some(dir))` to open the user's terminal inside `dir`.
pub fn terminal_in_dir(dir: &Path) -> (Vec<String>, Option<String>) {
    (
        terminal_dir_argv(&resolved_terminal(), dir),
        Some(dir.to_string_lossy().into_owned()),
    )
}

/// Asks a `DBusActivatable` app to start, which the session bus does in a unit of its own.
// shortcut: an app slower than 5 s to answer also gets its `Exec` run; wait longer if one does.
fn activate(id: &str) -> bool {
    let Some(name) = id.strip_suffix(".desktop").filter(|n| n.contains('.')) else {
        return false;
    };
    let object = format!("/{}", name.replace('.', "/").replace('-', "_"));
    Command::new("busctl")
        .args(["--user", "--quiet", "--timeout=5", "call", name, &object])
        .args(["org.freedesktop.Application", "Activate", "a{sv}", "0"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

impl App {
    /// What Enter does. `…`: the desktop asks before anything happens.
    pub fn verb(&self) -> String {
        match self.kind {
            Kind::App if self.terminal => "Launch in terminal".into(),
            Kind::App => "Launch".into(),
            Kind::Settings => "Open".into(),
            Kind::Session if system::asks_first(self) => format!("{}…", self.name),
            Kind::Session => self.name.clone(),
        }
    }
}

/// Starts the app outside our service and counts it. A session action is only a D-Bus call,
/// waited for so a refusal is reported. Blocks, so never on the UI thread.
/// Nothing from the entry goes through a shell.
pub fn launch(app: &App) -> Result<()> {
    if app.kind == Kind::Session {
        let argv = command(app);
        let (program, args) = argv.split_first().context("nothing to run")?;
        return open::run(Command::new(program).args(args).stdin(Stdio::null()));
    }
    if app.terminal || !app.dbus || !activate(&app.id) {
        let mut argv = command(app);
        anyhow::ensure!(!argv.is_empty(), "couldn't start {}", app.name);
        if app.terminal {
            argv.splice(0..0, terminal());
        }
        let dir = app.dir.clone().filter(|d| d.is_dir()).unwrap_or_else(home);
        let id = app.id.trim_end_matches(".desktop");
        open::launch_as(&argv, Some(id), Some(&dir))?;
    }
    // Only ranking is lost if this fails, and the app is already starting.
    if let Err(e) = count_use(&app.id) {
        eprintln!("where-gemma: launch not counted: {e:#}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Session {
        Session {
            locales: locales("de_DE.UTF-8"),
            desktops: vec!["KDE".into()],
        }
    }

    fn entry(body: &str) -> Option<App> {
        let text = format!("[Desktop Entry]\nType=Application\nExec=true\n{body}\n");
        parse(&text, "x.desktop".into(), "/a/x.desktop".into(), &session())
    }

    fn argv(exec_value: &str) -> Vec<String> {
        // As the file has it: string escapes are undone before the quoting.
        let app = App {
            name: "My App".into(),
            file: "/a/x.desktop".into(),
            icon: "x-icon".into(),
            exec: unescape(exec_value),
            ..App::default()
        };
        command(&app)
    }

    #[test]
    fn exec_lines_are_unquoted_and_their_field_codes_filled_or_dropped() {
        assert_eq!(argv("app %F --new %u"), ["app", "--new"]);
        assert_eq!(
            argv("app %i -qwindowtitle %c --desktop=%k"),
            [
                "app",
                "--icon",
                "x-icon",
                "-qwindowtitle",
                "My App",
                "--desktop=/a/x.desktop"
            ]
        );
        assert_eq!(argv("app %d %D %n %N %v %m 100%%"), ["app", "100%"]);
        // Quoted spaces, and the four backslashes the spec needs for one.
        assert_eq!(
            argv(r#""/opt/My App/run" "a \\"b\\" \\$HOME" c\\\\d "" "; rm -rf ~""#),
            [
                "/opt/My App/run",
                r#"a "b" $HOME"#,
                r"c\d",
                "",
                "; rm -rf ~"
            ]
        );
        assert_eq!(
            argv("flatpak run --file-forwarding org.x.Y @@u %U @@"),
            [
                "flatpak",
                "run",
                "--file-forwarding",
                "org.x.Y",
                "@@u",
                "@@"
            ]
        );
    }

    #[test]
    fn only_what_a_menu_would_show_is_an_app() {
        assert!(entry("Name=A").is_some());
        for hidden in [
            "Name=A\nNoDisplay=true",
            "Name=A\nHidden=true",
            "Name=A\nOnlyShowIn=GNOME;",
            "Name=A\nNotShowIn=KDE;",
            "Name=A\nTryExec=/nonexistent/wg",
            "Name=A\nTryExec=nonexistent-wg",
            // No name.
            "Comment=c",
        ] {
            assert!(entry(hidden).is_none(), "{hidden}");
        }
        assert!(entry("Name=A\nOnlyShowIn=GNOME;KDE;\nTryExec=sh").is_some());
        let not_an_app = "[Desktop Entry]\nType=Link\nName=A\nExec=true\n";
        assert!(parse(not_an_app, "l".into(), "/l".into(), &session()).is_none());
        // Only D-Bus can start this one; and a later group's keys aren't the entry's.
        let dbus = "[Desktop Entry]\nType=Application\nName=A\nDBusActivatable=true\n\
                    [Desktop Action n]\nName=Other\nNoDisplay=true\n";
        assert_eq!(
            parse(dbus, "d".into(), "/d".into(), &session())
                .unwrap()
                .name,
            "A"
        );
    }

    #[test]
    fn values_are_localized_and_unescaped() {
        let app = entry(
            "Name=Files\nName[de]=Dateien\nName[fr]=Fichiers\nGenericName[de_DE]=Verwaltung\n\
             GenericName[de]=nein\nComment=a\\sb\nKeywords[de]=eins;zwei\\;drei;\nTerminal=true",
        )
        .unwrap();
        assert_eq!(app.name, "Dateien");
        assert_eq!(app.generic, "Verwaltung");
        assert_eq!(app.comment, "a b");
        assert_eq!(app.keywords, ["eins", "zwei;drei"]);
        assert!(app.terminal);
        assert_eq!(
            locales("sr_RS.UTF-8@latin"),
            ["sr_RS@latin", "sr_RS", "sr@latin", "sr"]
        );
        assert!(locales("C.UTF-8").is_empty());
    }

    #[test]
    fn the_users_entry_overrides_the_systems() {
        let dir = std::env::temp_dir().join(format!("wg-apps-{}", std::process::id()));
        let write = |at: &str, body: &str| {
            let path = dir.join(at);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let text = format!("[Desktop Entry]\nType=Application\nExec=true\n{body}\n");
            std::fs::write(path, text).unwrap();
        };
        write("user/applications/a.desktop", "Name=Mine");
        write("user/applications/gone.desktop", "Name=Gone\nHidden=true");
        write("sys/applications/a.desktop", "Name=Theirs");
        write("sys/applications/gone.desktop", "Name=Gone");
        write("sys/applications/kde/sub.desktop", "Name=Sub");
        write("sys/applications/notes.txt", "Name=No");
        let found = entries(&[dir.join("user"), dir.join("sys")], &session());
        let mut got: Vec<(&str, &str)> = found
            .iter()
            .map(|a| (a.id.as_str(), a.name.as_str()))
            .collect();
        got.sort();
        assert_eq!(got, [("a.desktop", "Mine"), ("kde-sub.desktop", "Sub")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn app(name: &str, generic: &str, keywords: &str, comment: &str, uses: u32) -> Arc<App> {
        Arc::new(App {
            name: name.into(),
            generic: generic.into(),
            keywords: list(keywords),
            comment: comment.into(),
            uses,
            ..App::default()
        })
    }

    #[test]
    fn names_rank_above_keywords_and_use_breaks_ties() {
        let apps = [
            app("Campfire", "", "", "", 9),
            app("Files", "", "", "Set things on fire", 9),
            app("Firefox", "Web Browser", "internet;www;", "", 0),
            app("Firewall", "", "", "", 3),
            app("Konqueror", "Web Browser", "", "", 5),
            app("Kindling", "", "fire;", "", 9),
            app("VLC media player", "", "", "", 0),
            app("Web", "", "", "", 0),
        ];
        let found = |q: &str, all: bool| {
            let (found, good) = find(&apps, q, all);
            let names: Vec<String> = found.iter().map(|a| a.name.clone()).collect();
            (names.join(", "), good)
        };
        // Equal matches go by use; a keyword comes after any name, however used.
        assert_eq!(
            found("Fire", false),
            ("Firewall, Firefox, Kindling".into(), true)
        );
        assert_eq!(
            found("fire", true),
            ("Firewall, Firefox, Kindling, Files, Campfire".into(), true)
        );
        // A word of the name is as good as its start; every word asked must be there.
        assert_eq!(found("med pla", false), ("VLC media player".into(), true));
        assert_eq!(found("media tax", false), (String::new(), false));
        // The exact name beats use.
        assert_eq!(
            found("web", false),
            ("Web, Konqueror, Firefox".into(), true)
        );
        // Keywords alone are listed but don't take Enter from the files.
        assert_eq!(found("internet", false), ("Firefox".into(), false));
        // Short queries and weak matches don't push files out.
        assert_eq!(found("f", false), (String::new(), false));
        assert_eq!(found("ww", false), (String::new(), false));
        assert_eq!(found("things", false), (String::new(), false));
        assert_eq!(found("things", true), ("Files".into(), false));
        assert_eq!(found("::", true), (String::new(), false));
        assert_eq!(found("  ", false), (String::new(), false));
        let (every, good) = find(&apps, "", true);
        assert_eq!((every.len(), good), (apps.len(), true));
    }

    #[test]
    fn settings_pages_are_kept_though_hidden_from_menus() {
        let page = "Name=Bluetooth\nNoDisplay=true\nX-KDE-AliasFor=systemsettings";
        let found = entry(page).unwrap();
        assert_eq!(
            (found.kind, found.generic.as_str()),
            (Kind::Settings, "System Settings")
        );
        let x11 = format!("{page}\nX-KDE-OnlyShowOnQtPlatforms=xcb");
        assert!(entry(&x11).is_none());
        let wayland = format!("{page}\nX-KDE-OnlyShowOnQtPlatforms=wayland");
        assert!(entry(&wayland).is_some());
        assert!(entry("Name=A\nNoDisplay=true\nX-KDE-AliasFor=other").is_none());
        let handler = format!("{page}\nExec=systemsettings kcm_x --args VPN=%f");
        assert!(entry(&handler).is_none());
    }

    #[test]
    fn settings_and_actions_follow_apps_and_take_enter_only_from_their_start() {
        let page = |name: &str, keywords: &[&str]| {
            Arc::new(App {
                kind: Kind::Settings,
                name: name.into(),
                generic: "System Settings".into(),
                keywords: keywords.iter().map(|k| k.to_string()).collect(),
                ..App::default()
            })
        };
        let mut apps = vec![
            app("Discover", "", "", "", 0),
            app("Disks", "", "", "", 0),
            page(
                "Display Configuration",
                &["monitor", "refresh rate", "hdmi"],
            ),
            page("Date & Time", &["clock"]),
            page("Power Management", &["energy"]),
        ];
        apps.extend(system::session_actions().into_iter().map(Arc::new));
        let found = |q: &str, all: bool| {
            let (found, good) = find(&apps, q, all);
            let names: Vec<String> = found.iter().map(|a| a.name.clone()).collect();
            (names.join(", "), good)
        };
        let is = |names: &str, good: bool| (names.to_string(), good);
        assert_eq!(found("display", false), is("Display Configuration", true));
        // Apps lead, and two letters list no page or action.
        assert_eq!(
            found("dis", false),
            is("Disks, Discover, Display Configuration", true)
        );
        assert_eq!(found("di", false), is("Disks, Discover", true));
        assert_eq!(found("sl", false), is("", false));
        assert_eq!(found("lo", false), is("", false));
        // A later word, or a keyword, lists it but leaves Enter to the files.
        assert_eq!(found("time", false), is("Date & Time", false));
        assert_eq!(found("down", false), is("Shut Down", false));
        assert_eq!(found("hdmi", false), is("Display Configuration", false));
        assert_eq!(found("display refresh", false).0, "Display Configuration");
        assert_eq!(found("monitor hdmi", false), is("", false), "two keywords");
        // Never mid-word, by the subtitle, or among programs.
        assert_eq!(found("hut", false), is("", false));
        assert_eq!(found("settings", false), is("", false));
        assert_eq!(found("display", true), is("", false));
        assert_eq!(found("", true), is("Discover, Disks", true));
        for (typed, action) in [
            ("lock", "Lock"),
            ("sle", "Sleep"),
            ("suspend", "Sleep"),
            ("restart", "Restart"),
            ("reboot", "Restart"),
            ("shutdown", "Shut Down"),
            ("shut d", "Shut Down"),
            ("logout", "Log Out"),
            ("log out", "Log Out"),
        ] {
            assert_eq!(found(typed, false), is(action, true), "{typed}");
        }
        // A settings page comes before an action that matches as well.
        assert_eq!(
            found("power", false),
            is("Power Management, Shut Down", true)
        );
    }

    #[test]
    fn terminal_dir_argv_uses_known_workdir_flags() {
        let dir = Path::new("/home/u/my repo");
        assert_eq!(
            super::terminal_dir_argv(&["konsole".into()], dir),
            ["konsole", "--workdir", "/home/u/my repo"]
        );
        assert_eq!(
            super::terminal_dir_argv(&["/usr/bin/ptyxis".into()], dir),
            ["/usr/bin/ptyxis", "--working-directory=/home/u/my repo"]
        );
        assert_eq!(
            super::terminal_dir_argv(&["wezterm".into()], dir),
            ["wezterm", "start", "--cwd", "/home/u/my repo"]
        );
        assert_eq!(
            super::terminal_dir_argv(&["xdg-terminal-exec".into()], dir),
            ["xdg-terminal-exec"]
        );
    }
}
