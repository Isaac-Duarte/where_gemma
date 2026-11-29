//! The tray menu, drawn by the app: a transparent layer surface the size of the clicked output,
//! hanging from its bar, holding a small panel near the clicked icon. A click anywhere else on it
//! closes the menu; the bar stays uncovered, so a second right-click on the icon closes it too.
//!
//! The output and size are settled before the window exists and it is never resized: resizing to
//! whatever output gpui said it was on looped forever where a neighbor overlapped.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use gpui_kit::assets::IconName;
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use uuid::Uuid;

use crate::app::Core;
use crate::config::power::Mode;
use crate::config::schedule;
use crate::config::{self, Effort};
use crate::desktop::outputs::{self, Output};
use crate::desktop::{shortcut, tray};
use crate::ui::notice::{self, Header, Tone};
use crate::ui::theme::{self, Palette, palette};
use crate::ui::{launcher, settings_window};

actions!(tray_menu, [NextRow, PrevRow, Left, Right, Close]);
const CONTEXT: &str = "TrayMenu";
const WIDTH: f32 = 304.;
/// Between the panel and the bar or screen edge.
const GAP: f32 = 6.;
/// Of an output's height, what a bar may take; the menu is never taller than the rest.
// shortcut: the bar's real height isn't known here; raise this if a taller one cuts the menu off.
const BAR_ROOM: f32 = 64.;

/// The rows the keys move between, top to bottom.
const SEARCH: usize = 0;
const PAUSE: usize = 1;
const SNOOZE: usize = 2;
const EFFORT: usize = 3;
/// "Use schedule", there while a pick overrides a block.
const LINK: usize = 4;
const SETTINGS: usize = 5;
const QUIT: usize = 6;
/// Places in each row.
const PLACES: [usize; 7] = [1, 1, 3, 3, 1, 1, 1];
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

