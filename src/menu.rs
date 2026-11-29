//! The tray menu, drawn by the app: a transparent layer surface the size of the clicked output,
//! hanging from its bar, holding a small panel near the clicked icon. A click anywhere else on it
//! closes the menu; the bar stays uncovered, so a second right-click on the icon closes it too.
//!
//! The output and size are settled before the window exists and it is never resized: resizing to
//! whatever output gpui said it was on looped forever where a neighbor overlapped.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::separator::Separator;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use uuid::Uuid;

use crate::config::{self, Effort};
use crate::outputs::{self, Output};
use crate::power::Mode;
use crate::theme::{self, Palette, palette};
use crate::{Core, launcher, settings, tray};

actions!(tray_menu, [Next, Prev, Close]);
const CONTEXT: &str = "TrayMenu";
const WIDTH: f32 = 320.;
/// Between the panel and the bar or screen edge.
const GAP: f32 = 6.;

pub fn init(cx: &mut App) {
    cx.bind_keys(["down", "right", "tab"].map(|key| KeyBinding::new(key, Next, Some(CONTEXT))));
    cx.bind_keys(["up", "left", "shift-tab"].map(|key| KeyBinding::new(key, Prev, Some(CONTEXT))));
    cx.bind_keys([KeyBinding::new("escape", Close, Some(CONTEXT))]);
}

struct OpenMenu(AnyWindowHandle);
impl Global for OpenMenu {}

/// Closes the menu; false if it wasn't open.
pub fn close(cx: &mut App) -> bool {
    let Some(handle) = cx.try_global::<OpenMenu>().map(|m| m.0) else {
        return false;
    };
    // Fails once the window is gone, however it was closed.
    handle
        .update(cx, |_, window, _| window.remove_window())
        .is_ok()
}

/// Opens the menu for a click at `at` (as the tray host reports it), or closes the open one.
pub fn toggle(core: Arc<Core>, at: (i32, i32), cx: &mut App) {
    if close(cx) {
        return;
    }
    // shortcut: no layer shell, no menu; KWin and wlroots have it, GNOME has no tray anyway.
    if let Err(e) = open(core, at, cx) {
        eprintln!("where-gemma: can't open the tray menu: {e:#}");
    }
}

fn open(core: Arc<Core>, at: (i32, i32), cx: &mut App) -> Result<()> {
    let outputs = outputs::all()?;
    let (output, left, bottom) = locate(&outputs, at).context("no outputs")?;
    // gpui names a display only by a hash of the output's name.
    let uuid = Uuid::new_v5(&Uuid::NAMESPACE_DNS, output.name.as_bytes());
    let display = cx
        .displays()
        .into_iter()
        .find(|d| d.uuid().is_ok_and(|id| id == uuid))
        .with_context(|| format!("gpui has no display {}", output.name))?;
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
        app_id: Some(crate::APP_ID.into()),
        is_resizable: false,
        ..Default::default()
    };
    // Not `gpui_kit::open_window`: its Root frames the window and paints it, all screen of it.
    let handle = cx.open_window(options, |window, cx| {
        theme::follow(window, cx);
        cx.new(|cx| Menu::new(core, left, bottom, window, cx))
    })?;
    cx.set_global(OpenMenu(handle.into()));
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

struct Menu {
    core: Arc<Core>,
    /// The panel's left edge.
    left: f32,
    bottom: bool,
    focus: FocusHandle,
    _blur: Subscription,
    _ticker: Task<()>,
}

impl Menu {
    fn new(
        core: Arc<Core>,
        left: f32,
        bottom: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let blur = cx.observe_window_activation(window, |_, window, _| {
            if !window.is_window_active() {
                window.remove_window();
            }
        });
        tray::refresh();
        Self {
            _ticker: launcher::watch_status(core.clone(), cx),
            core,
            left,
            bottom,
            focus,
            _blur: blur,
        }
    }

    fn effort(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pick = cx.listener(|this, &effort: &Effort, _, cx| {
            // During a schedule block the pick is only until it ends, so nothing to save.
            if this.core.control.pick_effort(effort)
                && let Err(e) = config::save_key("effort", effort.name())
            {
                eprintln!("where-gemma: effort not saved: {e:#}");
            }
            tray::refresh();
            cx.notify();
        });
        let shown = self.core.control.shown_effort();
        row("Effort").child(effort_buttons(shown, palette(cx), pick))
    }

    /// Pauses that end by themselves; picking one closes the menu, like Pause.
    fn snooze(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pick = cx.listener(|this, &minutes: &u64, window, _| {
            this.core.control.snooze(Duration::from_secs(minutes * 60));
            tray::refresh();
            window.remove_window();
        });
        let lengths = [(30, "30 min"), (60, "1 h"), (180, "3 h")];
        row("Snooze").child(segmented("snooze", lengths, None, palette(cx), pick))
    }

