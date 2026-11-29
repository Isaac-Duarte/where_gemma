//! Watches the Wayland clipboard via `wl-paste --watch` and embeds new copies in the background.

use std::io::{BufRead as _, BufReader, Read as _};
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::index::control::Control;
use crate::index::embed::{self, Embedder, Modality, Unavailable};
use crate::index::extract;

use super::embed_pending;
use super::store::{ClipboardStore, MAX_IMAGE_BYTES};

const DEBOUNCE: Duration = Duration::from_millis(60);
const SENSITIVE_HOLD: Duration = Duration::from_millis(250);
const RETRY_WAIT: Duration = Duration::from_secs(30);
const PASTE_TIMEOUT: Duration = Duration::from_secs(2);
const TYPES_MAX_BYTES: usize = 64 * 1024;

const IMAGE_MIMES: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/bmp",
    "image/tiff",
];
const FILE_MIMES: [&str; 3] = [
    "text/uri-list",
    "x-special/gnome-copied-files",
    "application/x-kde-cutselection",
];
const TEXT_MIMES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "STRING",
    "TEXT",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MimeChoice {
    Image(String),
    Text(String),
}

/// Decides how to store a clipboard selection from the MIME types offered by the owner.
pub fn choose_mime(types: &[String]) -> Option<MimeChoice> {
    let normalized: Vec<String> = types
        .iter()
        .map(|t| t.trim().to_ascii_lowercase())
        .collect();
    if normalized.iter().any(|t| {
        t.contains("passwordmanagerhint")
            || t.contains("sensitive")
            || t.contains("concealed")
            || t == "x-kde-klipper-hint"
    }) {
        return None;
    }
    for want in IMAGE_MIMES {
        if let Some(pos) = normalized.iter().position(|t| t == want) {
            return Some(MimeChoice::Image(types[pos].trim().to_string()));
        }
    }
    if normalized.iter().any(|t| FILE_MIMES.iter().any(|f| t == f)) {
        return None;
    }
    for want in TEXT_MIMES {
        let w = want.to_ascii_lowercase();
        if let Some(pos) = normalized.iter().position(|t| t == &w) {
            return Some(MimeChoice::Text(types[pos].trim().to_string()));
        }
    }
    None
}

enum WatchEvent {
    Changed,
    Sensitive,
}

pub fn start(store: Arc<ClipboardStore>, embedder: Embedder, control: Arc<Control>) {
    if !extract::on_path("wl-paste") {
        eprintln!("where-gemma: wl-paste not found; clipboard history disabled");
        return;
    }

    let (tx, rx) = mpsc::channel::<WatchEvent>();
    for kind in ["text", "image"] {
        let tx = tx.clone();
        std::thread::Builder::new()
            .name(format!("clip-watch-{kind}"))
            .spawn(move || watch_loop(kind, &tx))
            .expect("spawn clipboard watcher thread");
    }

    let (embed_tx, embed_rx) = mpsc::channel::<()>();
    // Kick once at startup so any items captured before a prior restart get embedded on AC.
    let _ = embed_tx.send(());
    control.wake_on_change(embed_tx.clone());

    let cap_store = store.clone();
    std::thread::Builder::new()
        .name("clip-capture".into())
        .spawn(move || capture_loop(rx, &cap_store, &embed_tx))
        .expect("spawn clipboard capture thread");

    std::thread::Builder::new()
        .name("clip-embed".into())
        .spawn(move || embed_loop(embed_rx, &store, &embedder, &control))
        .expect("spawn clipboard embedder thread");
}

