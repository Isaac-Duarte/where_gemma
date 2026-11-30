//! The tray menu, drawn by the app: a transparent layer surface the size of the clicked output,
//! hanging from its bar, holding a small panel near the clicked icon. A click anywhere else on it
//! closes the menu; the bar stays uncovered, so a second right-click on the icon closes it too.
//!
//! The output and size are settled before the window exists and it is never resized: resizing to
//! whatever output gpui said it was on looped forever where a neighbor overlapped.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use uuid::Uuid;

use crate::app::Core;
use crate::config::power::Mode;
use crate::config::schedule;
use crate::config::{self, Effort, Kind};
use crate::desktop::outputs::{self, Output};
use crate::desktop::{shortcut, tray};
use crate::history;
use crate::ui::notice::{self, Header, Tone};
use crate::ui::theme::{self, Palette, palette};
use crate::ui::{launcher, preview, settings_window};

actions!(tray_menu, [NextRow, PrevRow, Left, Right, Close]);
const CONTEXT: &str = "TrayMenu";
const WIDTH: f32 = 320.;
/// Between the panel and the bar or screen edge.
const GAP: f32 = 6.;
/// Of an output's height, what a bar may take; the menu is never taller than the rest.
// shortcut: the bar's real height isn't known here; raise this if a taller one cuts the menu off.
const BAR_ROOM: f32 = 64.;

/// The rows the keys move between, top to bottom.
const FIELD: usize = 0;
/// The first of the recent files; while text is typed, the one row that opens the launcher.
const RECENT: usize = 1;
const RECENTS: usize = 4;
/// Pause and Snooze, or the snooze choices and their close.
const PAUSE: usize = RECENT + RECENTS;
const EFFORT: usize = PAUSE + 1;
/// "Use schedule", there while a pick overrides a block.
const LINK: usize = EFFORT + 1;
/// Settings and Quit.
const FOOTER: usize = LINK + 1;
/// Places in each row.
const PLACES: [usize; FOOTER + 1] = [1, 1, 1, 1, 1, 4, 3, 1, 2];
/// Minutes, what the button says, and what it is called.
const SNOOZES: [(u64, &str, &str); 3] = [
    (30, "30 min", "Snooze for 30 minutes"),
    (60, "1 h", "Snooze for 1 hour"),
    (180, "3 h", "Snooze for 3 hours"),
];

pub fn init(cx: &mut App) {
    cx.bind_keys(["down", "tab"].map(|key| KeyBinding::new(key, NextRow, Some(CONTEXT))));
    cx.bind_keys(["up", "shift-tab"].map(|key| KeyBinding::new(key, PrevRow, Some(CONTEXT))));
    cx.bind_keys([
        KeyBinding::new("left", Left, Some(CONTEXT)),
        KeyBinding::new("right", Right, Some(CONTEXT)),
        KeyBinding::new("escape", Close, Some(CONTEXT)),
    ]);
}

/// The row below `row`, or above it, going around; past recent rows beyond `recents` and past
/// the link while there is none.
fn step(row: usize, down: bool, recents: usize, link: bool) -> usize {
    let next = (row + if down { 1 } else { PLACES.len() - 1 }) % PLACES.len();
    let absent = (RECENT + recents..PAUSE).contains(&next) || (next == LINK && !link);
    if absent {
        step(next, down, recents, link)
    } else {
        next
    }
}

/// The newest opened files that are still there.
fn recent() -> Vec<PathBuf> {
    let mut opened: Vec<_> = history::load().opened.into_iter().collect();
    opened.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
    let paths = opened.into_iter().map(|(path, _)| PathBuf::from(path));
    paths.filter(|path| path.exists()).take(RECENTS).collect()
}

fn kind_icon(path: &Path) -> IconName {
    match Kind::of(path) {
        Some(Kind::Code) => IconName::FileCode,
        Some(Kind::Images) => IconName::FileImage,
        Some(Kind::Audio) => IconName::AudioLines,
        Some(Kind::Video) => IconName::Film,
        Some(Kind::Mail) => IconName::Mail,
        Some(Kind::Documents) | None => IconName::FileText,
    }
}

