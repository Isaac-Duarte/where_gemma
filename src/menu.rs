//! The tray menu, drawn by the app: a transparent layer surface the size of the screen, hanging
//! from the bar, holding a small panel near the clicked icon. A click anywhere else on it closes
//! the menu; the bar stays uncovered, so a second right-click on the icon reaches it and closes too.

use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::separator::Separator;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::config::{self, Effort};
use crate::launcher::{self, accent, glass, hairline, muted, text};
use crate::power::Mode;
use crate::{Core, tray};

actions!(tray_menu, [Next, Prev, Close]);
const CONTEXT: &str = "TrayMenu";
const WIDTH: f32 = 280.;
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
    // A click low on the screen came from a bottom bar. gpui's height is at least half the real
    // one (it divides by the integer scale), so a top bar's click stays above half of it.
    // shortcut: wrong for a monitor stacked below another, until the click's output is known here.
    let height = cx.displays().iter().map(|d| d.bounds().size.height).min();
    let bottom = height.is_some_and(|h| at.1 as f32 > f32::from(h) / 2.);
    let edge = if bottom { Anchor::BOTTOM } else { Anchor::TOP };
    let options = WindowOptions {
        kind: WindowKind::LayerShell(LayerShellOptions {
            namespace: "where-gemma-menu".into(),
            layer: Layer::Overlay,
            anchor: edge | Anchor::LEFT,
            keyboard_interactivity: KeyboardInteractivity::OnDemand,
            ..Default::default()
        }),
        // Grown to the output's size once that is known. Not 0x0 for the compositor to fill: on a
        // scaled output gpui then sends a zero viewport, a protocol error that kills the app.
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            Point::default(),
            size(px(1.), px(1.)),
        ))),
        titlebar: None,
        window_background: WindowBackgroundAppearance::Transparent,
        app_id: Some(crate::APP_ID.into()),
        is_resizable: false,
        ..Default::default()
    };
    // Not `gpui_kit::open_window`: its Root frames the window and paints it, all screen of it.
    match cx.open_window(options, |window, cx| {
        cx.new(|cx| Menu::new(core, at, bottom, window, cx))
    }) {
        Ok(handle) => cx.set_global(OpenMenu(handle.into())),
        // shortcut: no layer shell, no menu; KWin and wlroots have it, GNOME has no tray anyway.
        Err(e) => eprintln!("where-gemma: can't open the tray menu: {e:#}"),
    }
}

/// The output's logical left edge and size, from gpui's, which are both divided by its integer
/// scale (the size from physical pixels, the position from logical ones).
fn output(bounds: Bounds<Pixels>, scale: f32) -> (f32, Size<Pixels>) {
    let int = scale.ceil();
    let real = |v: Pixels| px((f32::from(v) * int / scale).round());
    (
        f32::from(bounds.origin.x) * int,
        size(real(bounds.size.width), real(bounds.size.height)),
    )
}

/// The panel's left edge on an output `width` wide starting at `origin_x`. A `click` that isn't
/// on it (hosts may send zeros) means the right edge.
fn place(click: (i32, i32), origin_x: f32, width: f32) -> f32 {
    let right = (width - WIDTH - GAP).max(GAP);
    let x = click.0 as f32 - origin_x;
    if click == (0, 0) || !(0. ..=width).contains(&x) {
        return right;
    }
    (x - WIDTH / 2.).min(right).max(GAP)
}

struct Menu {
    core: Arc<Core>,
    at: (i32, i32),
    bottom: bool,
    focus: FocusHandle,
    _blur: Subscription,
    _ticker: Task<()>,
}

impl Menu {
    fn new(
        core: Arc<Core>,
        at: (i32, i32),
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
            at,
            bottom,
            focus,
            _blur: blur,
        }
    }

    fn effort(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.core.control.effort();
        let buttons = Effort::ALL.map(|effort| {
            let label = match effort {
                Effort::Low => "Low",
                Effort::Medium => "Medium",
                Effort::High => "High",
            };
            Button::new(effort.name())
                .label(label)
                .selected(effort == selected)
                .when(effort == selected, |b| b.bg(accent(0.35)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.core.control.set_effort(effort);
                    if let Err(e) = config::save_effort(effort) {
                        eprintln!("where-gemma: effort not saved: {e:#}");
                    }
                    tray::refresh();
                    cx.notify();
                }))
        });
        h_flex()
            .px_3()
            .py_1()
            .items_center()
            .justify_between()
            .child("Effort")
            .child(
                ButtonGroup::new("effort")
                    .outline()
                    .small()
                    .children(buttons),
            )
    }
}

