//! The tray icon: our own StatusNotifierItem. It has no `Menu` property, so hosts (Waybar,
//! Plasma) call `ContextMenu` and [`crate::ui::menu`] draws the menu.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_channel::{Receiver, Sender};
use futures_lite::{StreamExt as _, future};
use zbus::object_server::SignalEmitter;

use crate::app::{APP_ID, Cmd, Core};

const PATH: &str = "/StatusNotifierItem";
const WATCHER: &str = "org.kde.StatusNotifierWatcher";

static REFRESH: LazyLock<(Sender<()>, Receiver<()>)> = LazyLock::new(|| async_channel::bounded(1));

/// Brings the tooltip up to date now rather than at the next tick.
pub fn refresh() {
    let _ = REFRESH.0.try_send(());
}

struct Item {
    core: Arc<Core>,
    tx: Sender<Cmd>,
}

/// `(icon name, icon pixmaps, title, description)`.
type ToolTip = (String, Vec<(i32, i32, Vec<u8>)>, String, String);

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }
    #[zbus(property)]
    fn id(&self) -> &str {
        "where-gemma"
    }
    #[zbus(property)]
    fn title(&self) -> &str {
        "where-gemma"
    }
    /// Never Passive: Waybar hides those, which would leave no way to pause or quit.
    #[zbus(property)]
    fn status(&self) -> &str {
        "Active"
    }
    /// Monochrome: Plasma recolors it to the theme; other bars draw it light.
    #[zbus(property)]
    fn icon_name(&self) -> String {
        format!("{APP_ID}-symbolic")
    }
    /// `PREFIX/share/icons` next to `PREFIX/bin`, so the icon shows for any install prefix.
    #[zbus(property)]
    fn icon_theme_path(&self) -> String {
        std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.parent()?.join("share/icons")))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
    /// Announced by `NewToolTip`, as the spec has it, not `PropertiesChanged`.
    #[zbus(property(emits_changed_signal = "false"))]
    fn tool_tip(&self) -> ToolTip {
        (
            String::new(),
            Vec::new(),
            "where-gemma".into(),
            description(&self.core),
        )
    }
    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    fn activate(&self, _x: i32, _y: i32) {
        let _ = self.tx.try_send(Cmd::Show);
    }
    fn context_menu(&self, x: i32, y: i32) {
        let _ = self.tx.try_send(Cmd::Menu(x, y));
    }

    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// The tooltip's text: the status line, and what the schedule is doing.
fn description(core: &Core) -> String {
    let line = core.status_line();
    match core.schedule_note() {
        Some(note) => format!("{line}\n{note}"),
        None => line,
    }
}

/// Registers the tray, then keeps its status current.
pub fn spawn(core: Arc<Core>, tx: Sender<Cmd>) {
    std::thread::Builder::new()
        .name("tray".into())
        .spawn(move || {
            if let Err(e) = zbus::block_on(serve(core, tx)) {
                eprintln!("where-gemma: no tray: {e}");
            }
        })
        .expect("spawn tray thread");
}

/// Registers with the watcher, again whenever it restarts, and signals a changed tooltip:
/// polled every 5 s only while actively indexing, and event-driven via [`refresh`] otherwise.
async fn serve(core: Arc<Core>, tx: Sender<Cmd>) -> zbus::Result<()> {
    let name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
    let item = Item {
        core: core.clone(),
        tx,
    };
    let c = zbus::connection::Builder::session()?
        .serve_at(PATH, item)?
        .name(name.as_str())?
        .build()
        .await?;
    // Subscribed before registering, so a watcher can't appear in between unseen.
    let mut owners = zbus::fdo::DBusProxy::new(&c)
        .await?
        .receive_name_owner_changed_with_args(&[(0, WATCHER)])
        .await?;
    let emitter = SignalEmitter::new(&c, PATH)?;
    register(&c, &name).await;
    let mut line = description(&core);
    loop {
        let s = core.control.status();
        let active = s.done < s.total && s.mode.runs() && !s.waiting && !s.failed;
        let tick = async {
            if active {
                let timer = async_io::Timer::after(Duration::from_secs(5));
                future::or(
                    async {
                        let _ = REFRESH.1.recv().await;
                    },
                    async {
                        timer.await;
                    },
                )
                .await;
            } else {
                let _ = REFRESH.1.recv().await;
            }
            Some(None)
        };
        match future::or(async { owners.next().await.map(Some) }, tick).await {
            // The bus is gone.
            None => return Ok(()),
            Some(Some(change)) if change.args()?.new_owner().is_some() => {
                register(&c, &name).await;
            }
            Some(_) => {}
        }
        let now = description(&core);
        if now != line {
            line = now;
            Item::new_tool_tip(&emitter).await?;
        }
    }
}

async fn register(c: &zbus::Connection, name: &str) {
    let call = c.call_method(
        Some(WATCHER),
        "/StatusNotifierWatcher",
        Some(WATCHER),
        "RegisterStatusNotifierItem",
        &name,
    );
    if let Err(e) = call.await {
        eprintln!("where-gemma: tray not shown yet, waiting for a bar: {e}");
    }
}
