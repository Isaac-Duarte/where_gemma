//! Opening a hit at its match (the default app's jump flag when we know it, else `xdg-open`)
//! and revealing it in the file manager.

use std::ffi::{OsStr, OsString};
use std::io::{Read as _, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use image::ImageDecoder as _;

use crate::desktop::data_dirs;
use crate::index::embed::Modality;
use crate::index::extract;

/// Where a hit is in its file, as numbers parsed from the untrusted `loc`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Spot {
    Page(u32),
    Secs(usize),
    Line(usize),
}

fn spot(path: &Path, loc: &str) -> Option<Spot> {
    if extract::is_plain_text(path) {
        loc.strip_prefix('L')?.parse().ok().map(Spot::Line)
    } else if matches!(
        extract::modality(path),
        Some(Modality::Audio | Modality::Video)
    ) {
        extract::parse_mmss(loc).map(Spot::Secs)
    } else if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
    {
        loc.strip_prefix('p')?.parse().ok().map(Spot::Page)
    } else {
        None
    }
}

/// What `open` will do with a hit.
#[derive(Debug, PartialEq)]
enum Plan {
    /// The default app, told where the match is.
    At(Spot, Vec<OsString>),
    /// The default app, from the start.
    Open(Vec<OsString>),
    /// Code in the text editor.
    Edit(Vec<OsString>),
    Reveal,
}

/// Asks the desktop which app would do it, so never on the UI thread.
fn plan(path: &Path, loc: &str) -> Plan {
    let jump = spot(path, loc).and_then(|spot| Some((spot, at_match(path, spot)?)));
    if let Some((spot, argv)) = jump {
        return Plan::At(spot, argv);
    }
    let code = extract::is_code(path);
    let editor = code.then(|| default_app("text/plain")).flatten();
    match fallback(path, code, editor) {
        Some(argv) if code => Plan::Edit(argv),
        Some(argv) => Plan::Open(argv),
        None => Plan::Reveal,
    }
}

pub fn open(path: &Path, loc: &str) -> Result<()> {
    // Absolute, so a path is never mistaken for a flag.
    let path = std::path::absolute(path)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    anyhow::ensure!(path.exists(), "{name} is no longer there");
    match plan(&path, loc) {
        Plan::At(_, argv) | Plan::Open(argv) | Plan::Edit(argv) => launch(&argv),
        Plan::Reveal => reveal(&path),
    }
}

/// What Enter will do for a hit, in words, without doing it. Blocks like `open`.
pub fn action(path: &Path, loc: &str) -> String {
    match std::path::absolute(path) {
        Ok(path) => words(&plan(&path, loc), extract::is_code(&path)),
        Err(_) => "Open".into(),
    }
}

fn words(plan: &Plan, code: bool) -> String {
    let editor = if code { " in editor" } else { "" };
    let said = match plan {
        Plan::At(Spot::Page(n), _) => format!("Open at page {n}"),
        Plan::At(Spot::Secs(s), _) => format!("Play from {}", extract::mmss(*s)),
        Plan::At(Spot::Line(n), _) => format!("Open{editor} at line {n}"),
        Plan::Open(_) => "Open".into(),
        Plan::Edit(_) => "Open in editor".into(),
        Plan::Reveal => return "Show in folder".into(),
    };
    // Said where it matters: Enter on a script opens it to be read.
    match code {
        true => format!("{said} · never runs"),
        false => said,
    }
}

/// How to open a hit we can't jump into. Code never goes to its type's handler, which may
/// run it (`.sh` can default to `kitty +open`): it goes to the text editor, or is only revealed.
fn fallback(path: &Path, code: bool, editor: Option<String>) -> Option<Vec<OsString>> {
    if !code {
        return Some(vec!["xdg-open".into(), path.into()]);
    }
    let editor = editor.filter(|id| !id.starts_with("kitty"))?;
    let id = editor.strip_suffix(".desktop")?;
    Some(vec!["gtk-launch".into(), id.into(), path.into()])
}

/// The default app's desktop id. `gio mime`, not `xdg-mime query default`: it follows parent
/// types (text/rust has no default of its own, so text/plain's applies), as KDE does.
fn default_app(mime: &str) -> Option<String> {
    let said = stdout(Command::new("gio").args(["mime", mime]).env("LC_ALL", "C"))?;
    said.lines()
        .next()
        .and_then(|l| l.rsplit_once(": "))
        .map(|(_, id)| id.trim().to_string())
        .filter(|id| id.ends_with(".desktop"))
}

