//! The StatusNotifierItem tray icon: status, search, pause/resume, effort, settings, quit.

use std::sync::Arc;
use std::time::Duration;

use async_channel::Sender;
use futures_lite::future::block_on;
use ksni::TrayMethods as _;

use crate::config::{self, Effort};
use crate::power::Mode;
use crate::{APP_ID, Cmd, Core};

struct Tray {
    core: Arc<Core>,
    tx: Sender<Cmd>,
    line: String,
    paused: bool,
    busy: bool,
}

impl Tray {
    fn refresh(&mut self) {
        let s = self.core.control.status();
        self.line = self.core.status_line();
        self.paused = s.mode == Mode::UserPaused;
        self.busy = s.done < s.total || matches!(s.mode, Mode::UserPaused | Mode::LowPaused);
    }
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "where-gemma".into()
    }
    fn title(&self) -> String {
        "where-gemma".into()
    }
    /// Monochrome: Plasma recolors it to the theme; other bars draw it light.
    fn icon_name(&self) -> String {
        format!("{APP_ID}-symbolic")
    }
    /// `PREFIX/share/icons` next to `PREFIX/bin`, so the icon shows for any install prefix.
    fn icon_theme_path(&self) -> String {
        std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.parent()?.join("share/icons")))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "where-gemma".into(),
            description: self.line.clone(),
            ..Default::default()
        }
    }
    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.tx.try_send(Cmd::Show);
    }
    fn menu_about_to_show(&mut self) {
        self.refresh();
    }
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        let send = |cmd: fn() -> Cmd| -> Box<dyn Fn(&mut Self) + Send> {
            Box::new(move |t: &mut Self| {
                let _ = t.tx.try_send(cmd());
            })
        };
        vec![
            StandardItem {
                label: self.line.clone(),
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Search".into(),
                icon_name: "search".into(),
                activate: send(|| Cmd::Show),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: if self.paused {
                    "Resume indexing"
                } else {
                    "Pause indexing"
                }
                .into(),
                icon_name: if self.paused {
                    "media-playback-start"
                } else {
                    "media-playback-pause"
                }
                .into(),
                activate: Box::new(|t: &mut Self| {
                    t.core.control.set_user_paused(!t.paused);
                    t.refresh();
                }),
                ..Default::default()
            }
            .into(),
            SubMenu {
                label: "Effort".into(),
                icon_name: "speedometer".into(),
                submenu: vec![
                    RadioGroup {
                        // `Effort::ALL` is in declaration order.
                        selected: self.core.control.effort() as usize,
                        select: Box::new(|t: &mut Self, i| {
                            let effort = Effort::ALL[i];
                            t.core.control.set_effort(effort);
                            if let Err(e) = config::save_effort(effort) {
                                eprintln!("where-gemma: effort not saved: {e:#}");
                            }
                        }),
                        options: ["Low", "Medium", "High"]
                            .map(|label| RadioItem {
                                label: label.into(),
                                ..Default::default()
                            })
                            .into(),
                    }
                    .into(),
                ],
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Edit settings…".into(),
                icon_name: "configure".into(),
                // shortcut: opens config.toml in the default editor; the settings window replaces it (W4).
                activate: Box::new(|_| {
                    if let Err(e) = crate::open::open(&config::path(), "") {
                        eprintln!("where-gemma: {e:#}");
                    }
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                icon_name: "application-exit".into(),
                activate: send(|| Cmd::Quit),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Registers the tray, then keeps its status current: every 5 s while indexing, else every 30 s.
/// ksni only signals the host when something changed.
pub fn spawn(core: Arc<Core>, tx: Sender<Cmd>) {
    std::thread::Builder::new()
        .name("tray".into())
        .spawn(move || {
            let mut tray = Tray {
                core,
                tx,
                line: String::new(),
                paused: false,
                busy: false,
            };
            tray.refresh();
            let handle = match block_on(tray.spawn()) {
                Ok(h) => h,
                Err(e) => return eprintln!("where-gemma: no tray: {e}"),
            };
            // shortcut: mode changes from the power watcher show up within 30 s; push them from
            // `Control` if that lag matters.
            while let Some(busy) = block_on(handle.update(|t| {
                t.refresh();
                t.busy
            })) {
                std::thread::sleep(Duration::from_secs(if busy { 5 } else { 30 }));
            }
        })
        .expect("spawn tray thread");
}
