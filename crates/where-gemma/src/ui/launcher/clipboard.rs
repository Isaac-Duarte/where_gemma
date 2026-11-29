//! Clipboard result rows and right-hand preview pane in the launcher.

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{Launcher, ROW_H};
use crate::clipboard::{ClipHit, ClipKind, clip_title, relative_time};
use crate::ui::preview::{self, human_size, marked, picture, sheet};
use crate::ui::theme::{self, Palette, RADIUS_ROW, palette};

const PREVIEW_MAX_CHARS: usize = 12_000;

impl Launcher {
    pub(super) fn clip_row(
        &self,
        ix: usize,
        clip: &ClipHit,
        now: i64,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let p = palette(cx);
        let selected = ix == self.selected;
        let meta = if selected { p.select_ink2 } else { p.ink3 };
        let glyph = if selected { p.select_ink } else { p.ink2 };
        let icon = match clip.kind {
            ClipKind::Image => IconName::FileImage,
            ClipKind::Text => IconName::FileText,
        };
        let sub = format!(
            "{} · {}",
            relative_time(clip.copied_at, now),
            clip_meta(clip)
        );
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
            .child(
                theme::icon(icon)
                    .size(px(18.))
                    .flex_none()
                    .text_color(glyph),
            )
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
                            .child(clip_title(clip)),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(meta)
                            .truncate()
                            .child(sub),
                    ),
            )
            .when(clip.pinned, |row| {
                row.child(
                    theme::icon(IconName::Pin)
                        .size(px(13.))
                        .flex_none()
                        .text_color(meta),
                )
            })
    }

    pub(super) fn clip_pane(&self, clip: &ClipHit, now: i64, p: Palette) -> Div {
        let rel = relative_time(clip.copied_at, now);
        let words = preview::words(&self.query);
        let q_trim = self.query.trim();
        let why = if q_trim.is_empty() {
            format!("Copied {rel}")
        } else if clip.kind == ClipKind::Text && clip_has_query(&clip.text, q_trim, &words) {
            let said: String = q_trim.chars().take(40).collect();
            format!("Text contains “{said}”")
        } else if self.by_words {
            let said: String = q_trim.chars().take(40).collect();
            format!("Text matches “{said}”")
        } else {
            "Matched by meaning".into()
        };

        let header = v_flex()
            .flex_none()
            .px_5()
            .pt_3p5()
            .pb_2p5()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(clip_title(clip)),
                    )
                    .when(clip.pinned, |row| {
                        row.child(
                            h_flex()
                                .flex_none()
                                .gap_1()
                                .items_center()
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .bg(p.chip)
                                .text_size(px(11.))
                                .text_color(p.ink2)
                                .child(theme::icon(IconName::Pin).size(px(11.)))
                                .child("Pinned"),
                        )
                    }),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(p.ink3)
                    .truncate()
                    .child(format!("Copied {rel} · {}", clip_meta(clip))),
            )
            .child(
                h_flex()
                    .mt_1()
                    .gap_1p5()
                    .items_center()
                    .text_size(px(12.))
                    .text_color(p.ink2)
                    .child(div().flex_none().size(px(8.)).rounded(px(2.)).bg(p.marker))
                    .child(div().min_w_0().truncate().child(why)),
            );

        let body = v_flex()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .px_5()
            .pb_4()
            .gap_3();

        let body = match clip.kind {
            ClipKind::Image => {
                let thumb = clip
                    .image_path
                    .as_ref()
                    .and_then(|path| self.thumbs.get(&(path.clone(), String::new())).cloned())
                    .flatten()
                    .flatten();
                body.child(match thumb {
                    Some(img) => picture(img),
                    None => sheet(p)
                        .items_center()
                        .justify_center()
                        .gap_3()
                        .child(
                            theme::icon(IconName::FileImage)
                                .size(px(44.))
                                .text_color(p.ink3),
                        )
                        .children(clip.dims.map(|(w, h)| {
                            div()
                                .font_family(theme::MONO)
                                .text_size(px(13.))
                                .text_color(p.ink3)
                                .child(format!("{w} × {h}"))
                        })),
                })
            }
            ClipKind::Text => {
                let text = truncate_chars(&clip.text, PREVIEW_MAX_CHARS);
                let multiline = text.contains('\n');
                body.child(
                    sheet(p)
                        .id("clip-preview-text")
                        .overflow_y_scroll()
                        .p_4()
                        .when(multiline, |s| {
                            s.font_family(theme::MONO)
                                .text_size(px(12.))
                                .line_height(px(20.))
                        })
                        .when(!multiline, |s| s.text_size(px(14.)).line_height(px(22.)))
                        .child(marked(text, &words, p)),
                )
            }
        };

        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(p.well)
            .child(header)
            .child(body)
    }
}

fn clip_meta(clip: &ClipHit) -> String {
    match (clip.kind, clip.dims) {
        (ClipKind::Image, Some((w, h))) => format!("{w} × {h} · {}", human_size(clip.byte_len)),
        (ClipKind::Image, None) => human_size(clip.byte_len),
        (ClipKind::Text, _) => {
            let lines = clip.text.lines().count();
            if lines > 1 {
                format!("{lines} lines · {}", human_size(clip.byte_len))
            } else {
                format!("{} chars", clip.text.chars().count())
            }
        }
    }
}

fn clip_has_query(text: &str, query: &str, words: &[String]) -> bool {
    let lower = text.to_lowercase();
    if words.is_empty() {
        query
            .split_whitespace()
            .all(|w| lower.contains(&w.to_lowercase()))
    } else {
        words.iter().any(|w| lower.contains(w.as_str()))
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((idx, _)) => format!("{}…", &text[..idx]),
        None => text.to_string(),
    }
}