/// The row below `row`, or above it, going around; past the link while there is none.
fn step(row: usize, down: bool, link: bool) -> usize {
    let next = (row + if down { 1 } else { PLACES.len() - 1 }) % PLACES.len();
    if next == LINK && !link {
        step(next, down, link)
    } else {
        next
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
    /// One handle per place in each row.
    rows: [Vec<FocusHandle>; 7],
    focus: FocusHandle,
    _blur: Subscription,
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
        let rows = PLACES.map(|places| (0..places).map(|_| cx.focus_handle()).collect::<Vec<_>>());
        window.focus(&rows[SEARCH][0], cx);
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
            rows,
            focus: cx.focus_handle(),
            _blur: blur,
        }
    }

    /// The row and place in it that has the keys.
    fn at(&self, window: &Window) -> Option<(usize, usize)> {
        self.rows.iter().enumerate().find_map(|(row, places)| {
            let place = places.iter().position(|f| f.is_focused(window))?;
            Some((row, place))
        })
    }

    fn move_row(&mut self, down: bool, window: &mut Window, cx: &mut Context<Self>) {
        let status = self.core.control.status();
        let link = status.scheduled.is_some_and(|b| b.overridden);
        let row = self
            .at(window)
            .map_or(SEARCH, |(row, _)| step(row, down, link));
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
            let next = if right {
                (place + 1).min(PLACES[row] - 1)
            } else {
                place.saturating_sub(1)
            };
            window.focus(&self.rows[row][next], cx);
            cx.notify();
        }
    }

    /// The menu stays open, so that the header shows what came of it.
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
            held,
            // Resuming during an off block runs it until the block ends.
            resume_until: block_until.clone().filter(|_| held && effort.is_none()),
            block_until,
            overridden: status.scheduled.is_some_and(|b| b.overridden),
            effort,
            caption: notice::caption(&status, control.normal_effort(), next),
        }
    }

    fn header(&self, header: Header, p: Palette) -> Div {
        let (bg, fg) = match header.tone {
            Tone::Plain => (p.well, p.ink),
            Tone::Warn => (p.warn_bg, p.warn),
            Tone::Error => (p.error_bg, p.error),
        };
        let glyph = match (header.progress, header.icon) {
            (Some(percent), _) => Some(theme::ring(percent, 32., p).into_any_element()),
            (None, Some(icon)) => Some(theme::icon(icon).size(px(32.)).into_any_element()),
            (None, None) => None,
        };
        h_flex()
            .flex_none()
            .gap_3()
            .p(px(10.))
            .rounded(px(theme::RADIUS_BOX))
            .bg(bg)
            .text_color(fg)
            .children(glyph.map(|glyph| div().flex_none().child(glyph)))
            .child(
                v_flex()
                    .min_w_0()
                    .whitespace_nowrap()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(header.title))
                    .child(div().text_size(px(12.)).child(header.detail)),
            )
    }

    /// A full-width row: icon, label, and an optional trailing hint.
    fn row(
        &self,
        row: usize,
        icon: IconName,
        label: &'static str,
        muted: bool,
        p: Palette,
    ) -> Stateful<Div> {
        h_flex()
            .id(("row", row))
            .role(Role::Button)
            .aria_label(label)
            .track_focus(&self.rows[row][0])
            .flex_none()
            .h(px(36.))
            .px(px(10.))
            .justify_between()
            .items_center()
            .rounded(px(theme::RADIUS_ROW))
            .hover(|s| s.bg(p.chip))
            .focus(|s| s.bg(p.chip))
            .child(
                h_flex()
                    .gap_2p5()
                    .items_center()
                    .child(
                        theme::icon(icon)
                            .size(px(16.))
                            .flex_none()
                            .text_color(p.ink3),
                    )
                    .child(div().when(muted, |d| d.text_color(p.ink2)).child(label)),
            )
    }

    fn pause(&self, shown: &Shown, p: Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        let held = shown.held;
        let (icon, label) = if held {
            (IconName::Play, "Resume indexing")
        } else {
            (IconName::Pause, "Pause indexing")
        };
        let until = shown
            .resume_until
            .as_ref()
            .map(|until| format!("until {until}"));
        self.row(PAUSE, icon, label, false, p)
            .children(until.map(|until| hint(until, p)))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.core.control.set_user_paused(!held);
                this.changed(cx);
            }))
    }

    /// Pauses that end by themselves.
    fn snooze(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let choices = SNOOZES
            .iter()
            .enumerate()
            .map(|(i, &(minutes, label, name))| {
                h_flex()
                    .id(("snooze", i))
                    .role(Role::Button)
                    .aria_label(name)
                    .track_focus(&self.rows[SNOOZE][i])
                    .w(px(56.))
                    .h(px(26.))
                    .justify_center()
                    .items_center()
                    .rounded(px(theme::RADIUS_ROW))
                    .border_1()
                    .border_color(p.edge)
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.ink2)
                    .hover(|s| s.bg(p.chip).text_color(p.ink))
                    .focus(|s| s.bg(p.chip).text_color(p.ink))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.core.control.snooze(Duration::from_secs(minutes * 60));
                        this.changed(cx);
                    }))
                    .child(label)
            });
        h_flex()
            .flex_none()
            .h(px(36.))
            .pl(px(10.))
            .pr_1()
            .justify_between()
            .items_center()
            .child(
                h_flex()
                    .gap_2p5()
                    .items_center()
                    .child(
                        theme::icon(IconName::Moon)
                            .size(px(16.))
                            .flex_none()
                            .text_color(p.ink3),
                    )
                    .child("Snooze"),
            )
            .child(h_flex().gap_1p5().children(choices))
    }

    fn effort(&self, shown: &Shown, p: Palette, cx: &mut Context<Self>) -> Div {
        let label = shown.block_until.as_ref().map_or_else(
            || "Indexing effort".to_string(),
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
            .on_click(cx.listener(move |this, _, _, cx| {
                // During a schedule block the pick is only until it ends, so nothing to save.
                if this.core.control.pick_effort(effort) {
                    cx.background_executor()
                        .spawn(async move {
                            if let Err(e) = config::save_key("effort", effort.name()) {
                                eprintln!("where-gemma: effort not saved: {e:#}");
                            }
                        })
                        .detach();
                }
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
                .px_1()
                .rounded(px(4.))
                .underline()
                .text_color(p.ink)
                .hover(|s| s.bg(p.chip))
                .focus(|s| s.bg(p.chip))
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
            .px(px(10.))
            .py_2()
            .gap(px(6.))
            .border_t_1()
            .border_b_1()
            .border_color(p.line)
            .child(hint(label, p))
            .child(theme::track(p).children(choices))
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .child(hint(shown.caption.clone(), p))
                    .children(link.map(|link| link.text_size(px(12.)))),
            )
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
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (left, bottom) = (self.left, self.bottom);
        let p = palette(cx);
        let shown = self.shown();
        let body = v_flex()
            .id("body")
            .flex_1()
            .min_h_0()
            .gap_0p5()
            // Only where an output is shorter than the menu: the header stays.
            .overflow_y_scroll()
            .child(
                self.row(SEARCH, IconName::Search, "Search files", false, p)
                    .children(shortcut::bound().map(|key| theme::keycap(key, p)))
                    .on_click(cx.listener(|this, _, window, cx| {
                        window.remove_window();
                        launcher::show(this.core.clone(), cx);
                    })),
            )
            .child(self.pause(&shown, p, cx))
            .child(self.snooze(p, cx))
            .child(self.effort(&shown, p, cx))
            .child(
                self.row(SETTINGS, IconName::Settings, "Settings…", false, p)
                    .on_click(cx.listener(|this, _, window, cx| {
                        window.remove_window();
                        settings_window::show(this.core.clone(), cx);
                    })),
            )
            .child(div().h(px(1.)).mx_2().my_0p5().bg(p.line))
            .child(
                self.row(QUIT, IconName::Power, "Quit where-gemma", true, p)
                    .on_click(|_, _, cx| cx.quit()),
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
            .p(px(6.))
            .gap_0p5()
            .bg(p.surface)
            .border_1()
            .border_color(p.edge)
            .rounded(px(theme::RADIUS))
            .shadow_lg()
            .occlude()
            .on_mouse_down_out(|_, window, _| window.remove_window())
            .child(self.header(shown.header, p))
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
            .on_action(cx.listener(|_, _: &Close, window, _| window.remove_window()))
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
    use super::{EFFORT, GAP, LINK, Output, QUIT, SEARCH, SETTINGS, WIDTH, locate, step};

    #[test]
    fn keys_go_around_the_rows_past_a_link_that_is_not_there() {
        assert_eq!(step(EFFORT, true, true), LINK);
        assert_eq!(step(EFFORT, true, false), SETTINGS);
        assert_eq!(step(SETTINGS, false, false), EFFORT);
        assert_eq!(step(QUIT, true, false), SEARCH);
        assert_eq!(step(SEARCH, false, false), QUIT);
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