fn watch_loop(kind: &str, tx: &mpsc::Sender<WatchEvent>) {
    let mut backoff = Duration::from_secs(5);
    loop {
        let started = Instant::now();
        let mut cmd = Command::new("wl-paste");
        cmd.args([
            "--type",
            kind,
            "--watch",
            "sh",
            "-c",
            "printf '%s\n' \"${CLIPBOARD_STATE:-data}\"",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        // SAFETY: `prctl(PR_SET_PDEATHSIG, SIGTERM)` is async-signal-safe and tears down the
        // helper child when the daemon process exits or restarts.
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        match cmd.spawn() {
            Ok(mut child) => {
                if let Some(stdout) = child.stdout.take() {
                    let reader = BufReader::new(stdout);
                    for line in reader.lines().map_while(Result::ok) {
                        let ev = match line.trim() {
                            "data" => WatchEvent::Changed,
                            "sensitive" => WatchEvent::Sensitive,
                            _ => continue,
                        };
                        if tx.send(ev).is_err() {
                            let _ = child.kill();
                            let _ = child.wait();
                            return;
                        }
                    }
                }
                let _ = child.wait();
                if started.elapsed() > Duration::from_secs(60) {
                    backoff = Duration::from_secs(5);
                }
            }
            Err(e) => eprintln!("where-gemma: wl-paste --type {kind} --watch failed: {e}"),
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
}

fn capture_loop(
    rx: mpsc::Receiver<WatchEvent>,
    store: &ClipboardStore,
    embed_tx: &mpsc::Sender<()>,
) {
    let mut conn = match store.conn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("where-gemma: clipboard DB unavailable: {e:#}");
            return;
        }
    };
    let mut sensitive_until: Option<Instant> = None;

    while let Ok(first) = rx.recv() {
        if matches!(first, WatchEvent::Sensitive) {
            sensitive_until = Some(Instant::now() + SENSITIVE_HOLD);
            continue;
        }
        if sensitive_until.is_some_and(|until| Instant::now() < until) {
            continue;
        }

        // Coalesce rapid text + image watcher notifications from one selection change.
        let deadline = Instant::now() + DEBOUNCE;
        let mut suppressed = false;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(left) {
                Ok(WatchEvent::Changed) => {}
                Ok(WatchEvent::Sensitive) => {
                    sensitive_until = Some(Instant::now() + SENSITIVE_HOLD);
                    suppressed = true;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
        if suppressed {
            continue;
        }

        match capture_once(&conn, store) {
            Ok(true) => {
                let _ = embed_tx.send(());
            }
            Ok(false) => {}
            Err(e) => {
                eprintln!("where-gemma: clipboard capture failed: {e:#}");
                if let Ok(fresh) = store.conn() {
                    conn = fresh;
                }
            }
        }
    }
}

fn capture_once(conn: &rusqlite::Connection, store: &ClipboardStore) -> anyhow::Result<bool> {
    let Some(types_raw) = run_wl_paste(&["--list-types"], TYPES_MAX_BYTES) else {
        return Ok(false);
    };
    let types: Vec<String> = String::from_utf8_lossy(&types_raw)
        .lines()
        .map(str::to_string)
        .collect();
    let Some(choice) = choose_mime(&types) else {
        return Ok(false);
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);

    match choice {
        MimeChoice::Text(mime) => {
            let Some(bytes) = run_wl_paste(&["--no-newline", "--type", &mime], MAX_IMAGE_BYTES)
            else {
                return Ok(false);
            };
            let text = String::from_utf8_lossy(&bytes);
            Ok(store
                .put_text(conn, &text, now)?
                .is_some_and(|(_, needs_embed)| needs_embed))
        }
        MimeChoice::Image(mime) => {
            let Some(bytes) = run_wl_paste(&["--type", &mime], MAX_IMAGE_BYTES) else {
                return Ok(false);
            };
            Ok(store
                .put_image(conn, &bytes, now)?
                .is_some_and(|(_, needs_embed)| needs_embed))
        }
    }
}

fn run_wl_paste(args: &[&str], max_bytes: usize) -> Option<Vec<u8>> {
    let mut cmd = Command::new("wl-paste");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = cmd.spawn().ok()?;
    let group = child.id() as libc::pid_t;
    let (done, finished) = mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        let late = finished.recv_timeout(PASTE_TIMEOUT) == Err(mpsc::RecvTimeoutError::Timeout);
        if late {
            // SAFETY: tears down a hung `wl-paste` process group if the selection owner stalls.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        late
    });
    let mut buf = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        let cap = (max_bytes + 1) as u64;
        let _ = stdout.take(cap).read_to_end(&mut buf);
    }
    let status = child.wait().ok();
    drop(done);
    let timed_out = watchdog.join().unwrap_or(false);
    let ok = status.is_some_and(|s| s.success());
    (!timed_out && ok && buf.len() <= max_bytes).then_some(buf)
}

fn embed_loop(
    rx: mpsc::Receiver<()>,
    store: &ClipboardStore,
    embedder: &Embedder,
    control: &Control,
) {
    let Ok(_conn) = store.conn() else {
        return;
    };
    let bg = embedder.background(|_| {});
    let mut waiting = false;
    loop {
        let got = if waiting {
            rx.recv_timeout(RETRY_WAIT)
        } else {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };
        if matches!(got, Err(mpsc::RecvTimeoutError::Disconnected)) {
            break;
        }
        while rx.try_recv().is_ok() {}

        let st = control.status();
        if !st.mode.runs() {
            waiting = false;
            continue;
        }
        let include_images = !st.power.on_battery && embed::supports(Modality::Image);
        match embed_pending(store, &bg, include_images, 32) {
            Ok(n) => {
                if n > 0 {
                    bg.release();
                }
                if n == 32 {
                    continue;
                }
                waiting = false;
            }
            Err(e) if e.is::<Unavailable>() => {
                bg.release();
                waiting = true;
            }
            Err(e) => {
                eprintln!("where-gemma: clipboard embed failed: {e:#}");
                waiting = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MimeChoice, choose_mime};

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn choose_mime_respects_sensitive_images_file_uris_and_plain_text() {
        // Password manager hints reject the whole selection.
        assert_eq!(
            choose_mime(&list(&["text/plain", "x-kde-passwordManagerHint"])),
            None
        );
        assert_eq!(
            choose_mime(&list(&["x-kde-klipper-hint", "text/plain;charset=utf-8"])),
            None
        );

        // Browser "Copy Image" carries HTML alongside PNG; image wins.
        assert_eq!(
            choose_mime(&list(&["text/html", "image/png"])),
            Some(MimeChoice::Image("image/png".into()))
        );

        // File copies (`text/uri-list` + plain paths) are skipped.
        assert_eq!(
            choose_mime(&list(&["text/uri-list", "text/plain;charset=utf-8"])),
            None
        );
        assert_eq!(
            choose_mime(&list(&["x-special/gnome-copied-files", "UTF8_STRING"])),
            None
        );

        // Plain UTF-8 text is preferred over HTML.
        assert_eq!(
            choose_mime(&list(&[
                "text/html",
                "text/plain",
                "text/plain;charset=utf-8"
            ])),
            Some(MimeChoice::Text("text/plain;charset=utf-8".into()))
        );

        // Unknown binary formats without text or image are ignored.
        assert_eq!(choose_mime(&list(&["application/octet-stream"])), None);
    }
}