/// The command for the default app to open `path` at `spot`; `None` leaves it to `xdg-open`.
fn at_match(path: &Path, spot: Spot) -> Option<Vec<OsString>> {
    let mime = stdout(
        Command::new("xdg-mime")
            .args(["query", "filetype"])
            .arg(path),
    )?;
    let default = default_app(mime.trim());
    if let Some(id) = default {
        return command(&id, &exec_line(&id)?, spot, path);
    }
    // No default at all: the first app we know that's installed.
    let (vars, known): (&[&str], &[&str]) = match spot {
        Spot::Page(_) => (&[], &["okular"]),
        Spot::Secs(_) => (&[], &["mpv", "vlc"]),
        Spot::Line(_) => (&["VISUAL", "EDITOR"], &["zed", "code", "kate", "kwrite"]),
    };
    vars.iter()
        .filter_map(|v| std::env::var(v).ok())
        .chain(known.iter().map(|k| k.to_string()))
        // Terminal editors aren't in `command`'s table, so only GUI ones get through.
        .filter_map(|app| command("", &format!("{app} %f"), spot, path))
        .find(|argv| extract::on_path(&argv[0]))
}

/// The argv that opens `path` at `spot` with the app of this desktop id and `Exec=` line, or
/// `None` if we don't know how to tell that app.
fn command(id: &str, exec: &str, spot: Spot, path: &Path) -> Option<Vec<OsString>> {
    let args = split_exec(exec);
    let basename = |s: &str| s.rsplit('/').next().unwrap_or(s).to_ascii_lowercase();
    let flatpak = basename(args.first()?) == "flatpak";
    let program = if flatpak {
        args.iter().find_map(|a| a.strip_prefix("--command="))?
    } else {
        &args[0]
    };
    // The program, or for wrapper scripts the desktop id's last part (`org.kde.okular`).
    let id = id.strip_suffix(".desktop").unwrap_or(id);
    let names = [basename(program), basename(id.rsplit('.').next()?)];

    let file = || path.as_os_str().to_owned();
    let at_line = |n: usize| {
        let mut s = file();
        s.push(format!(":{n}"));
        s
    };
    let (flags, target) = names.iter().find_map(|name| {
        let (flags, target): (Vec<String>, OsString) = match (name.as_str(), spot) {
            ("okular", Spot::Page(n)) => (vec!["-p".into(), n.to_string()], file()),
            // A fragment can't go through Flatpak's file forwarding.
            (
                "firefox"
                | "brave"
                | "brave-browser"
                | "brave-origin"
                | "brave-origin-stable"
                | "chromium"
                | "chromium-browser"
                | "chrome"
                | "google-chrome"
                | "google-chrome-stable",
                Spot::Page(n),
            ) if !flatpak => (vec![], format!("{}#page={n}", file_uri(path)).into()),
            ("mpv", Spot::Secs(s)) => (vec![format!("--start={s}")], file()),
            ("vlc", Spot::Secs(s)) => (vec![format!("--start-time={s}")], file()),
            ("zed" | "zeditor" | "zed-editor", Spot::Line(n)) => (vec![], at_line(n)),
            ("code" | "code-oss" | "codium" | "vscodium", Spot::Line(n)) => {
                (vec!["-g".into()], at_line(n))
            }
            ("kate" | "kwrite", Spot::Line(n)) => (vec!["-l".into(), n.to_string()], file()),
            _ => return None,
        };
        Some((flags, target))
    })?;

    let field = args
        .iter()
        .position(|a| matches!(a.as_str(), "%f" | "%F" | "%u" | "%U"))?;
    // Flags go before the file, and before `--` or Flatpak's `@@` markers around it.
    let at = args[..field]
        .iter()
        .position(|a| matches!(a.as_str(), "--" | "@@" | "@@u"))
        .unwrap_or(field);
    let mut out: Vec<OsString> = Vec::new();
    for (i, arg) in args.iter().enumerate() {
        if i == at {
            out.extend(flags.iter().map(OsString::from));
        }
        match arg.as_str() {
            _ if i == field => out.push(target.clone()),
            // `@@u` forwards only URIs and we pass a path; `path:12` can't be forwarded at
            // all, so it relies on the editor's filesystem access.
            "@@" | "@@u" if flatpak => {
                if target == path.as_os_str() {
                    out.push("@@".into());
                }
            }
            "%%" => out.push("%".into()),
            a if a.len() == 2 && a.starts_with('%') => {}
            a => out.push(a.into()),
        }
    }
    Some(out)
}