/// A full-width row.
fn item(id: &'static str, icon: IconName, label: &'static str) -> Button {
    Button::new(id).ghost().w_full().child(
        h_flex()
            .w_full()
            .gap_3()
            .items_center()
            .child(Icon::new(icon).text_color(muted()))
            .child(label),
    )
}

impl Render for Menu {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // With several outputs, unknown until the 1x1 surface is mapped on one.
        let Some(display) = window.display(cx) else {
            return div();
        };
        // shortcut: a rotated output reports its size unrotated.
        let (origin_x, full) = output(display.bounds(), window.scale_factor());
        if window.viewport_size() != full {
            window.resize(full);
        }
        let left = place(self.at, origin_x, f32::from(full.width));
        let bottom = self.bottom;
        let paused = self.core.control.status().mode == Mode::UserPaused;
        let (pause_icon, pause_label) = if paused {
            (IconName::Play, "Resume indexing")
        } else {
            (IconName::Pause, "Pause indexing")
        };
        let separator = || Separator::horizontal().my_1();

        let panel =
            v_flex()
                .absolute()
                .left(px(left))
                .w(px(WIDTH))
                .map(|p| {
                    if bottom {
                        p.bottom(px(GAP))
                    } else {
                        p.top(px(GAP))
                    }
                })
                .p_1p5()
                .gap_0p5()
                .bg(glass())
                .border_1()
                .border_color(hairline())
                .rounded(px(launcher::RADIUS))
                .shadow_lg()
                .occlude()
                .on_mouse_down_out(|_, window, _| window.remove_window())
                .child(div().px_3().py_1().text_xs().text_color(muted()).child(
                    launcher::status_row(
                        self.core.status_line(),
                        self.core.control.status().progress(),
                    ),
                ))
                .child(separator())
                .child(
                    item("search", IconName::Search, "Search").on_click(cx.listener(
                        |this, _, window, cx| {
                            window.remove_window();
                            launcher::show(this.core.clone(), cx);
                        },
                    )),
                )
                .child(item("pause", pause_icon, pause_label).on_click(cx.listener(
                    move |this, _, window, _| {
                        this.core.control.set_user_paused(!paused);
                        tray::refresh();
                        window.remove_window();
                    },
                )))
                .child(self.effort(cx))
                .child(
                    item("settings", IconName::Settings, "Edit settings…").on_click(
                        |_, window, cx| {
                            // shortcut: opens config.toml in the default editor; the settings window
                            // replaces it (W4). Off the UI thread, as finding the app can stall.
                            cx.background_executor()
                                .spawn(async {
                                    if let Err(e) = crate::open::open(&config::path(), "") {
                                        eprintln!("where-gemma: {e:#}");
                                    }
                                })
                                .detach();
                            window.remove_window();
                        },
                    ),
                )
                .child(separator())
                .child(item("quit", IconName::Close, "Quit").on_click(|_, _, cx| cx.quit()));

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
            .text_color(text())
            .child(panel)
    }
}

#[cfg(test)]
mod tests {
    // Not `*`: gpui's own `test` attribute would come with it.
    use super::{GAP, WIDTH, output, place};
    use gpui_kit::{Bounds, point, px, size};

    #[test]
    fn menu_opens_under_the_click_and_stays_on_screen() {
        let at = |x, y, origin| place((x, y), origin, 1512.);
        let right = 1512. - WIDTH - GAP;
        assert_eq!(at(700, 18, 0.), 700. - WIDTH / 2.);
        assert_eq!(at(1500, 18, 0.), right);
        assert_eq!(at(10, 18, 0.), GAP);
        // A second monitor.
        assert_eq!(at(2212, 18, 1512.), 700. - WIDTH / 2.);
        // Nothing usable from the host: the right edge.
        assert_eq!(at(0, 0, 0.), right);
        assert_eq!(at(4000, 18, 0.), right);
        assert_eq!(place((700, 18), 0., 0.), GAP);
    }

    #[test]
    fn output_geometry_is_undone_from_gpuis() {
        // 2268x1425 pixels at 150%, at x = 1512: gpui halves both.
        let seen = Bounds::new(point(px(756.), px(0.)), size(px(1134.), px(712.5)));
        assert_eq!(output(seen, 1.5), (1512., size(px(1512.), px(950.))));
        assert_eq!(output(seen, 2.), (1512., size(px(1134.), px(713.))));
    }
}
