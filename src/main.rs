//! where-gemma: find files by meaning with EmbeddingGemma 2 on lily.
//!
//! `where-gemma`              toggle the launcher (starting the app if it isn't running)
//! `where-gemma daemon`       run resident (indexer, tray, shortcut) without opening the launcher
//! `where-gemma find Q`       open the launcher with Q typed in
//! `where-gemma similar FILE` open the launcher with files similar to FILE
//! `where-gemma index`      bring the index up to date once, then exit
//! `where-gemma search Q`   print results for Q (prefix `code:` for the code index)
//! `where-gemma eval DIR`   index DIR/corpus in a scratch DB and score DIR/queries.tsv

mod config;
mod embed;
mod eval;
mod extract;
mod indexer;
mod launcher;
mod power;
mod shortcut;
mod store;
mod tray;

use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use anyhow::{Context as _, Result};

use embed::Embedder;
use indexer::Control;
use power::Mode;
use store::{Hit, Store};

const RESULTS: usize = 40;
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
    Quit,
}

impl Cmd {
    /// The socket wire form: `toggle`, `find <query>`, `similar <path>`.
    fn parse(msg: &str) -> Option<Self> {
        match msg.split_once(' ') {
            None if msg == "toggle" => Some(Self::Toggle),
            Some(("find", q)) => Some(Self::Find(q.to_string())),
            Some(("similar", p)) => Some(Self::Similar(PathBuf::from(p))),
            _ => None,
        }
    }

    fn to_msg(&self) -> String {
        match self {
            Self::Find(q) => format!("find {q}"),
            Self::Similar(p) => format!("similar {}", p.display()),
            _ => "toggle".into(),
        }
    }
}

pub struct Core {
    pub store: Arc<Store>,
    pub embedder: Embedder,
    pub control: Arc<Control>,
}

impl Core {
    fn open(db: &Path) -> Result<Self> {
        let data = data_dir();
        std::fs::create_dir_all(db.parent().unwrap_or(&data))?;
        let model = config::get().model(&data);
        anyhow::ensure!(
            model.exists(),
            "no model at {} (set `model` in {}, WHERE_GEMMA_MODEL, or link an EmbeddingGemma 2 GGUF there)",
            model.display(),
            config::path().display()
        );
        Ok(Self {
            store: Arc::new(Store::open(db)?),
            embedder: Embedder::spawn(model),
            control: Arc::default(),
        })
    }

    /// One line for the tray and the launcher: the indexing mode, then progress.
    pub fn status_line(&self) -> String {
        let s = self.control.status();
        if s.waiting && matches!(s.mode, Mode::Full | Mode::Light) {
            return "Waiting for GPU memory".into();
        }
        let mode = match s.mode {
            Mode::Full => "Full".to_string(),
            Mode::Light if s.power.on_battery => "Light on battery".into(),
            Mode::Light => "Light (power saver)".into(),
            Mode::LowPaused => format!("Paused on battery ({:.0}%)", s.power.percent),
            Mode::UserPaused => "Paused".into(),
        };
        if s.done < s.total {
            format!("{mode} · indexing {} / {}", s.done, s.total)
        } else {
            format!("{mode} · {} passages", self.store.chunk_count())
        }
    }

    /// Name and keyword matches, without the model.
    pub fn quick(&self, query: &str) -> Result<Vec<Hit>> {
        let (code, q) = parse_query(query);
        let q: String = q.chars().take(2000).collect();
        self.store.quick(&self.store.conn()?, &q, code, RESULTS)
    }

    pub fn search(&self, query: &str) -> Result<Vec<Hit>> {
        let (code, q) = parse_query(query);
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let q: String = q.chars().take(2000).collect();
        let v = self
            .embedder
            .embed(vec![embed::query_prompt(&q, code)])?
            .remove(0);
        self.store
            .search(&self.store.conn()?, &v, &q, code, None, RESULTS)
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
        // Media isn't code: an image or clip searches the document index.
        self.store.search(
            &self.store.conn()?,
            &v,
            "",
            extract::is_code(path),
            Some(path),
            RESULTS,
        )
    }
}

/// `code:` searches the code index; everything else searches documents.
pub fn parse_query(query: &str) -> (bool, &str) {
    match query.strip_prefix("code:") {
        Some(rest) => (true, rest.trim()),
        None => (false, query.trim()),
    }
}

fn data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share")
        })
        .join("where-gemma")
}