/// Splits a desktop entry `Exec=` value, honouring its double quotes and backslashes.
pub(super) fn split_exec(exec: &str) -> Vec<String> {
    let (mut out, mut cur) = (Vec::new(), String::new());
    let (mut quoted, mut started) = (false, false);
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        if c.is_whitespace() && !quoted {
            if std::mem::take(&mut started) {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        started = true;
        match c {
            '"' => quoted = !quoted,
            '\\' => cur.extend(chars.next()),
            c => cur.push(c),
        }
    }
    if started {
        out.push(cur);
    }
    out
}

fn exec_line(id: &str) -> Option<String> {
    let entry = data_dirs()
        .into_iter()
        .find_map(|d| std::fs::read_to_string(d.join("applications").join(id)).ok())?;
    entry
        .lines()
        .skip_while(|l| l.trim() != "[Desktop Entry]")
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .find_map(|l| l.strip_prefix("Exec="))
        .map(str::to_string)
}

fn stdout(cmd: &mut Command) -> Option<String> {
    let out = cmd.output().ok().filter(|o| o.status.success())?;
    String::from_utf8(out.stdout).ok()
}

/// Runs a short-lived helper, turning a non-zero exit into its first line of stderr.
pub(super) fn run(cmd: &mut Command) -> Result<()> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let out = cmd.output().with_context(|| name.clone())?;
    let err = String::from_utf8_lossy(&out.stderr);
    anyhow::ensure!(
        out.status.success(),
        "{name}: {}",
        err.lines().next().unwrap_or("failed")
    );
    Ok(())
}

/// The longest a launch is held for systemd. A move takes a few ms, but a busy user manager has
/// taken 30 s.
const ADOPT_WAIT: Duration = Duration::from_secs(1);

/// Starts the program itself, in a systemd scope of its own before it runs, so nothing it starts
/// is in our service. Blocks for up to `ADOPT_WAIT`, so never on the UI thread.
// shortcut: if systemd takes longer, the program runs anyway, and what it starts before the move
// stays ours and dies with the service; wait longer if that bites.
pub fn launch(argv: &[impl AsRef<OsStr>]) -> Result<()> {
    launch_as(argv, None, None)
}

/// Starts `argv` inside working directory `dir`, adopted into its own systemd scope.
pub fn launch_in(argv: &[impl AsRef<OsStr>], dir: Option<&Path>) -> Result<()> {
    launch_as(argv, None, dir)
}

fn editor_display_name(name: &str) -> Option<&'static str> {
    match name {
        "zed" | "zeditor" | "zed-editor" => Some("Zed"),
        "code" | "code-oss" => Some("VS Code"),
        "codium" | "vscodium" => Some("VSCodium"),
        "cursor" => Some("Cursor"),
        "windsurf" => Some("Windsurf"),
        "kate" => Some("Kate"),
        "subl" | "sublime_text" => Some("Sublime Text"),
        "fleet" => Some("Fleet"),
        "idea" | "intellij-idea-community" | "intellij-idea-ultimate" => Some("IntelliJ IDEA"),
        "rustrover" => Some("RustRover"),
        "clion" => Some("CLion"),
        _ => None,
    }
}