    fn plugged_in_only(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let label = "Only when plugged in";
        row(label).child(
            Switch::new("plugged-in-only")
                .checked(self.core.control.plugged_in_only())
                .accessibility_label(label)
                .on_click(cx.listener(|this, &on: &bool, _, cx| {
                    this.core.control.set_plugged_in_only(on);
                    if let Err(e) = config::save_key("plugged_in_only", on) {
                        eprintln!("where-gemma: plugged_in_only not saved: {e:#}");
                    }
                    tray::refresh();
                    cx.notify();
                })),
        )
    }
}

pub fn effort_label(effort: Effort) -> &'static str {
    match effort {
        Effort::Low => "Low",
        Effort::Medium => "Medium",
        Effort::High => "High",
    }
}

/// Low, Medium and High as one segmented control.
pub fn effort_buttons(
    selected: Option<Effort>,
    p: Palette,
    pick: impl Fn(&Effort, &mut Window, &mut App) + 'static,
) -> ButtonGroup {
    let choices = Effort::ALL.map(|e| (e, effort_label(e)));
    segmented("effort", choices, selected, p, pick)
}

/// A segmented control over `choices`, each a value and its label.
pub fn segmented<T: Copy + PartialEq + 'static>(
    id: &'static str,
    choices: impl IntoIterator<Item = (T, &'static str)>,
    selected: Option<T>,
    p: Palette,
    pick: impl Fn(&T, &mut Window, &mut App) + 'static,
) -> ButtonGroup {
    let pick = Rc::new(pick);
    let buttons = choices.into_iter().map(|(value, label)| {
        let (pick, on) = (pick.clone(), selected == Some(value));
        Button::new(label)
            .label(label)
            .selected(on)
            .when(on, |b| b.bg(p.select).text_color(p.select_ink))
            .on_click(move |_, window, cx| pick(&value, window, cx))
    });
    ButtonGroup::new(id).outline().small().children(buttons)
}

/// A labelled control.
fn row(label: &'static str) -> Div {
    h_flex()
        .px_3()
        .py_1()
        .items_center()
        .justify_between()
        .child(label)
}

/// A full-width row.
fn item(id: &'static str, icon: IconName, label: &'static str, p: Palette) -> Button {
    Button::new(id).ghost().w_full().child(
        h_flex()
            .w_full()
            .gap_3()
            .items_center()
            .child(Icon::new(icon).text_color(p.ink3))
            .child(label),
    )
}

impl Render for Menu {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (left, bottom) = (self.left, self.bottom);
        let mode = self.core.control.status().mode;
        let paused = matches!(mode, Mode::UserPaused | Mode::Snoozed | Mode::ScheduledOff);
        let (pause_icon, pause_label) = if paused {
            (IconName::Play, "Resume indexing")
        } else {
            (IconName::Pause, "Pause indexing")
        };
        let separator = || Separator::horizontal().my_1();
        let p = palette(cx);

        let panel = v_flex()
            .absolute()
            .left(px(left))
            .w(px(WIDTH))
            .map(|panel| {
                if bottom {
                    panel.bottom(px(GAP))
                } else {
                    panel.top(px(GAP))
                }
            })
            .p_1p5()
            .gap_0p5()
            .bg(p.surface)
            .border_1()
            .border_color(p.edge)
            .rounded(px(theme::RADIUS))
            .shadow_lg()
            .occlude()
            .on_mouse_down_out(|_, window, _| window.remove_window())
            .child(
                div()
                    .px_3()
                    .py_1()
                    .text_xs()
                    .text_color(p.ink3)
                    .child(theme::status_row(
                        self.core.status_line(),
                        self.core.control.status().progress(),
                        p,
                    )),
            )
            .child(separator())
            .child(
                item("search", IconName::Search, "Search", p).on_click(cx.listener(
                    |this, _, window, cx| {
                        window.remove_window();
                        launcher::show(this.core.clone(), cx);
                    },
                )),
            )
            .child(
                item("pause", pause_icon, pause_label, p).on_click(cx.listener(
                    move |this, _, window, _| {
                        this.core.control.set_user_paused(!paused);
                        tray::refresh();
                        window.remove_window();
                    },
                )),
            )
            .child(self.snooze(cx))
            .child(self.effort(cx))
            .when_some(self.core.schedule_note(), |panel, note| {
                panel.child(div().px_3().text_xs().text_color(p.ink3).child(note))
            })
            .child(self.plugged_in_only(cx))
            .child(
                item("settings", IconName::Settings, "Settings…", p).on_click(cx.listener(
                    |this, _, window, cx| {
                        window.remove_window();
                        settings::show(this.core.clone(), cx);
                    },
                )),
            )
            .child(separator())
            .child(item("quit", IconName::Close, "Quit", p).on_click(|_, _, cx| cx.quit()));

        div()
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(|_, _: &Next, window, cx| window.focus_next(cx)))
            .on_action(cx.listener(|_, _: &Prev, window, cx| window.focus_prev(cx)))
            .on_action(cx.listener(|_, _: &Close, window, _| window.remove_window()))
            .size_full()
            // No Root here to set these.
            .font_family(cx.theme().font_family.clone())
            .text_sm()
            .text_color(p.ink)
            .child(panel)
    }
}

#[cfg(test)]
mod tests {
    // Not `*`: gpui's own `test` attribute would come with it.
    use super::{GAP, Output, WIDTH, locate};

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