fn socket_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("where-gemma.sock")
}

pub fn open(path: &Path) -> Result<()> {
    // shortcut: xdg-open ignores the page/line; pass `loc` to okular/editors when we add per-app openers.
    Command::new("xdg-open")
        .arg(path)
        .spawn()
        .context("xdg-open")?;
    Ok(())
}

/// Shows the file selected in Dolphin (or any FileManager1 implementation).
pub fn reveal(path: &Path) -> Result<()> {
    let uri: String = path
        .to_string_lossy()
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    Command::new("dbus-send")
        .args([
            "--session",
            "--dest=org.freedesktop.FileManager1",
            "--type=method_call",
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1.ShowItems",
            &format!("array:string:file://{uri}"),
            "string:",
        ])
        .spawn()
        .context("dbus-send")?;
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("index") => {
            let core = Core::open(&data_dir().join("index.db"))?;
            indexer::run(
                &core.store,
                &core.embedder,
                &config::get().roots(),
                &core.control,
                false,
            )?;
            println!("{} passages indexed", core.store.chunk_count());
        }
        Some("eval") => eval::run(Path::new(args.get(1).map_or("evals", String::as_str)))?,
        Some("search") => {
            let core = Core::open(&data_dir().join("index.db"))?;
            for hit in core.search(&args[1..].join(" "))? {
                println!("{:.3}  {}  {}", hit.score, hit.path.display(), hit.loc);
            }
        }
        None => gui(Some(Cmd::Toggle))?,
        Some("daemon") => gui(None)?,
        Some("find") => gui(Some(Cmd::Find(args[1..].join(" "))))?,
        Some("similar") if args.len() == 2 => {
            let path = std::path::absolute(&args[1])?;
            anyhow::ensure!(path.is_file(), "{} isn't a file", path.display());
            gui(Some(Cmd::Similar(path)))?
        }
        Some(_) => {
            eprintln!(
                "usage: where-gemma [daemon | find QUERY | similar FILE | index | search QUERY | eval [DIR]]"
            );
            std::process::exit(2);
        }
    }
    Ok(())
}

/// Hands `req` to the running instance, or becomes it. `None` (daemon) starts resident with no
/// window.
fn gui(req: Option<Cmd>) -> Result<()> {
    let sock = socket_path();
    if let Ok(mut s) = UnixStream::connect(&sock) {
        match req {
            Some(cmd) => s.write_all(cmd.to_msg().as_bytes())?,
            None => eprintln!("where-gemma: already running"),
        }
        return Ok(());
    }
    let _ = std::fs::remove_file(&sock);
    let listener =
        UnixListener::bind(&sock).with_context(|| format!("binding {}", sock.display()))?;
    let (tx, requests) = async_channel::unbounded::<Cmd>();
    let socket_tx = tx.clone();
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let mut msg = String::new();
            let _ = (&mut conn).take(4096).read_to_string(&mut msg);
            if let Some(cmd) = Cmd::parse(&msg)
                && socket_tx.send_blocking(cmd).is_err()
            {
                break;
            }
        }
    });

    let core = Arc::new(Core::open(&data_dir().join("index.db"))?);
    power::watch(core.control.clone());
    indexer::start(
        core.store.clone(),
        core.embedder.clone(),
        core.control.clone(),
    );
    tray::spawn(core.clone(), tx.clone());
    shortcut::spawn(tx);

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            // Stay resident when the launcher closes; Linux defaults to quitting on the last window.
            cx.set_quit_mode(gpui_kit::QuitMode::Explicit);
            gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
            launcher::style_theme(cx);
            launcher::init(cx);
            if let Some(cmd) = req {
                handle(core.clone(), cmd, cx);
            }
            cx.spawn(async move |cx| {
                while let Ok(cmd) = requests.recv().await {
                    let core = core.clone();
                    cx.update(|cx| handle(core, cmd, cx));
                }
            })
            .detach();
        });
    Ok(())
}

fn handle(core: Arc<Core>, cmd: Cmd, cx: &mut gpui_kit::App) {
    match cmd {
        Cmd::Toggle => launcher::toggle(core, cx),
        Cmd::Show => launcher::show(core, cx),
        Cmd::Find(q) => launcher::find(core, q, cx),
        Cmd::Similar(p) => launcher::similar(core, p, cx),
        Cmd::Quit => cx.quit(),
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
}