#[derive(Default)]
struct OpenMenu {
    window: Option<AnyWindowHandle>,
    /// Waiting to hear where the outputs are.
    opening: Option<Task<()>>,
}
impl Global for OpenMenu {}

/// Closes the menu; false if it wasn't open or on its way.
pub fn close(cx: &mut App) -> bool {
    let menu = cx.default_global::<OpenMenu>();
    // Dropping the task calls off an open still on its way.
    let opening = menu.opening.take().is_some();
    let Some(handle) = menu.window.take() else {
        return opening;
    };
    // Fails once the window is gone, however it was closed.
    let open = handle.update(cx, |_, window, _| window.remove_window());
    open.is_ok() || opening
}

/// Opens the menu for a click at `at` (as the tray host reports it), or closes the open one.
pub fn toggle(core: Arc<Core>, at: (i32, i32), cx: &mut App) {
    if close(cx) {
        return;
    }
    // Asking the compositor takes round trips: not on the UI thread.
    let outputs = cx.background_executor().spawn(async { outputs::all() });
    let opening = cx.spawn(async move |cx| {
        let outputs = outputs.await;
        cx.update(|cx| {
            // This task: let go of it without calling it off.
            if let Some(task) = cx.default_global::<OpenMenu>().opening.take() {
                task.detach();
            }
            // shortcut: no layer shell, no menu; KWin and wlroots have it, GNOME has no tray anyway.
            if let Err(e) = outputs.and_then(|outputs| open(core, &outputs, at, cx)) {
                eprintln!("where-gemma: can't open the tray menu: {e:#}");
            }
        });
    });
    cx.default_global::<OpenMenu>().opening = Some(opening);
}

fn open(core: Arc<Core>, outputs: &[Output], at: (i32, i32), cx: &mut App) -> Result<()> {
    let (output, left, bottom) = locate(outputs, at).context("no outputs")?;
    // gpui names a display only by a hash of the output's name.
    let uuid = Uuid::new_v5(&Uuid::NAMESPACE_DNS, output.name.as_bytes());
    let display = cx
        .displays()
        .into_iter()
        .find(|d| d.uuid().is_ok_and(|id| id == uuid))
        .with_context(|| format!("gpui has no display {}", output.name))?;
    let height = output.height as f32;
    let edge = if bottom { Anchor::BOTTOM } else { Anchor::TOP };
    let options = WindowOptions {
        kind: WindowKind::LayerShell(LayerShellOptions {
            namespace: "where-gemma-menu".into(),
            layer: Layer::Overlay,
            anchor: edge | Anchor::LEFT,
            keyboard_interactivity: KeyboardInteractivity::OnDemand,
            ..Default::default()
        }),
        display_id: Some(display.id()),
        // The whole output, so it hangs past the far edge by the bar's height. Not 0x0 for the
        // compositor to fill: on a scaled output gpui then dies of a protocol error.
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            Point::default(),
            size(px(output.width as f32), px(output.height as f32)),
        ))),
        titlebar: None,
        window_background: WindowBackgroundAppearance::Transparent,
        app_id: Some(crate::app::APP_ID.into()),
        is_resizable: false,
        ..Default::default()
    };
    // Not `gpui_kit::open_window`: its Root frames the window and paints it, all screen of it.
    let handle = cx.open_window(options, |window, cx| {
        theme::follow(window, cx);
        cx.new(|cx| Menu::new(core, left, bottom, height, window, cx))
    })?;
    cx.default_global::<OpenMenu>().window = Some(handle.into());
    Ok(())
}

/// The output a click is on, the panel's left edge there, and whether it hangs from a bottom bar.
/// A click on no output (hosts may send zeros) gets the first one's top right.
// shortcut: a side panel shifts the surface, and so the menu, by its width; add it if it matters.
fn locate(outputs: &[Output], (x, y): (i32, i32)) -> Option<(&Output, f32, bool)> {
    let right = |o: &Output| (o.width as f32 - WIDTH - GAP).max(GAP);
    let hit = outputs.iter().find(|o| {
        (x, y) != (0, 0) && (o.x..o.x + o.width).contains(&x) && (o.y..o.y + o.height).contains(&y)
    });
    match hit {
        Some(o) => {
            let left = ((x - o.x) as f32 - WIDTH / 2.).min(right(o)).max(GAP);
            Some((o, left, y - o.y > o.height / 2))
        }
        None => outputs.first().map(|o| (o, right(o), false)),
    }
}

