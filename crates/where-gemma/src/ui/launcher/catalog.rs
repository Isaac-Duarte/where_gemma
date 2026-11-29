//! The installed apps as the launcher holds them, scanned and their icons decoded off the UI
//! thread, and how an app's row and pane are drawn.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{Launcher, ROW_H};
use crate::desktop::apps::{self, App as Program, Kind};
use crate::desktop::icons::Theme;
use crate::ui::preview;
use crate::ui::theme::{self, Palette, RADIUS_ROW, palette};

/// Device pixels an icon is decoded at: enough for the pane's 48 at 1.25x and a row's 28 at 2x.
const ICON_PX: u32 = 64;

#[derive(Clone, Default)]
pub struct Catalog {
    pub apps: Arc<[Arc<Program>]>,
    theme: String,
    apps_stamp: Vec<(PathBuf, Option<SystemTime>)>,
    launches_stamp: Option<SystemTime>,
    /// By `Icon=` value.
    icons: Arc<HashMap<String, Arc<RenderImage>>>,
}

impl Global for Catalog {}

impl Catalog {
    pub(super) fn icon_image(&self, name: &str) -> Option<&Arc<RenderImage>> {
        self.icons.get(name)
    }
}

/// Looks for installed and removed apps, in the background, as the launcher opens.
pub fn rescan(cx: &mut App) {
    let old = cx.try_global::<Catalog>().cloned().unwrap_or_default();
    let svg = cx.svg_renderer();
    let new = cx
        .background_executor()
        .spawn(async move { load(&old, &svg) });
    cx.spawn(async move |cx| {
        if let Some(new) = new.await {
            cx.update(|cx| cx.set_global(new));
        }
    })
    .detach();
}

fn apps_stamp() -> Vec<(PathBuf, Option<SystemTime>)> {
    crate::desktop::data_dirs()
        .into_iter()
        .map(|d| d.join("applications"))
        .map(|p| {
            let mtime = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
            (p, mtime)
        })
        .collect()
}

fn launches_stamp() -> Option<SystemTime> {
    std::fs::metadata(crate::config::data_dir().join("launches.toml"))
        .and_then(|m| m.modified())
        .ok()
}

// shortcut: a decoded icon is kept until the theme changes or a restart, even if its file does.
fn load(old: &Catalog, svg: &SvgRenderer) -> Option<Catalog> {
    let theme_name = crate::desktop::icons::current_name();
    let apps_stamp = apps_stamp();
    let launches_stamp = launches_stamp();
    if !old.apps.is_empty() && old.theme == theme_name && old.apps_stamp == apps_stamp {
        if old.launches_stamp == launches_stamp {
            return None;
        }
        return Some(Catalog {
            apps: apps::with_uses(&old.apps).into(),
            theme: old.theme.clone(),
            apps_stamp,
            launches_stamp,
            icons: old.icons.clone(),
        });
    }
    let apps = apps::scan();
    let theme = Theme::current(ICON_PX as i32);
    let mut icons = HashMap::new();
    for app in &apps {
        if app.kind == Kind::Session || app.icon.is_empty() || icons.contains_key(&app.icon) {
            continue;
        }
        // The same image again, so its texture is reused too.
        let kept = old.icons.get(&app.icon).filter(|_| old.theme == theme.name);
        if let Some(image) = kept
            .cloned()
            .or_else(|| decode(&theme.find(&app.icon)?, svg))
        {
            icons.insert(app.icon.clone(), image);
        }
    }
    Some(Catalog {
        apps: apps.into(),
        theme: theme.name,
        apps_stamp,
        launches_stamp,
        icons: Arc::new(icons),
    })
}

fn decode(path: &Path, svg: &SvgRenderer) -> Option<Arc<RenderImage>> {
    let vector = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("svg") || e.eq_ignore_ascii_case("svgz"));
    if !vector {
        return preview::thumbnail(path, ICON_PX);
    }
    let parsed = svg.parse_svg(&std::fs::read(path).ok()?).ok()?;
    let edge = DevicePixels(ICON_PX as i32);
    svg.render_parsed(&parsed, SvgSize::Size(size(edge, edge)))
        .ok()
}

impl Launcher {
    fn app_icon(&self, app: &Program, edge: f32, color: Hsla, cx: &gpui_kit::App) -> AnyElement {
        // The themes' power icons are dark line drawings, lost on a dark panel; ours take
        // the text's colour.
        let glyph = match (app.kind, app.icon.as_str()) {
            (Kind::Session, "lock") => IconName::Lock,
            (Kind::Session, "sleep") => IconName::Moon,
            (Kind::Session, "restart") => IconName::RotateCw,
            (Kind::Session, "shut-down") => IconName::Power,
            (Kind::Session, _) => IconName::LogOut,
            _ => IconName::AppWindow,
        };
        let image = cx
            .try_global::<Catalog>()
            .and_then(|c| c.icons.get(&app.icon));
        match image {
            Some(image) => img(image.clone())
                .flex_none()
                .size(px(edge))
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            None => theme::icon(glyph)
                .flex_none()
                .size(px(edge))
                .text_color(color)
                .into_any_element(),
        }
    }

    pub(super) fn app_row(&self, ix: usize, cx: &mut Context<Self>) -> Stateful<Div> {
        let p = palette(cx);
        let app = self.app(ix).expect("app row index in bounds");
        let selected = ix == self.selected;
        let meta = if selected { p.select_ink2 } else { p.ink3 };
        let said = [&app.generic, &app.comment]
            .into_iter()
            .find(|s| !s.is_empty());
        h_flex()
            .id(ix)
            .role(Role::ListBoxOption)
            .aria_selected(selected)
            .flex_none()
            .h(px(ROW_H))
            .px_2p5()
            .gap_2p5()
            .items_center()
            .rounded(px(RADIUS_ROW))
            .when(selected, |row| row.bg(p.select).text_color(p.select_ink))
            .when(!selected, |row| row.hover(|row| row.bg(p.chip)))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select(ix, cx);
                this.open_selected(false, window, cx);
            }))
            .child(self.app_icon(app, 28., meta, cx))
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_0p5()
                    .line_height(px(17.))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .truncate()
                            .child(app.name.clone()),
                    )
                    .children(said.map(|s| {
                        div()
                            .text_size(px(12.))
                            .text_color(meta)
                            .truncate()
                            .child(s.clone())
                    })),
            )
    }

    /// Beside the list, while an app is selected.
    pub(super) fn app_pane(&self, app: &Program, p: Palette, cx: &gpui_kit::App) -> Div {
        let line = |text: &str| {
            div()
                .w_full()
                .text_center()
                .line_clamp(3)
                .child(text.to_string())
        };
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(p.well)
            .items_center()
            .justify_center()
            .px_10()
            .gap_2()
            .child(self.app_icon(app, 48., p.ink3, cx))
            .child(
                line(&app.name)
                    .mt_2()
                    .text_size(px(18.))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .when(!app.generic.is_empty(), |pane| {
                pane.child(line(&app.generic).text_color(p.ink2))
            })
            .when(!app.comment.is_empty(), |pane| {
                pane.child(line(&app.comment).text_size(px(13.)).text_color(p.ink3))
            })
    }
}