/// Builds `(display_name, argv)` to open directory `dir` in an editor from its desktop id and `Exec=` line.
fn editor_argv(id: &str, exec: &str, dir: &Path) -> Option<(String, Vec<String>)> {
    let args = split_exec(exec);
    let basename = |s: &str| s.rsplit('/').next().unwrap_or(s).to_ascii_lowercase();
    let flatpak = basename(args.first()?) == "flatpak";
    let program = if flatpak {
        args.iter().find_map(|a| a.strip_prefix("--command="))?
    } else {
        &args[0]
    };
    let id = id.strip_suffix(".desktop").unwrap_or(id);
    let names = [basename(program), basename(id.rsplit('.').next()?)];
    let label = names.iter().find_map(|n| editor_display_name(n))?;

    let target = dir.to_string_lossy().into_owned();
    let field = args
        .iter()
        .position(|a| matches!(a.as_str(), "%f" | "%F" | "%u" | "%U"));
    let mut out = Vec::with_capacity(args.len() + 1);
    for (i, arg) in args.iter().enumerate() {
        match arg.as_str() {
            _ if Some(i) == field => out.push(target.clone()),
            "@@" | "@@u" if flatpak => out.push("@@".into()),
            "%%" => out.push("%".into()),
            a if a.len() == 2 && a.starts_with('%') => {}
            a => out.push(a.to_string()),
        }
    }
    if field.is_none() {
        out.push(target);
    }
    Some((label.to_string(), out))
}

/// Returns the preferred project editor `(name, argv_builder)`, checking `text/plain` default,
/// `$VISUAL` / `$EDITOR`, installed binaries on `$PATH`, and common Flatpak/desktop entries.
pub fn project_editor() -> Option<(String, where_gemma_builtins::repo::ArgvBuilder)> {
    let probe = Path::new(".");
    let mut candidates: Vec<(String, String)> = Vec::new();
    if let Some(id) = default_app("text/plain")
        && let Some(exec) = exec_line(&id)
    {
        candidates.push((id, exec));
    }
    for var in ["VISUAL", "EDITOR"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let exec = format!("{trimmed} %f");
                if let Some(bin) = split_exec(&exec).first()
                    && extract::on_path(bin)
                {
                    candidates.push((String::new(), exec));
                }
            }
        }
    }
    for bin in ["zed", "zeditor", "code", "codium", "cursor", "kate"] {
        if extract::on_path(bin) {
            candidates.push((String::new(), format!("{bin} %f")));
        }
    }
    for id in [
        "dev.zed.Zed.desktop",
        "com.visualstudio.code.desktop",
        "com.vscodium.codium.desktop",
        "org.kde.kate.desktop",
    ] {
        if let Some(exec) = exec_line(id) {
            candidates.push((id.to_string(), exec));
        }
    }
    for (id, exec) in candidates {
        if let Some((name, _)) = editor_argv(&id, &exec, probe) {
            let builder = Arc::new(move |dir: &Path| {
                editor_argv(&id, &exec, dir)
                    .map(|(_, argv)| argv)
                    .unwrap_or_default()
            });
            return Some((name, builder));
        }
    }
    None
}

/// `launch`, naming the scope after the app's id (which the desktop reads back from it) and
/// starting in `dir`.
pub(super) fn launch_as(
    argv: &[impl AsRef<OsStr>],
    app: Option<&str>,
    dir: Option<&Path>,
) -> Result<()> {
    let (program, args) = argv.split_first().context("nothing to run")?;
    let program = Path::new(program.as_ref());
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .process_group(0);
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    let mut child = spawn_scoped(command, app).with_context(|| {
        let name = program.file_name().unwrap_or_default().to_string_lossy();
        format!("couldn't start {name}")
    })?;
    // Reap it, so it isn't left a zombie.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Spawns `command`, holding the child between `fork` and `exec` while it is moved: whatever is
/// forked before a move stays behind.
fn spawn_scoped(mut command: Command, app: Option<&str>) -> std::io::Result<Child> {
    let (mut pid_in, pid_out) = std::io::pipe()?;
    let (go_in, mut go_out) = std::io::pipe()?;
    // SAFETY: only getpid, write and read, which are async-signal-safe; nothing allocates.
    unsafe {
        command.pre_exec(move || {
            (&pid_out).write_all(&std::process::id().to_ne_bytes())?;
            (&go_in).read_exact(&mut [0])
        });
    }
    // `spawn` returns only after the child's `exec`, so the move needs a thread of its own.
    std::thread::scope(|s| {
        s.spawn(move || {
            let mut pid = [0; 4];
            if pid_in.read_exact(&mut pid).is_ok() {
                adopt(u32::from_ne_bytes(pid), app);
                let _ = go_out.write_all(&[0]);
            }
        });
        let child = command.spawn();
        // Closes `pid_out`, so the thread isn't left reading if there never was a child.
        drop(command);
        child
    })
}

/// Asks systemd to move `pid` into a scope, and waits up to `ADOPT_WAIT` until it is there: the
/// call returns once the job is only queued.
fn adopt(pid: u32, app: Option<&str>) {
    let pid = pid.to_string();
    let scope = scope_name(app, &pid);
    let Ok(mut ask) = Command::new("busctl")
        .args([
            "--user",
            "--quiet",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            &scope,
            "fail",
            "1",
            "PIDs",
            "au",
            "1",
            &pid,
            "0",
        ])
        .stdin(Stdio::null())
        .spawn()
    else {
        return;
    };
    let cgroup = format!("/proc/{pid}/cgroup");
    let until = Instant::now() + ADOPT_WAIT;
    while Instant::now() < until
        && !std::fs::read_to_string(&cgroup).is_ok_and(|c| c.trim_end().ends_with(&scope))
        // Refused, or no systemd to ask: nothing to wait for.
        && !matches!(ask.try_wait(), Ok(Some(status)) if !status.success())
    {
        std::thread::sleep(Duration::from_millis(2));
    }
    // Reap it too.
    std::thread::spawn(move || ask.wait());
}

/// `app-<launcher>-<id>-<n>.scope`, the id escaped as systemd does: a `-` in it would end it.
fn scope_name(app: Option<&str>, pid: &str) -> String {
    let Some(app) = app else {
        return format!("app-wheregemma-{pid}.scope");
    };
    // Cut so that even all escaped it stays under the 255 a unit name may be.
    let id: String = app
        .bytes()
        .take(50)
        .enumerate()
        .map(|(i, b)| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b':' => char::from(b).to_string(),
            b'.' if i > 0 => ".".into(),
            _ => format!("\\x{b:02x}"),
        })
        .collect();
    format!("app-wheregemma-{id}-{pid}.scope")
}

