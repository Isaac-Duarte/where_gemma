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
mod desktop;
mod index;
mod ui;

use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};

use config::power::{self, Mode};
use config::schedule;
use desktop::{shortcut, tray};
use index::embed::{self, Embedder};
use index::indexer::{self, Control};
use index::store::{Hit, Quick, Store};
use index::{eval, extract};
use ui::{launcher, menu, settings_window, theme};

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
    /// Toggle the tray menu at the tray host's click position.
    Menu(i32, i32),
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
    /// There was no model file at start: nothing is embedded until a restart finds one.
    pub model_missing: bool,
}

/// The model the configuration asks for.
pub fn model_path() -> PathBuf {
    config::get().model(&data_dir())
}

/// What to say when there is no model file.
fn no_model() -> String {
    format!(
        "no model at {} (set `model` in {}, WHERE_GEMMA_MODEL, or link an EmbeddingGemma 2 GGUF there)",
        model_path().display(),
        config::path().display()
    )
}

/// Starts the app over in this process, to load a model just chosen. Returns only on failure.
pub fn restart() -> std::io::Error {
    match std::env::current_exe() {
        Ok(exe) => std::process::Command::new(exe).arg("daemon").exec(),
        Err(e) => e,
    }
}

impl Core {
    /// For the command line, which can do nothing without the model.
    fn open(db: &Path) -> Result<Self> {
        let core = Self::open_any(db)?;
        anyhow::ensure!(!core.model_missing, no_model());
        Ok(core)
    }

    /// For the app, which can still search names without the model.
    fn open_any(db: &Path) -> Result<Self> {
        std::fs::create_dir_all(db.parent().unwrap_or(&data_dir()))?;
        let model = model_path();
        Ok(Self {
            store: Arc::new(Store::open(db)?),
            model_missing: !model.exists(),
            embedder: Embedder::spawn(model),
            control: Arc::default(),
        })
    }

    /// One line for the tray and the launcher: the indexing mode, then progress and time left.
    pub fn status_line(&self) -> String {
        if self.model_missing {
            return "Model file missing".into();
        }
        let s = self.control.status();
        if s.waiting && s.mode.runs() {
            return "Waiting for GPU memory".into();
        }
        let mode = match s.mode {
            Mode::Full => "Full".to_string(),
            Mode::Light if s.power.on_battery => "Light on battery".into(),
            Mode::Light => "Light (power saver)".into(),
            Mode::LowPaused => format!("Paused on battery ({:.0}%)", s.power.percent),
            Mode::Unplugged => format!("Paused until plugged in ({:.0}%)", s.power.percent),
            Mode::ScheduledOff => {
                let until = s.scheduled.map(|b| schedule::clock(b.until));
                format!("Off until {} (schedule)", until.unwrap_or_default())
            }
            Mode::UserPaused => "Paused".into(),
            Mode::Snoozed => {
                let until = s.snoozed.map(schedule::clock);
                format!("Snoozed until {}", until.unwrap_or_default())
            }
        };
        if s.done < s.total {
            let count = format!("{} / {}", thousands(s.done), thousands(s.total));
            let mut line = match s.mode {
                Mode::Full => format!("Indexing {count}"),
                _ => format!("{mode} · indexing {count}"),
            };
            if s.progress().is_some() {
                let left = s.eta.map_or_else(|| "estimating…".into(), time_left);
                line = format!("{line} · {left}");
            }
            line
        } else {
            format!("{mode} · {} passages", self.store.chunk_count())
        }
    }

    /// What the schedule is doing, where the status line doesn't say.
    pub fn schedule_note(&self) -> Option<String> {
        let s = self.control.status();
        let block = s.scheduled?;
        let until = schedule::clock(block.until);
        match block.effort {
            _ if block.overridden => Some(format!("Schedule overridden until {until}")),
            Some(effort) => Some(format!("Schedule: {} effort until {until}", effort.name())),
            None if s.mode != Mode::ScheduledOff => Some(format!("Schedule: off until {until}")),
            None => None,
        }
    }

    /// Name and keyword matches, without the model.
    pub fn quick(&self, query: &str) -> Result<Quick> {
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
        // Search the index the example itself would be in.
        self.store.search(
            &self.store.conn()?,
            &v,
            "",
            extract::in_code_index(path),
            Some(path),
            RESULTS,
        )
    }
}

/// `33796` as `33,796`.
pub fn thousands(n: usize) -> String {
    let mut s = n.to_string();
    for i in (1..=s.len().saturating_sub(3)).rev().step_by(3) {
        s.insert(i, ',');
    }
    s
}

/// Rounded coarsely, so the estimate holds still and doesn't promise more than it knows.
pub fn time_left(left: Duration) -> String {
    let min = left.as_secs_f64() / 60.;
    if min < 1. {
        "less than a minute left".into()
    } else if min < 10. {
        format!("about {min:.0} min left")
    } else if min < 57.5 {
        format!("about {:.0} min left", (min / 5.).round() * 5.)
    } else {
        format!("about {:.0} h left", (min / 60.).round().max(1.))
    }
}

/// `code:` searches the code index; everything else searches documents.
pub fn parse_query(query: &str) -> (bool, &str) {
    match query.strip_prefix("code:") {
        Some(rest) => (true, rest.trim()),
        None => (false, query.trim()),
    }
}

pub fn data_dir() -> PathBuf {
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

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("index") => {
            let core = Core::open(&data_dir().join("index.db"))?;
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

    let core = Arc::new(Core::open_any(&data_dir().join("index.db"))?);
    core.control.set_effort(config::get().effort());
    core.control.set_limits(config::get().limits());
    core.control.set_schedule(config::get().schedule());
    indexer::keep_time(core.control.clone());
    core.control.set_first_run(core.store.chunk_count() == 0);
    power::watch(core.control.clone());
    if core.model_missing {
        eprintln!("where-gemma: {}", no_model());
    } else {
        indexer::start(
            core.store.clone(),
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

    #[test]
    fn counts_and_time_left_read_well() {
        let counts = [0, 999, 1000, 33_796, 1_234_567].map(thousands);
        assert_eq!(counts, ["0", "999", "1,000", "33,796", "1,234,567"]);
        let left =
            [20, 200, 25 * 60 + 40, 58 * 60, 7000].map(|s| time_left(Duration::from_secs(s)));
        assert_eq!(
            left,
            [
                "less than a minute left",
                "about 3 min left",
                "about 25 min left",
                "about 1 h left",
                "about 2 h left",
            ]
        );
    }
}
