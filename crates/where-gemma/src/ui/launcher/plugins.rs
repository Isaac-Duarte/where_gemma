//! Plugin rows, icons, and preview pane rendering in the launcher.

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use where_gemma_plugin::Preview;

use super::catalog::Catalog;
use super::{Launcher, ROW_H};
use crate::plugins::PluginHit;
use crate::ui::theme::{self, Palette, RADIUS_ROW, palette};

impl Launcher {
    pub(super) fn plugin_icon(
        &self,
        icon: &str,
        edge: f32,
        color: Hsla,
        cx: &gpui_kit::App,
    ) -> AnyElement {
        let bundled = match icon {
            "calculator" => Some(IconName::Calculator),
            "folder-git" => Some(IconName::FolderGit),
            "terminal" => Some(IconName::Terminal),
            "command" => Some(IconName::Command),
            "puzzle" => Some(IconName::Puzzle),
            "bookmark" => Some(IconName::Bookmark),
            "globe" => Some(IconName::Globe),
            "app-window" => Some(IconName::AppWindow),
            _ => None,
        };
        if let Some(name) = bundled {
            return theme::icon(name)
                .flex_none()
                .size(px(edge))
                .text_color(color)
                .into_any_element();
        }
        if !icon.is_empty()
            && let Some(image) = cx.try_global::<Catalog>().and_then(|c| c.icon_image(icon))
        {
            return img(image.clone())
                .flex_none()
                .size(px(edge))
                .object_fit(ObjectFit::Contain)
                .into_any_element();
        }
        theme::icon(IconName::Puzzle)
            .flex_none()
            .size(px(edge))
            .text_color(color)
            .into_any_element()
    }

    pub(super) fn plugin_row(&self, ix: usize, cx: &mut Context<Self>) -> Stateful<Div> {
        let p = palette(cx);
        let hit = self.plugin_hit(ix).expect("plugin row index");
        let selected = ix == self.selected;
        let meta = if selected { p.select_ink2 } else { p.ink3 };
        let glyph_color = if selected { p.select_ink } else { p.ink2 };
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
            .child(self.plugin_icon(&hit.item.icon, 20., glyph_color, cx))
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
                            .child(hit.item.title.clone()),
                    )
                    .when(!hit.item.subtitle.is_empty(), |col| {
                        col.child(
                            div()
                                .text_size(px(12.))
                                .text_color(meta)
                                .truncate()
                                .child(hit.item.subtitle.clone()),
                        )
                    }),
            )
    }

    /// Beside the list, while a plugin result is selected.
    pub(super) fn plugin_pane(&self, hit: &PluginHit, p: Palette, cx: &gpui_kit::App) -> Div {
        let base = v_flex().flex_1().min_w_0().h_full().bg(p.well).p_6();
        match &hit.item.preview {
            Some(Preview::Hero { value, detail }) => base
                .items_center()
                .justify_center()
                .px_10()
                .gap_3()
                .child(self.plugin_icon(&hit.item.icon, 40., p.ink3, cx))
                .child(
                    div()
                        .w_full()
                        .text_center()
                        .text_size(px(32.))
                        .line_height(px(38.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .line_clamp(3)
                        .child(value.clone()),
                )
                .when(!detail.is_empty(), |pane| {
                    pane.child(
                        div()
                            .w_full()
                            .text_center()
                            .text_size(px(13.))
                            .text_color(p.ink3)
                            .line_clamp(3)
                            .child(detail.clone()),
                    )
                }),
            Some(Preview::Text { text, mono }) => base
                .gap_3()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(self.plugin_icon(&hit.item.icon, 20., p.ink2, cx))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .font_weight(FontWeight::SEMIBOLD)
                                .truncate()
                                .child(hit.item.title.clone()),
                        ),
                )
                .child(
                    div()
                        .id("plugin-preview-text")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p_3()
                        .rounded(px(RADIUS_ROW))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.line)
                        .text_size(px(13.))
                        .when(*mono, |el| el.font_family(theme::MONO))
                        .child(text.clone()),
                ),
            None => base
                .items_center()
                .justify_center()
                .px_10()
                .gap_2()
                .child(self.plugin_icon(&hit.item.icon, 44., p.ink3, cx))
                .child(
                    div()
                        .w_full()
                        .text_center()
                        .mt_2()
                        .text_size(px(18.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .line_clamp(3)
                        .child(hit.item.title.clone()),
                )
                .when(!hit.item.subtitle.is_empty(), |pane| {
                    pane.child(
                        div()
                            .w_full()
                            .text_center()
                            .text_size(px(13.))
                            .text_color(p.ink3)
                            .line_clamp(3)
                            .child(hit.item.subtitle.clone()),
                    )
                }),
        }
    }
}