fn file_uri(path: &Path) -> String {
    let encoded: String = path
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .map(|&b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    format!("file://{encoded}")
}

/// Shows the file selected in Dolphin (or any FileManager1 implementation).
pub fn reveal(path: &Path) -> Result<()> {
    // D-Bus activation starts the file manager outside our cgroup.
    run(Command::new("dbus-send").args([
        "--session",
        "--print-reply",
        "--reply-timeout=5000",
        "--dest=org.freedesktop.FileManager1",
        "--type=method_call",
        "/org/freedesktop/FileManager1",
        "org.freedesktop.FileManager1.ShowItems",
        &format!("array:string:{}", file_uri(path)),
        "string:",
    ]))
}

fn uri_list(path: &Path) -> String {
    format!("{}\r\n", file_uri(path))
}

// Not `launch`ed: the server it leaves is our helper, and like text we copy ourselves goes with us.
fn wl_copy(mime: &str, bytes: &[u8], missing: &str) -> Result<()> {
    let mut child = Command::new("wl-copy")
        .args(["--type", mime])
        .stdin(Stdio::piped())
        // `wl-copy` forks a background server inheriting stdout/stderr, so keep both null
        // or `wait()` hangs until another app replaces the clipboard.
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow::anyhow!("{missing}")
            } else {
                anyhow::Error::new(e).context("starting wl-copy")
            }
        })?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(bytes)?;
    }
    let status = child.wait()?;
    anyhow::ensure!(status.success(), "wl-copy failed");
    Ok(())
}

/// Copies an image file to the Wayland clipboard as PNG using `wl-copy`.
pub fn copy_image(path: &Path) -> Result<()> {
    let bytes = png_bytes(path)?;
    wl_copy(
        "image/png",
        &bytes,
        "wl-copy is needed to copy images (Ctrl+Shift+C copies the path)",
    )
}

/// Copies a file's URI to the Wayland clipboard as `text/uri-list` using `wl-copy`.
pub fn copy_file(path: &Path) -> Result<()> {
    let path = std::path::absolute(path)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    anyhow::ensure!(path.exists(), "{name} is no longer there");
    wl_copy(
        "text/uri-list",
        uri_list(&path).as_bytes(),
        "wl-copy is needed to copy files (Ctrl+Shift+C copies the path)",
    )
}