/// Everything of the indexing state that the menu draws.
#[derive(PartialEq)]
struct Shown {
    header: Header,
    /// "1,240 of 8,412 files", and the time left, for under the progress bar.
    count: String,
    left: Option<String>,
    /// The row says Resume rather than Pause.
    held: bool,
    /// When a Resume pressed now would end.
    resume_until: Option<String>,
    /// When the schedule block in force ends, and whether a pick overrides it.
    block_until: Option<String>,
    overridden: bool,
    effort: Option<Effort>,
    caption: String,
}

struct Menu {
    core: Arc<Core>,
    /// The panel's left edge.
    left: f32,
    bottom: bool,
    /// The panel's greatest height.
    max_height: f32,
    /// How many files are searchable, counted once as the menu opens.
    files: Option<usize>,
    input: Entity<InputState>,
    /// Read once as the menu opens.
    recent: Vec<PathBuf>,
    /// The snooze choices stand in for Pause and Snooze.
    snoozing: bool,
    /// One handle per place in each row; the field's is the input's own.
    rows: [Vec<FocusHandle>; FOOTER + 1],
    focus: FocusHandle,
    _subs: [Subscription; 2],
    _ticker: Task<()>,
}

impl Menu {
    fn new(
        core: Arc<Core>,
        left: f32,
        bottom: bool,
        height: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search files…"));
        input.update(cx, |input, cx| input.focus(window, cx));
        let typed = cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter { .. } => this.find(window, cx),
            _ => {}
        });
        let mut rows =
            PLACES.map(|places| (0..places).map(|_| cx.focus_handle()).collect::<Vec<_>>());
        rows[FIELD][0] = input.focus_handle(cx);
        let blur = cx.observe_window_activation(window, |_, window, _| {
            if !window.is_window_active() {
                window.remove_window();
            }
        });
        let store = core.store.clone();
        let count = cx
            .background_executor()
            .spawn(async move { store.file_count(&store.conn()?, None) });
        cx.spawn(async move |this, cx| {
            if let Ok(files) = count.await {
                let _ = this.update(cx, |this: &mut Self, cx| {
                    this.files = Some(files);
                    cx.notify();
                });
            }
        })
        .detach();
        tray::refresh();
        Self {
            _ticker: launcher::watch(cx, Self::shown),
            core,
            left,
            bottom,
            max_height: height - BAR_ROOM - 2. * GAP,
            files: None,
            input,
            recent: recent(),
            snoozing: false,
            rows,
            focus: cx.focus_handle(),
            _subs: [typed, blur],
        }
    }

    fn query(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    /// Closes the menu for the launcher, with the field's text typed in.
    fn find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.query(cx);
        window.remove_window();
        if query.is_empty() {
            launcher::show(self.core.clone(), cx);
        } else {
            launcher::find(self.core.clone(), query, cx);
        }
    }

    /// Opens a recent file as the launcher opens a result.
    fn open_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        window.remove_window();
        cx.background_executor()
            .spawn(async move {
                match crate::desktop::open::open(&path, "") {
                    Ok(()) => history::opened(&path),
                    Err(e) => eprintln!("where-gemma: can't open {}: {e:#}", path.display()),
                }
            })
            .detach();
    }

    /// The row and place in it that has the keys.
    fn at(&self, window: &Window) -> Option<(usize, usize)> {
        self.rows.iter().enumerate().find_map(|(row, places)| {
            let place = places.iter().position(|f| f.is_focused(window))?;
            Some((row, place))
        })
    }

    /// How many recent rows there are: the one launcher row while text is typed.
    fn recents(&self, cx: &App) -> usize {
        if self.query(cx).is_empty() {
            self.recent.len()
        } else {
            1
        }
    }

    fn move_row(&mut self, down: bool, window: &mut Window, cx: &mut Context<Self>) {
        let status = self.core.control.status();
        let link = status.scheduled.is_some_and(|b| b.overridden);
        let recents = self.recents(cx);
        let row = self
            .at(window)
            .map_or(FIELD, |(row, _)| step(row, down, recents, link));
        // The effort row starts on the level in force.
        let shown = self.core.control.shown_effort();
        let place = match row {
            EFFORT => Effort::ALL.iter().position(|&e| Some(e) == shown),
            _ => None,
        };
        window.focus(&self.rows[row][place.unwrap_or(0)], cx);
        cx.notify();
    }

    fn move_place(&mut self, right: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((row, place)) = self.at(window) {
            let places = match row {
                PAUSE if !self.snoozing => 2,
                _ => PLACES[row],
            };
            let next = if right {
                (place + 1).min(places - 1)
            } else {
                place.saturating_sub(1)
            };
            window.focus(&self.rows[row][next], cx);
            cx.notify();
        }
    }

    /// Esc: the snooze choices first, then the menu.
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.snoozing {
            self.snoozing = false;
            window.focus(&self.rows[PAUSE][1], cx);
            cx.notify();
        } else {
            window.remove_window();
        }
    }

    /// The menu stays open, so that the status shows what came of it.
    fn changed(&self, cx: &mut Context<Self>) {
        tray::refresh();
        cx.notify();
    }

    /// What there is to draw: the menu repaints only when this changes.
    fn shown(&self) -> Shown {
        let control = &self.core.control;
        let status = control.status();
        let effort = control.shown_effort();
        let header = notice::header(
            &status,
            control.effort(),
            self.core.model_missing,
            self.files,
            // Past the level that paused it by the same margin `power::next` asks.
            config::get().limits().pause_below + 5.,
        );
        let held = matches!(
            status.mode,
            Mode::UserPaused | Mode::Snoozed | Mode::ScheduledOff
        );
        let block_until = status.scheduled.map(|b| schedule::clock(b.until));
        let next = control
            .next_block()
            .map(|(at, effort)| (schedule::show(at), effort));
        Shown {
            header,
            count: format!(
                "{} of {} files",
                crate::app::thousands(status.done),
                crate::app::thousands(status.total)
            ),
            left: status.eta.map(crate::app::time_left),
            held,
            // Resuming during an off block runs it until the block ends.
            resume_until: block_until.clone().filter(|_| held && effort.is_none()),
            block_until,
            overridden: status.scheduled.is_some_and(|b| b.overridden),
            effort,
            caption: notice::caption(&status, control.normal_effort(), next),
        }
    }

    fn field(&self, window: &Window, p: Palette) -> Div {
        let focused = self.rows[FIELD][0].is_focused(window);
        h_flex()
            .flex_none()
            .h(px(36.))
            .pl(px(10.))
            .pr(px(6.))
            .gap_2()
            .items_center()
            .rounded(px(theme::RADIUS_BOX))
            .bg(p.well)
            .border_1()
            .border_color(if focused { p.ink } else { p.line })
            .child(
                theme::icon(IconName::Search)
                    .size(px(16.))
                    .flex_none()
                    .text_color(p.ink3),
            )
            .child(
                Input::new(&self.input)
                    .appearance(false)
                    .aria_label("Search files")
                    .flex_1(),
            )
            .children(
                shortcut::bound().map(|key| theme::keycap(key, p).flex_none().text_color(p.ink3)),
            )
    }

    /// A file-like row: icon, name, and the folder it is in.
    fn item(
        &self,
        row: usize,
        icon: IconName,
        name: String,
        folder: Option<String>,
        p: Palette,
    ) -> Stateful<Div> {
        let in_folder = folder.is_some();
        h_flex()
            .id(("item", row))
            .role(Role::Button)
            .aria_label(name.clone())
            .track_focus(&self.rows[row][0])
            .flex_none()
            .h(px(32.))
            .px(px(10.))
            .gap(px(10.))
            .text_size(px(13.))
            .items_center()
            .rounded(px(theme::RADIUS_ROW))
            .hover(|s| s.bg(p.well))
            .focus(|s| s.bg(p.chip))
            .child(
                theme::icon(icon)
                    .size(px(16.))
                    .flex_none()
                    .text_color(p.ink2),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .when(in_folder, |d| d.flex_none().max_w(px(160.)))
                    .when(!in_folder, |d| d.flex_1())
                    .child(name),
            )
            .children(folder.map(|folder| {
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.))
                    .text_color(p.ink3)
                    .child(folder)
            }))
    }

    /// The recent files, or while text is typed, the row that takes it to the launcher.
    fn recents_section(&self, p: Palette, cx: &mut Context<Self>) -> Option<Div> {
        let query = self.query(cx);
        if !query.is_empty() {
            let row = self
                .item(
                    RECENT,
                    IconName::ArrowRight,
                    format!("Open the launcher with “{query}”"),
                    None,
                    p,
                )
                .bg(p.well)
                .child(theme::keycap("Enter", p).flex_none().text_color(p.ink3))
                .on_click(cx.listener(|this, _, window, cx| this.find(window, cx)));
            return Some(v_flex().pt(px(6.)).pb_0p5().child(row).child(
                div().pl(px(36.)).pr(px(10.)).pt_1().child(hint(
                    "The menu closes and the launcher keeps your text.".into(),
                    p,
                )),
            ));
        }
        if self.recent.is_empty() {
            return None;
        }
        let rows = self.recent.iter().enumerate().map(|(i, path)| {
            let folder = path.parent().map(preview::tilde);
            let open = path.clone();
            self.item(
                RECENT + i,
                kind_icon(path),
                preview::file_name(path),
                folder,
                p,
            )
            .on_click(
                cx.listener(move |this, _, window, cx| this.open_file(open.clone(), window, cx)),
            )
        });
        Some(
            v_flex()
                .child(
                    div()
                        .px(px(10.))
                        .pt(px(10.))
                        .pb_1()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.ink3)
                        .child("Recent"),
                )
                .children(rows),
        )
    }

    /// The state, with a progress bar while files are waiting.
    fn card(&self, shown: &Shown, p: Palette) -> Div {
        let header = &shown.header;
        let (bg, fg) = match header.tone {
            Tone::Plain => (p.well, p.ink),
            Tone::Warn => (p.warn_bg, p.warn),
            Tone::Error => (p.error_bg, p.error),
        };
        let progress = header.progress;
        // The count gets its own line under the bar, so the title needn't say the time too.
        let (title, detail) = match progress {
            Some(_) if header.detail == shown.count => (
                "Indexing".to_string(),
                shown.left.clone().unwrap_or_else(|| "Estimating…".into()),
            ),
            _ => (header.title.clone(), header.detail.clone()),
        };
        let small = |text: String| div().text_size(px(12.5)).child(text);
        v_flex()
            .flex_none()
            .gap_2()
            .px(px(14.))
            .py(px(12.))
            .rounded(px(theme::RADIUS_BOX))
            .bg(bg)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .text_color(fg)
                    .child(
                        theme::icon(header.icon.unwrap_or(IconName::RotateCw))
                            .size(px(18.))
                            .flex_none(),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(16.))
                            .line_height(px(21.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    ),
            )
            .map(|card| match progress {
                Some(percent) => card
                    .child(
                        div()
                            .id("progress")
                            .role(Role::ProgressIndicator)
                            .aria_label(format!("Indexing progress, {percent}%"))
                            .h(px(6.))
                            .rounded(px(3.))
                            .bg(p.line)
                            .child(
                                div()
                                    .h_full()
                                    .rounded(px(3.))
                                    .bg(p.ink)
                                    .w(relative(f32::from(percent) / 100.)),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_between()
                            .text_color(p.ink2)
                            .child(small(shown.count.clone()))
                            .child(small(detail).whitespace_nowrap()),
                    ),
                None => card.child(small(detail).truncate().text_color(
                    if header.tone == Tone::Plain {
                        p.ink2
                    } else {
                        fg
                    },
                )),
            })
    }

    /// A big button in the Pause/Snooze row.
    fn big(
        &self,
        place: usize,
        icon: IconName,
        label: String,
        primary: bool,
        p: Palette,
    ) -> Stateful<Div> {
        let (bg, fg, hover, ring) = if primary {
            (p.select, p.select_ink, p.select, p.select_ink2)
        } else {
            (p.well, p.ink, p.chip, p.ink)
        };
        v_flex()
            .id(("big", place))
            .role(Role::Button)
            .aria_label(label.clone())
            .track_focus(&self.rows[PAUSE][place])
            .flex_1()
            .min_w_0()
            .h(px(56.))
            .justify_center()
            .items_center()
            .gap_1()
            .rounded(px(theme::RADIUS_ROW))
            .border_2()
            .border_color(transparent_black())
            .bg(bg)
            .text_color(fg)
            .text_size(px(13.))
            .font_weight(FontWeight::MEDIUM)
            .hover(move |s| s.bg(hover))
            .focus(move |s| s.border_color(ring))
            .child(theme::icon(icon).size(px(16.)))
            .child(div().truncate().child(label))
    }

    /// Pause/Resume and Snooze, or the snooze choices in their place.
    fn buttons(&self, shown: &Shown, p: Palette, cx: &mut Context<Self>) -> Div {
        if !self.snoozing {
            let held = shown.held;
            let (icon, label) = match (held, &shown.resume_until) {
                (false, _) => (IconName::Pause, "Pause".to_string()),
                (true, None) => (IconName::Play, "Resume".to_string()),
                (true, Some(until)) => (IconName::Play, format!("Resume until {until}")),
            };
            return h_flex()
                .flex_none()
                .gap(px(6.))
                .child(self.big(0, icon, label, held, p).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.core.control.set_user_paused(!held);
                        this.changed(cx);
                    },
                )))
                .child(
                    self.big(1, IconName::Moon, "Snooze".into(), false, p)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.snoozing = true;
                            window.focus(&this.rows[PAUSE][0], cx);
                            cx.notify();
                        })),
                );
        }
        let choices = SNOOZES
            .iter()
            .enumerate()
            .map(|(i, &(minutes, label, name))| {
                h_flex()
                    .id(("snooze", i))
                    .role(Role::Button)
                    .aria_label(name)
                    .track_focus(&self.rows[PAUSE][i])
                    .flex_none()
                    .h(px(30.))
                    .px(px(10.))
                    .items_center()
                    .rounded(px(theme::RADIUS_ROW))
                    .border_1()
                    .border_color(p.line)
                    .bg(p.surface)
                    .text_size(px(12.5))
                    .whitespace_nowrap()
                    .hover(|s| s.bg(p.chip))
                    .focus(|s| s.bg(p.chip).border_color(p.ink))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.core.control.snooze(Duration::from_secs(minutes * 60));
                        this.snoozing = false;
                        window.focus(&this.rows[PAUSE][0], cx);
                        this.changed(cx);
                    }))
                    .child(label)
            });
        let close = h_flex()
            .id("snooze-close")
            .role(Role::Button)
            .aria_label("Close snooze")
            .track_focus(&self.rows[PAUSE][3])
            .flex_none()
            .size(px(26.))
            .justify_center()
            .items_center()
            .rounded(px(4.))
            .text_color(p.ink3)
            .hover(|s| s.text_color(p.ink))
            .focus(|s| s.bg(p.chip).text_color(p.ink))
            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx)))
            .child(theme::icon(IconName::Close).size(px(12.)));
        h_flex()
            .flex_none()
            .h(px(56.))
            .pl(px(10.))
            .pr(px(6.))
            .gap(px(6.))
            .items_center()
            .rounded(px(theme::RADIUS_ROW))
            .bg(p.well)
            .child(div().flex_1().child(hint("Snooze for".into(), p)))
            .children(choices)
            .child(close)
    }

    fn effort(&self, shown: &Shown, p: Palette, cx: &mut Context<Self>) -> Div {
        let label = shown.block_until.as_ref().map_or_else(
            || "Effort".to_string(),
            |until| format!("Effort until {until}"),
        );
        let chosen = shown.effort;
        let choices = Effort::ALL.into_iter().enumerate().map(|(i, effort)| {
            theme::segment(
                ("effort", i),
                effort_label(effort),
                chosen == Some(effort),
                p,
            )
            .track_focus(&self.rows[EFFORT][i])
            .flex_1()
            .h(px(24.))
            .text_size(px(12.5))
            .on_click(cx.listener(move |this, _, _, cx| {
                pick_effort(&this.core, effort, cx);
                this.changed(cx);
            }))
        });
        let link = shown.overridden.then(|| {
            div()
                .id("use-schedule")
                .role(Role::Button)
                .aria_label("Use schedule")
                .track_focus(&self.rows[LINK][0])
                .flex_none()
                .px_0p5()
                .rounded(px(4.))
                .underline()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.ink2)
                .hover(|s| s.text_color(p.ink))
                .focus(|s| s.bg(p.chip).text_color(p.ink))
                .child("Use schedule")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.core.control.use_schedule();
                    // The link goes away; leave the keys on the row it was under.
                    window.focus(&this.rows[EFFORT][0], cx);
                    this.changed(cx);
                }))
        });
        v_flex()
            .flex_none()
            .px_1()
            .pt_1()
            .gap(px(5.))
            .child(
                h_flex()
                    .gap(px(10.))
                    .items_center()
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(12.5))
                            .text_color(p.ink2)
                            .child(label),
                    )
                    .child(theme::track(p).flex_1().children(choices)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .child(hint(shown.caption.clone(), p))
                    .children(link),
            )
    }

    /// Settings · Quit, as quiet text.
    fn footer(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let quiet = |place: usize, label: &'static str, name: &'static str| {
            div()
                .id(("footer", place))
                .role(Role::Button)
                .aria_label(name)
                .track_focus(&self.rows[FOOTER][place])
                .px_1()
                .py_0p5()
                .rounded(px(4.))
                .hover(|s| s.text_color(p.ink))
                .focus(|s| s.bg(p.chip).text_color(p.ink))
                .child(label)
        };
        h_flex()
            .flex_none()
            .mt_0p5()
            .pt(px(7.))
            .px_1()
            .gap(px(6.))
            .items_center()
            .border_t_1()
            .border_color(p.line)
            .text_size(px(12.5))
            .text_color(p.ink3)
            .child(
                quiet(0, "Settings", "Settings").on_click(cx.listener(|this, _, window, cx| {
                    window.remove_window();
                    settings_window::show(this.core.clone(), cx);
                })),
            )
            .child("·")
            .child(quiet(1, "Quit", "Quit where-gemma").on_click(|_, _, cx| cx.quit()))
    }
}

