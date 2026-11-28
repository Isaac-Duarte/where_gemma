//! where-gemma: find files by meaning with EmbeddingGemma 2 on lily.
//!
//! `where-gemma`            open the launcher (or toggle it if already running)
//! `where-gemma index`      bring the index up to date once, then exit
//! `where-gemma search Q`   print results for Q (prefix `code:` for the code index)
//! `where-gemma eval DIR`   index DIR/corpus in a scratch DB and score DIR/queries.tsv

mod embed;
mod eval;
mod extract;
mod indexer;
mod launcher;
mod store;

use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use anyhow::{Context as _, Result};

use embed::Embedder;
use indexer::Progress;
use store::{Hit, Store};

const RESULTS: usize = 40;

pub struct Core {
    pub store: Arc<Store>,
    pub embedder: Embedder,
    pub progress: Arc<Progress>,
}

impl Core {
    fn open(db: &Path) -> Result<Self> {
        let data = data_dir();
        std::fs::create_dir_all(db.parent().unwrap_or(&data))?;
        let model = std::env::var_os("WHERE_GEMMA_MODEL")
            .map(PathBuf::from)
            .unwrap_or_else(|| data.join("embeddinggemma-2-BF16.gguf"));
        anyhow::ensure!(
            model.exists(),
            "no model at {} (set WHERE_GEMMA_MODEL or link an EmbeddingGemma 2 GGUF there)",
            model.display()
        );
        Ok(Self {
            store: Arc::new(Store::open(db)?),
            embedder: Embedder::spawn(model),
            progress: Arc::default(),
        })
    }

    /// `code:` searches the code index; everything else searches documents.
    pub fn search(&self, query: &str) -> Result<Vec<Hit>> {
        let (code, q) = match query.strip_prefix("code:") {
            Some(rest) => (true, rest.trim()),
            None => (false, query.trim()),
        };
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
                &indexer::roots(),
                &core.progress,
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
        None => gui()?,
        Some(_) => {
            eprintln!("usage: where-gemma [index | search QUERY | eval [DIR]]");
            std::process::exit(2);
        }
    }
    Ok(())
}

fn gui() -> Result<()> {
    let sock = socket_path();
    // Already running: ask that instance to toggle its launcher (bind this to a KDE shortcut).
    if let Ok(mut s) = UnixStream::connect(&sock) {
        s.write_all(b"toggle")?;
        return Ok(());
    }
    let _ = std::fs::remove_file(&sock);
    let listener =
        UnixListener::bind(&sock).with_context(|| format!("binding {}", sock.display()))?;
    let (toggles_tx, toggles) = async_channel::unbounded::<()>();
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let mut buf = [0u8; 16];
            if conn.read(&mut buf).is_ok_and(|n| &buf[..n] == b"toggle")
                && toggles_tx.send_blocking(()).is_err()
            {
                break;
            }
        }
    });

    let core = Arc::new(Core::open(&data_dir().join("index.db"))?);
    indexer::start(
        core.store.clone(),
        core.embedder.clone(),
        core.progress.clone(),
    );

    gpui_kit::application().run(move |cx| {
        gpui_kit::init(cx);
        gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
        launcher::style_theme(cx);
        launcher::init(cx);
        launcher::toggle(core.clone(), cx);
        cx.spawn(async move |cx| {
            while toggles.recv().await.is_ok() {
                let core = core.clone();
                cx.update(|cx| launcher::toggle(core, cx));
            }
        })
        .detach();
    });
    Ok(())
}