fn png_bytes(path: &Path) -> Result<Vec<u8>> {
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
    {
        return Ok(std::fs::read(path)?);
    }
    let reader = image::ImageReader::open(path)?.with_guessed_format()?;
    if reader.format().is_some_and(|f| f.reading_enabled()) {
        let mut decoder = reader.into_decoder()?;
        let orientation = decoder
            .orientation()
            .unwrap_or(image::metadata::Orientation::NoTransforms);
        let mut img = image::DynamicImage::from_decoder(decoder)?;
        img.apply_orientation(orientation);
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png)?;
        return Ok(out.into_inner());
    }
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-f", "image2pipe", "-vcodec", "png", "-"])
        .stdin(Stdio::null())
        .output()
        .context("ffmpeg")?;
    anyhow::ensure!(out.status.success(), "couldn't read image");
    Ok(out.stdout)
}

#[cfg(test)]
mod tests {
    use super::{ADOPT_WAIT, Plan, Spot, command, fallback, launch, launch_as, scope_name};
    use super::{split_exec, spot, words};
    use std::ffi::OsStr;
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn argv(id: &str, exec: &str, spot: Spot, path: &str) -> Option<Vec<String>> {
        let argv = command(id, exec, spot, Path::new(path))?;
        Some(argv.into_iter().map(|a| a.into_string().unwrap()).collect())
    }

    #[test]
    fn spots_are_numbers_for_the_right_file_types() {
        let at = |p: &str, loc: &str| spot(Path::new(p), loc);
        assert_eq!(at("/a.PDF", "p3"), Some(Spot::Page(3)));
        assert_eq!(at("/a.mp4", "01:30"), Some(Spot::Secs(90)));
        assert_eq!(at("/a.mp3", "75:00"), Some(Spot::Secs(4500)));
        assert_eq!(at("/a.rs", "L12"), Some(Spot::Line(12)));
        assert_eq!(at("/a.md", "L12"), Some(Spot::Line(12)));
        // Lines of extracted text aren't lines of the file, and a sheet may be named "p3".
        assert_eq!(at("/a.html", "L12"), None);
        assert_eq!(at("/a.xlsx", "p3"), None);
        assert_eq!(at("/a.pdf", "p3; rm -rf ~"), None);
        assert_eq!(at("/a.rs", "L-c"), None);
        assert_eq!(at("/a.mp4", "info"), None);
        assert_eq!(at("/a.mp4", "999999999999999999:00"), None);
    }

    #[test]
    fn jump_flags_follow_the_default_apps_exec_line() {
        let page = Spot::Page(3);
        assert_eq!(
            argv(
                "org.kde.okular.desktop",
                "okular %U",
                page,
                "/d/my \"a\" $x.pdf"
            )
            .unwrap(),
            ["okular", "-p", "3", "/d/my \"a\" $x.pdf"]
        );
        assert_eq!(
            argv(
                "org.kde.okular.desktop",
                "/usr/bin/flatpak run --branch=stable --command=okular --file-forwarding org.kde.okular @@u %U @@",
                page,
                "/d/a b.pdf"
            )
            .unwrap(),
            [
                "/usr/bin/flatpak",
                "run",
                "--branch=stable",
                "--command=okular",
                "--file-forwarding",
                "org.kde.okular",
                "-p",
                "3",
                "@@",
                "/d/a b.pdf",
                "@@"
            ]
        );
        // A wrapper script is known by its desktop id.
        assert_eq!(
            argv(
                "brave-origin.desktop",
                "/x/wrap.sh --flag %U",
                page,
                "/d/a #1.pdf"
            )
            .unwrap(),
            ["/x/wrap.sh", "--flag", "file:///d/a%20%231.pdf#page=3"]
        );
        assert_eq!(
            argv(
                "mpv.desktop",
                "mpv --player-operation-mode=pseudo-gui -- %U",
                Spot::Secs(90),
                "/v.mkv"
            )
            .unwrap(),
            [
                "mpv",
                "--player-operation-mode=pseudo-gui",
                "--start=90",
                "--",
                "/v.mkv"
            ]
        );
        assert_eq!(
            argv(
                "vlc.desktop",
                "/usr/bin/vlc --started-from-file %U",
                Spot::Secs(90),
                "/v.mkv"
            )
            .unwrap(),
            [
                "/usr/bin/vlc",
                "--started-from-file",
                "--start-time=90",
                "/v.mkv"
            ]
        );
        let line = Spot::Line(12);
        assert_eq!(
            argv("dev.zed.Zed.desktop", "/h/zed %U", line, "/c/a.rs").unwrap(),
            ["/h/zed", "/c/a.rs:12"]
        );
        assert_eq!(
            argv("org.kde.kwrite.desktop", "kwrite %U", line, "/c/a.rs").unwrap(),
            ["kwrite", "-l", "12", "/c/a.rs"]
        );
        assert_eq!(
            argv(
                "com.visualstudio.code.desktop",
                "flatpak run --command=code --file-forwarding com.visualstudio.code @@u %F @@",
                line,
                "/c/a.rs"
            )
            .unwrap(),
            [
                "flatpak",
                "run",
                "--command=code",
                "--file-forwarding",
                "com.visualstudio.code",
                "-g",
                "/c/a.rs:12"
            ]
        );
    }