/// Puts `effort` on and saves it; during a schedule block the pick is only until it ends, so
/// nothing is saved.
pub fn pick_effort(core: &Core, effort: Effort, cx: &App) {
    if core.control.pick_effort(effort) {
        cx.background_executor()
            .spawn(async move {
                if let Err(e) = config::save_key("effort", effort.name()) {
                    eprintln!("where-gemma: effort not saved: {e:#}");
                }
            })
            .detach();
    }
}

fn hint(text: String, p: Palette) -> Div {
    div().text_size(px(12.)).text_color(p.ink3).child(text)
}

pub fn effort_label(effort: Effort) -> &'static str {
    match effort {
        Effort::Low => "Low",
        Effort::Medium => "Medium",
        Effort::High => "High",
    }
}

/// What a level does.
pub fn effort_text(effort: Effort) -> &'static str {
    match effort {
        Effort::Low => "Long rests, small batches.",
        Effort::Medium => "Rests as long as it works.",
        Effort::High => "No rests: fastest, warmest.",
    }
}

impl Render for Menu {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (left, bottom) = (self.left, self.bottom);
        let p = palette(cx);
        let shown = self.shown();
        let body = v_flex()
            .id("body")
            .flex_1()
            .min_h_0()
            // Only where an output is shorter than the menu.
            .overflow_y_scroll()
            .child(self.field(window, p))
            .children(self.recents_section(p, cx))
            .child(
                div()
                    .flex_none()
                    .h(px(1.))
                    .mx_1()
                    .mt(px(6.))
                    .mb_2()
                    .bg(p.line),
            )
            .child(
                v_flex()
                    .flex_none()
                    .gap_2()
                    .child(self.card(&shown, p))
                    .child(self.buttons(&shown, p, cx))
                    .child(self.effort(&shown, p, cx))
                    .child(self.footer(p, cx)),
            );
        let panel = v_flex()
            .absolute()
            .left(px(left))
            .w(px(WIDTH))
            .max_h(px(self.max_height))
            .map(|panel| {
                if bottom {
                    panel.bottom(px(GAP))
                } else {
                    panel.top(px(GAP))
                }
            })
            .p_2()
            .bg(p.surface)
            .border_1()
            .border_color(p.edge)
            .rounded(px(theme::RADIUS))
            .shadow_lg()
            .occlude()
            .on_mouse_down_out(|_, window, _| window.remove_window())
            .child(body);

