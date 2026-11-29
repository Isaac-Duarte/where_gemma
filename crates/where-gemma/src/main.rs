//! where-gemma: find files by meaning with EmbeddingGemma 2 on lily.
//!
//! `where-gemma`              toggle the launcher (starting the app if it isn't running)
//! `where-gemma daemon`       run resident (indexer, tray, shortcut) without opening the launcher
//! `where-gemma find Q`       open the launcher with Q typed in
//! `where-gemma similar FILE` open the launcher with files similar to FILE
//! `where-gemma index`      bring the index up to date once, then exit
//! `where-gemma search Q`   print results for Q (`code:`, `images:`, `audio:`, `video:` or `c:`, `i:`, `a:`, `v:` narrow it;
//!                            `programs:` or `p:` lists installed apps; `cb:`/`clip:` searches clipboard history;
//!                            `recent:` lists files lately opened or changed; `=`, `calc:`, `repo:`, `bm:` or plugin
//!                            prefixes query plugins)
//! `where-gemma clipboard clear` clear saved clipboard history
//! `where-gemma eval DIR`   index DIR/corpus in a scratch DB and score DIR/queries.tsv

mod app;
mod clipboard;
mod config;
mod desktop;
mod history;
mod index;
mod plugins;
mod ui;

use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result};

use app::{Cmd, Core, no_model};
use config::data_dir;
use desktop::{apps, shortcut, tray, upower};
use index::control;
use index::store::Scope;
use index::{eval, indexer};
use ui::{launcher, menu, settings_window, theme};

fn socket_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("where-gemma.sock")
}

/// glibc raises its mmap and trim thresholds to the largest block freed (up to 32 and 64 MB)
/// and then keeps that much free at the top of each arena, one per busy thread: close to 1 GB
/// of an idle daemon. Setting a threshold stops that.
fn pin_malloc_thresholds() {
    // SAFETY: sets an allocator parameter. 128 KiB is the value glibc starts from.
    unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024) };
}

fn main() -> Result<()> {
    pin_malloc_thresholds();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("index") => {
            let core = Core::open(&data_dir().join("index.db"))?;
            core.adopt_model()?;
            core.control.set_effort(config::get().effort());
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
        Some("search") => search(&args[1..].join(" "))?,
        None => gui(Some(Cmd::Toggle))?,
        Some("daemon") => gui(None)?,
        Some("find") => gui(Some(Cmd::Find(args[1..].join(" "))))?,
        Some("similar") if args.len() == 2 => {
            let path = std::path::absolute(&args[1])?;
            anyhow::ensure!(path.is_file(), "{} isn't a file", path.display());
            gui(Some(Cmd::Similar(path)))?
        }
        Some("clipboard")
            if args.get(1).map(String::as_str) == Some("clear") && args.len() == 2 =>
        {
            let core = Core::open_any(&data_dir().join("index.db"))?;
            let removed = core.clipboard.clear(&core.clipboard.conn()?, true)?;
            println!("cleared {removed} clipboard entries");
        }
        Some(_) => {
            eprintln!(
                "usage: where-gemma [daemon | find QUERY | similar FILE | index | search QUERY | clipboard clear | eval [DIR]]"
            );
            std::process::exit(2);
        }
    }
    Ok(())
}

fn search(query: &str) -> Result<()> {
    // Programs and plugins need neither the model nor the index.
    if let Some((Scope::Programs, words)) = Scope::split(query) {
        for app in apps::find(&apps::scan(), words, true).0 {
            println!("{}  {}", app.name, app.file.display());
        }
        return Ok(());
    }
    if let Some((Scope::Clipboard, words)) = Scope::split(query) {
        let core = Core::open_any(&data_dir().join("index.db"))?;
        let hits = if words.trim().is_empty() || core.model_missing {
            core.quick_clipboard(query)?
        } else {
            core.search_clipboard(query)?
        };
        for hit in hits {
            println!(
                "{:.3}  {}\t{}",
                hit.score,
                hit.kind.label(),
                clipboard::clip_title(&hit)
            );
        }
        return Ok(());
    }
    // Neither needs the model.
    if let Some((Scope::Recent, _)) = Scope::split(query) {
        let core = Core::open_any(&data_dir().join("index.db"))?;
        for hit in core.search(query)? {
            println!("{}", hit.path.display());
        }
        return Ok(());
    }
    let plugins = plugins::Registry::new();
    if let Some((scope, rest)) = plugins.split_prefix(query) {
        plugins.load(&scope.id);
        let mut hits = plugins.query_builtins(Some(&scope.id), rest);
        hits.extend(plugins.query_external(Some(&scope.id), rest));
        hits.sort_by_key(|h| std::cmp::Reverse(h.item.priority));
        for hit in hits {
            println!("{}\t{}", hit.item.title, hit.item.subtitle);
        }
        return Ok(());
    }
    let core = Core::open(&data_dir().join("index.db"))?;
    for hit in core.search(query)? {
        println!("{:.3}  {}  {}", hit.score, hit.path.display(), hit.loc);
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

    let core = Arc::new(Core::open_any(&data_dir().join("index.db"))?);
    core.adopt_model()?;
    core.control.set_effort(config::get().effort());
    core.control.set_limits(config::get().limits());
    core.control.set_schedule(config::get().schedule());
    control::keep_time(core.control.clone());
    core.control.set_first_run(core.store.chunk_count() == 0);
    upower::watch(core.control.clone());
    if core.model_missing {
        eprintln!("where-gemma: {}", no_model());
    } else {
        indexer::start(
            core.store.clone(),
            core.embedder.clone(),
            core.control.clone(),
        );
    }
    if config::get().clipboard_history() {
        clipboard::watch::start(
            core.clipboard.clone(),
            core.embedder.clone(),
            core.control.clone(),
        );
    }
    tray::spawn(core.clone(), tx.clone());
    shortcut::spawn(tx);

    gpui_kit::application()
        .with_assets(theme::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            // Stay resident when the launcher closes; Linux defaults to quitting on the last window.
            cx.set_quit_mode(gpui_kit::QuitMode::Explicit);
            theme::init(cx);
            launcher::init(cx);
            menu::init(cx);
            settings_window::init(cx);
            if let Some(cmd) = req {
                handle(core.clone(), cmd, cx);
            }
            let reaper = core.clone();
            cx.spawn(async move |cx| {
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(30))
                        .await;
                    reaper.plugins.reap_idle();
                }
            })
            .detach();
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
    if !matches!(cmd, Cmd::Menu(..)) {
        menu::close(cx);
    }
    match cmd {
        Cmd::Toggle => launcher::toggle(core, cx),
        Cmd::Show => launcher::show(core, cx),
        Cmd::Find(q) => launcher::find(core, q, cx),
        Cmd::Similar(p) => launcher::similar(core, p, cx),
        Cmd::Menu(x, y) => menu::toggle(core, (x, y), cx),
        Cmd::Quit => cx.quit(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_large_free_does_not_raise_the_malloc_thresholds() {
        super::pin_malloc_thresholds();
        // Unpinned, freeing this would keep anything smaller in an arena from then on.
        drop(std::hint::black_box(vec![1u8; 16 << 20]));
        let block = std::hint::black_box(vec![1u8; 8 << 20]);
        // SAFETY: glibc keeps a chunk's size word just before it; bit 1 marks a mapped chunk.
        let size = unsafe { block.as_ptr().cast::<usize>().sub(1).read() };
        assert!(size & 2 != 0, "an 8 MiB block came from an arena");
    }
}