    #[test]
    fn unknown_apps_are_left_to_xdg_open() {
        let line = Spot::Line(12);
        assert_eq!(
            argv("md.obsidian.Obsidian.desktop", "obsidian %U", line, "/a.md"),
            None
        );
        assert_eq!(argv("", "nano %f", line, "/a.rs"), None);
        assert_eq!(
            argv(
                "org.kde.dragonplayer.desktop",
                "dragon %u",
                Spot::Secs(9),
                "/a.mp4"
            ),
            None
        );
        // Right app, wrong kind of spot.
        assert_eq!(argv("mpv.desktop", "mpv %U", line, "/a.rs"), None);
        // No place for the file.
        assert_eq!(argv("kwrite.desktop", "kwrite", line, "/a.rs"), None);
        assert_eq!(
            argv(
                "org.mozilla.firefox.desktop",
                "flatpak run --command=firefox org.mozilla.firefox @@u %u @@",
                Spot::Page(2),
                "/a.pdf"
            ),
            None
        );
    }

    #[test]
    fn exec_lines_split_like_the_spec() {
        assert_eq!(
            split_exec(r#""/opt/My App/run"  --name="a \"b\"" %U"#),
            ["/opt/My App/run", r#"--name=a "b""#, "%U"]
        );
    }

    #[test]
    fn code_is_never_handed_to_its_type_handler() {
        let sh = std::path::Path::new("/d/install.sh");
        let argv = fallback(sh, true, Some("dev.zed.Zed.desktop".into())).unwrap();
        assert_eq!(argv, ["gtk-launch", "dev.zed.Zed", "/d/install.sh"]);
        assert_eq!(fallback(sh, true, Some("kitty-open.desktop".into())), None);
        assert_eq!(fallback(sh, true, None), None);
        assert_eq!(fallback(sh, false, None).unwrap()[0], "xdg-open");
    }

    #[test]
    fn the_footer_says_what_enter_will_do() {
        let at = |spot, code| words(&Plan::At(spot, Vec::new()), code);
        assert_eq!(at(Spot::Page(3), false), "Open at page 3");
        assert_eq!(at(Spot::Secs(750), false), "Play from 12:30");
        assert_eq!(at(Spot::Line(18), false), "Open at line 18");
        assert_eq!(
            at(Spot::Line(18), true),
            "Open in editor at line 18 · never runs"
        );
        assert_eq!(words(&Plan::Open(Vec::new()), false), "Open");
        assert_eq!(
            words(&Plan::Edit(Vec::new()), true),
            "Open in editor · never runs"
        );
        assert_eq!(words(&Plan::Reveal, true), "Show in folder");
    }

    #[test]
    fn scopes_name_the_app_without_breaking_the_unit_name() {
        assert_eq!(scope_name(None, "7"), "app-wheregemma-7.scope");
        assert_eq!(
            scope_name(Some("org.kde.foo-bar é"), "7"),
            r"app-wheregemma-org.kde.foo\x2dbar\x20\xc3\xa9-7.scope"
        );
        assert!(scope_name(Some(&"-".repeat(400)), "4194304").len() < 255);
    }

    /// Build in the toolbox, then run the test binary on the host with `--ignored`.
    #[test]
    #[ignore = "needs a systemd user session"]
    fn what_a_program_forks_at_once_is_outside_our_cgroup() {
        let file = std::env::temp_dir().join(format!("wg-fork-{}", std::process::id()));
        let _ = std::fs::remove_file(&file);
        // The child is forked first thing; `$0` is where its PID goes.
        let script = OsStr::new("sleep 30 & echo $! >\"$0\"; wait");
        let argv = [OsStr::new("sh"), OsStr::new("-c"), script, file.as_os_str()];
        // A `-` is escaped in the unit's name, which the cgroup's has to match.
        let asked = Instant::now();
        launch_as(&argv, Some("wg-test"), None).unwrap();
        let took = asked.elapsed();
        let child: i32 = (0..500)
            .find_map(|_| {
                std::thread::sleep(Duration::from_millis(10));
                std::fs::read_to_string(&file)
                    .ok()?
                    .strip_suffix('\n')?
                    .parse()
                    .ok()
            })
            .expect("the program never ran");
        // Long enough for a late move to have happened.
        std::thread::sleep(Duration::from_millis(500));
        let theirs = std::fs::read_to_string(format!("/proc/{child}/cgroup")).unwrap();
        let ours = std::fs::read_to_string("/proc/self/cgroup").unwrap();
        // SAFETY: only signals the `sleep` started above, which ends the shell and its scope.
        unsafe { libc::kill(child, libc::SIGKILL) };
        std::fs::remove_file(&file).unwrap();
        assert_ne!(theirs, ours, "left in our cgroup");
        assert!(theirs.contains(r"/app-wheregemma-wg\x2dtest-"), "{theirs}");
        assert!(took < ADOPT_WAIT, "the move wasn't seen: {took:?}");
    }

    #[test]
    fn a_missing_program_is_reported() {
        let err = launch(&["/nonexistent/wg-viewer"]).unwrap_err();
        assert_eq!(err.to_string(), "couldn't start wg-viewer");
    }

    #[test]
    fn png_bytes_passes_through_png_and_transcodes_jpeg() {
        let dir = std::env::temp_dir().join(format!("wg-png-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw_png = dir.join("a.png");
        let mut png_buf = Vec::new();
        image::RgbImage::new(2, 2)
            .write_to(
                &mut std::io::Cursor::new(&mut png_buf),
                image::ImageFormat::Png,
            )
            .unwrap();
        std::fs::write(&raw_png, &png_buf).unwrap();
        assert_eq!(super::png_bytes(&raw_png).unwrap(), png_buf);

        let raw_jpg = dir.join("b.jpg");
        let mut jpg_buf = Vec::new();
        image::RgbImage::new(3, 2)
            .write_to(
                &mut std::io::Cursor::new(&mut jpg_buf),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        std::fs::write(&raw_jpg, &jpg_buf).unwrap();
        let converted = super::png_bytes(&raw_jpg).unwrap();
        assert!(converted.starts_with(b"\x89PNG\r\n\x1a\n"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn uri_list_formats_crlf_and_escapes_special_chars() {
        assert_eq!(
            super::uri_list(Path::new("/home/u/My Docs/report #1.pdf")),
            "file:///home/u/My%20Docs/report%20%231.pdf\r\n"
        );
    }

    #[test]
    fn editor_argv_builds_native_and_flatpak_dir_launches() {
        let dir = Path::new("/home/u/code/my repo");
        assert_eq!(
            super::editor_argv("dev.zed.Zed.desktop", "/usr/bin/zed %U", dir),
            Some((
                "Zed".into(),
                vec!["/usr/bin/zed".into(), "/home/u/code/my repo".into()]
            ))
        );
        assert_eq!(
            super::editor_argv(
                "com.visualstudio.code.desktop",
                "/usr/bin/flatpak run --branch=stable --command=code --file-forwarding com.visualstudio.code @@u %F @@",
                dir
            ),
            Some((
                "VS Code".into(),
                vec![
                    "/usr/bin/flatpak".into(),
                    "run".into(),
                    "--branch=stable".into(),
                    "--command=code".into(),
                    "--file-forwarding".into(),
                    "com.visualstudio.code".into(),
                    "@@".into(),
                    "/home/u/code/my repo".into(),
                    "@@".into(),
                ]
            ))
        );
        assert_eq!(
            super::editor_argv("", "/usr/bin/cursor", dir),
            Some((
                "Cursor".into(),
                vec!["/usr/bin/cursor".into(), "/home/u/code/my repo".into()]
            ))
        );
        assert_eq!(
            super::editor_argv("org.kde.kwrite.desktop", "kwrite %U", dir),
            None
        );
    }
}