        div()
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &NextRow, window, cx| this.move_row(true, window, cx)))
            .on_action(
                cx.listener(|this, _: &PrevRow, window, cx| this.move_row(false, window, cx)),
            )
            .on_action(cx.listener(|this, _: &Left, window, cx| this.move_place(false, window, cx)))
            .on_action(cx.listener(|this, _: &Right, window, cx| this.move_place(true, window, cx)))
            .on_action(cx.listener(|this, _: &Close, window, cx| this.close(window, cx)))
            .size_full()
            // No Root here to set these.
            .font_family(cx.theme().font_family.clone())
            .text_size(px(14.))
            .line_height(px(20.))
            .text_color(p.ink)
            .child(panel)
    }
}

#[cfg(test)]
mod tests {
    // Not `*`: gpui's own `test` attribute would come with it.
    use super::{EFFORT, FIELD, FOOTER, GAP, LINK, Output, PAUSE, RECENT, WIDTH, locate, step};

    #[test]
    fn keys_go_around_the_rows_past_ones_that_are_not_there() {
        // Field, two recent files, the buttons, effort, the link, the footer.
        assert_eq!(step(FIELD, true, 2, false), RECENT);
        assert_eq!(step(RECENT + 1, true, 2, false), PAUSE);
        assert_eq!(step(PAUSE, false, 2, false), RECENT + 1);
        assert_eq!(step(FIELD, true, 0, false), PAUSE);
        assert_eq!(step(PAUSE, false, 0, false), FIELD);
        assert_eq!(step(PAUSE, true, 0, false), EFFORT);
        assert_eq!(step(EFFORT, true, 0, true), LINK);
        assert_eq!(step(EFFORT, true, 0, false), FOOTER);
        assert_eq!(step(FOOTER, false, 0, false), EFFORT);
        assert_eq!(step(FOOTER, true, 4, false), FIELD);
        assert_eq!(step(FIELD, false, 4, false), FOOTER);
    }

    #[test]
    fn menu_opens_under_the_click_on_its_output() {
        // Three 1080p in a row, and a 175% laptop panel below the first two.
        let outputs = [
            ("DP-1", 0, 0, 1920, 1080),
            ("DP-3", 1920, 0, 1920, 1080),
            ("eDP-1", 236, 1080, 1728, 1122),
        ]
        .map(|(name, x, y, width, height)| Output {
            name: name.into(),
            x,
            y,
            width,
            height,
        });
        let at = |x, y| {
            let (o, left, bottom) = locate(&outputs, (x, y)).unwrap();
            (o.name.as_str(), left, bottom)
        };
        let right = |width: f32| width - WIDTH - GAP;
        let centered = |x: f32| x - WIDTH / 2.;
        assert_eq!(at(1000, 18), ("DP-1", centered(1000.), false));
        assert_eq!(at(3769, 18), ("DP-3", right(1920.), false));
        assert_eq!(at(1930, 18), ("DP-3", GAP, false));
        // The lower panel's top bar is a top bar, and x counts from its own edge.
        assert_eq!(at(1236, 1098), ("eDP-1", centered(1000.), false));
        assert_eq!(at(1892, 1098), ("eDP-1", right(1728.), false));
        // A bottom bar there.
        assert_eq!(at(1236, 2180), ("eDP-1", centered(1000.), true));
        // Nothing usable from the host.
        assert_eq!(at(0, 0), ("DP-1", right(1920.), false));
        assert_eq!(at(9000, 18), ("DP-1", right(1920.), false));
        assert!(locate(&[], (5, 5)).is_none());
    }
}
