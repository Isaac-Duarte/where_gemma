//! How the launcher looks: the bar, the two bands of results, the preview beside them and the
//! panels shown before anything is typed.

use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::audition;
use super::commands::CommandAction;
use super::search::Trouble;
use super::{
    BAR_H, Body, CONTEXT, Chip, Close, CopyPath, CopySelected, FIRST_RUN_FOLDERS, FOOT_H,
    FindSimilar, LIST_W, Launcher, NextMatch, PlayAudio, PrevMatch, ROW_H, SelectNext, SelectPrev,
    StepBack, TileLeft, TileRight, ToggleActions, TogglePlayback, close,
};
use crate::config;
use crate::config::power::Mode;
use crate::desktop::apps::Kind;
use crate::desktop::tray;
use crate::index::store::{Hit, Scope};
use crate::ui::notice::{Click, Notice, Tone};
use crate::ui::preview::{self, file_name, tilde};
use crate::ui::settings_window;
use crate::ui::theme::{self, Palette, RADIUS, RADIUS_BOX, RADIUS_ROW, palette};

impl Launcher {
    fn bar(&self, body: Body, cx: &mut Context<Self>) -> Div {
        let p = palette(cx);
        let chip = self.scope.as_ref().map(|scope| {
            let label = match scope {
                Chip::Only(Scope::Code) => "Code".to_string(),
                Chip::Only(Scope::Images) => "Images".to_string(),
                Chip::Only(Scope::Audio) => "Audio".to_string(),
                Chip::Only(Scope::Video) => "Video".to_string(),
                Chip::Only(Scope::Programs) => "Programs".to_string(),
                Chip::Only(Scope::Clipboard) => "Clipboard".to_string(),
                Chip::Only(Scope::Recent) => "Recent".to_string(),
                Chip::Only(Scope::Windows) => "Windows".to_string(),
                Chip::Only(Scope::Files) => "Files".to_string(),
                Chip::Plugin { name, .. } => name.clone(),
                Chip::Similar(path) => format!("Similar to {}", file_name(path)),
                Chip::SimilarImage { .. } => "Similar to clipboard image".to_string(),
            };
            h_flex()
                .id("scope")
                .role(Role::Button)
                .aria_label("Remove search scope")
                .flex_none()
                .max_w(px(360.))
                .h(px(28.))
                .pl_2p5()
                .pr_2()
                .gap_1p5()
                .items_center()
                .rounded(px(RADIUS_ROW))
                .bg(p.chip)
                .text_size(px(13.))
                .font_weight(FontWeight::MEDIUM)
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis_middle()
                        .child(label),
                )
                .child(
                    theme::icon(IconName::Close)
                        .size(px(12.))
                        .text_color(p.ink3),
                )
                .on_click(cx.listener(|this, _, window, cx| this.step_back(window, cx)))
        });
        let notice = (body == Body::None).then(|| self.notice()).flatten();
        let chip_shown = notice.is_some() || body == Body::None;
        let launcher = cx.entity().downgrade();
        h_flex()
            .h(px(BAR_H - 2.))
            .flex_none()
            .pl_4()
            .pr(px(if chip_shown { 10. } else { 16. }))
            .gap_2p5()
            .items_center()
            .when(body != Body::None, |bar| {
                bar.border_b_1().border_color(p.line)
            })
            .child(
                theme::icon(IconName::Search)
                    .size(px(20.))
                    .text_color(p.ink3),
            )
            .children(chip)
            .child(
                div().flex_1().min_w_0().child(
                    // `Input::h` is multi-line only; override `Size::Medium` (32px, py 8px,
                    // 20px line-height) via `Styled` so 20px descenders aren't clipped.
                    Styled::h(
                        Input::new(&self.input)
                            .appearance(false)
                            .aria_label("Search your apps, settings and files")
                            .on_paste(move |item, window, cx| {
                                launcher
                                    .update(cx, |this, cx| this.handle_paste(item, window, cx))
                                    .unwrap_or(false)
                            })
                            .py_1()
                            .text_size(px(20.))
                            .line_height(px(28.)),
                        px(36.),
                    ),
                ),
            )
            .children(notice.map(|n| self.status_chip(n, cx)))
            .map(|bar| {
                if let Some(pal) = &self.palette {
                    let count = pal.commands.len();
                    let noun = if count == 1 { "command" } else { "commands" };
                    bar.child(
                        div()
                            .flex_none()
                            .text_size(px(12.))
                            .text_color(p.ink3)
                            .child(format!("{count} {noun}")),
                    )
                } else {
                    bar.child(
                        div()
                            .id("commands-hint")
                            .role(Role::Button)
                            .aria_label("Show commands and prefixes")
                            .flex_none()
                            .rounded(px(4.))
                            .hover(|el| el.bg(p.chip))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.set_query(":".into(), window, cx);
                                this.input.update(cx, |input, cx| input.focus(window, cx));
                                this.typed(window, cx);
                            }))
                            .child(theme::keycap(":", p)),
                    )
                }
            })
    }

    fn click_notice(&mut self, click: Click, window: &mut Window, cx: &mut Context<Self>) {
        match click {
            Click::Nothing => {}
            Click::Resume => {
                self.core.control.set_user_paused(false);
                tray::refresh();
                cx.notify();
            }
            Click::Settings(tab) => {
                close(window, cx);
                settings_window::show_tab(self.core.clone(), tab, cx);
            }
        }
    }

    /// The collapsed bar's state chip.
    fn status_chip(&self, notice: Notice, cx: &mut Context<Self>) -> Stateful<Div> {
        let p = palette(cx);
        let (bg, fg) = match notice.tone {
            Tone::Plain => (p.well, p.ink),
            Tone::Warn => (p.warn_bg, p.warn),
            Tone::Error => (p.error_bg, p.error),
        };
        let icon = glyph(&notice, fg, p);
        let Notice {
            chip: text,
            foot,
            click,
            ..
        } = notice;
        let icon_only = text.is_empty();
        h_flex()
            .id("status")
            .flex_none()
            .h(px(36.))
            .items_center()
            .rounded(px(RADIUS_ROW))
            .when(icon_only, |chip| {
                chip.w(px(36.))
                    .justify_center()
                    .aria_label(foot)
                    .hover(move |chip| chip.bg(p.chip))
            })
            .when(!icon_only, |chip| {
                chip.px_3()
                    .gap_2()
                    .bg(bg)
                    .text_color(fg)
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
            })
            .children(icon)
            .when(!icon_only, |chip| chip.child(text))
            .when(click != Click::Nothing, |chip| chip.role(Role::Button))
            .on_click(cx.listener(move |this, _, window, cx| this.click_notice(click, window, cx)))
    }

    fn banner(&self, trouble: &Trouble, cx: &mut Context<Self>) -> Div {
        let p = palette(cx);
        let (bg, fg) = if trouble.waiting {
            (p.warn_bg, p.warn)
        } else {
            (p.error_bg, p.error)
        };
        let detail = trouble.detail.clone();
        v_flex()
            .flex_none()
            .px_4()
            .py_2p5()
            .gap_2()
            .bg(bg)
            .text_color(fg)
            .text_size(px(13.))
            .child(
                h_flex()
                    .gap_2p5()
                    .items_center()
                    .child(
                        theme::icon(if trouble.waiting {
                            IconName::Clock
                        } else {
                            IconName::TriangleAlert
                        })
                        .size(px(16.))
                        .text_color(fg),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(trouble.headline.clone()),
                    )
                    .when(!detail.is_empty() && !trouble.waiting, |row| {
                        row.child(
                            div()
                                .id("details")
                                .role(Role::Button)
                                .flex_none()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(if self.show_detail {
                                    "Hide details"
                                } else {
                                    "Details"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_detail = !this.show_detail;
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .when(self.show_detail && !detail.is_empty(), |banner| {
                banner.child(
                    div()
                        .id("detail")
                        .max_h(px(90.))
                        .overflow_y_scroll()
                        .font_family(theme::MONO)
                        .text_size(px(12.))
                        .child(gpui_kit::base::SelectableText::new("raw-error", detail)),
                )
            })
    }

    /// What the band under the name matches is headed.
    pub(super) fn rest_title(&self) -> &'static str {
        match self.scope {
            Some(Chip::Similar(_) | Chip::SimilarImage { .. }) => "Similar files",
            Some(Chip::Only(Scope::Recent)) => "Newest first",
            _ if self.query.is_empty() && !self.by_words => "Filtered",
            _ if self.by_words => "Words",
            Some(Chip::Only(Scope::Code)) => "Meaning · code",
            Some(Chip::Only(Scope::Images)) => "Meaning · images",
            Some(Chip::Only(Scope::Audio)) => "Meaning · audio",
            Some(Chip::Only(Scope::Video)) => "Meaning · video",
            // Programs, clipboard, and plugin scopes list no files, so this is never drawn there.
            Some(
                Chip::Only(Scope::Files | Scope::Programs | Scope::Clipboard | Scope::Windows)
                | Chip::Plugin { .. },
            )
            | None => "Meaning",
        }
    }

    /// Only names are listed while the model is still at it.
    pub(super) fn meaning_pending(&self) -> bool {
        self.hits.len() == self.names && self.slow && self.searching()
    }

    fn list(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let p = palette(cx);
        let rest = self.rest_title();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let mut rows = Vec::new();
        let mut prev_plugin: Option<&str> = None;
        for (ix, ph) in self.plugin_hits.iter().enumerate() {
            if prev_plugin != Some(ph.plugin_id.as_str()) {
                let count = self.plugin_hits[ix..]
                    .iter()
                    .take_while(|hit| hit.plugin_id == ph.plugin_id)
                    .count();
                rows.push(band(ph.plugin_name.clone(), count.to_string(), p).into_any_element());
                prev_plugin = Some(&ph.plugin_id);
            }
            rows.push(self.plugin_row(ix, cx).into_any_element());
        }
        if !self.apps.is_empty() {
            let title = match () {
                _ if self.programs() => "Programs",
                _ if self.apps.iter().all(|a| a.kind != Kind::App) => "System",
                _ => "Apps",
            };
            rows.push(band(title, self.apps.len().to_string(), p).into_any_element());
        }
        for i in 0..self.apps.len() {
            let ix = self.plugin_hits.len() + i;
            rows.push(self.app_row(ix, cx).into_any_element());
        }
        if !self.clip_hits.is_empty() {
            rows.push(band("Clipboard", self.clip_hits.len().to_string(), p).into_any_element());
        }
        for (i, clip) in self.clip_hits.iter().enumerate() {
            let ix = self.plugin_hits.len() + self.apps.len() + i;
            rows.push(self.clip_row(ix, clip, now, cx).into_any_element());
        }
        if self.names > 0 {
            rows.push(band("Names", self.names.to_string(), p).into_any_element());
        }
        for (i, hit) in self.hits.iter().enumerate() {
            if i == self.names {
                let rest_count = self.hits.len().saturating_sub(self.names);
                rows.push(band(rest, rest_count.to_string(), p).into_any_element());
            }
            let ix = self.plugin_hits.len() + self.apps.len() + self.clip_hits.len() + i;
            rows.push(self.row(ix, hit, now, cx).into_any_element());
        }
        let tail =
            self.plugin_hits.len() + self.apps.len() + self.clip_hits.len() + self.hits.len();
        let mut prev_fallback: Option<&str> = None;
        for (i, ph) in self.fallback_hits.iter().enumerate() {
            if prev_fallback != Some(ph.plugin_id.as_str()) {
                let count = self.fallback_hits[i..]
                    .iter()
                    .take_while(|hit| hit.plugin_id == ph.plugin_id)
                    .count();
                rows.push(band(ph.plugin_name.clone(), count.to_string(), p).into_any_element());
                prev_fallback = Some(&ph.plugin_id);
            }
            rows.push(self.plugin_row(tail + i, cx).into_any_element());
        }
        if self.meaning_pending() {
            rows.push(band(rest, "searching", p).into_any_element());
            for (title_w, sub_w) in [(180., 120.), (148., 96.), (204., 136.)] {
                rows.push(
                    h_flex()
                        .flex_none()
                        .h(px(ROW_H))
                        .px_2p5()
                        .gap_2p5()
                        .items_center()
                        .child(div().flex_none().size(px(18.)).rounded(px(4.)).bg(p.chip))
                        .child(
                            v_flex()
                                .flex_1()
                                .gap_1p5()
                                .child(div().h(px(11.)).w(px(title_w)).rounded(px(3.)).bg(p.chip))
                                .child(div().h(px(9.)).w(px(sub_w)).rounded(px(3.)).bg(p.chip)),
                        )
                        .into_any_element(),
                );
            }
        }
        v_flex()
            .id("results")
            .track_scroll(&self.scroll)
            .overflow_y_scroll()
            .w(px(LIST_W))
            .flex_none()
            .h_full()
            .p_2()
            .gap_0p5()
            .border_r_1()
            .border_color(p.line)
            .children(rows)
    }

    fn row(&self, ix: usize, hit: &Hit, now: i64, cx: &mut Context<Self>) -> Stateful<Div> {
        let p = palette(cx);
        let selected = ix == self.selected;
        let meta = if selected { p.select_ink2 } else { p.ink3 };
        let folder = hit.path.parent().map(tilde).unwrap_or_default();
        let date = preview::short_date(hit.mtime, now);
        let active_loc = if selected {
            self.active_hit(ix).map(|h| h.loc)
        } else {
            None
        };
        let loc_str = active_loc.as_deref().unwrap_or(&hit.loc);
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
                theme::icon(preview::icon(preview::kind(&hit.path)))
                    .size(px(18.))
                    .flex_none()
                    .text_color(meta),
            )
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_0p5()
                    .line_height(px(17.))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .font_weight(FontWeight::MEDIUM)
                                    .truncate()
                                    .child(file_name(&hit.path)),
                            )
                            .when(!hit.similar.is_empty(), |title| {
                                let copies = match hit.similar.len() {
                                    1 => "+1 copy".to_string(),
                                    n => format!("+{n} copies"),
                                };
                                title.child(
                                    div()
                                        .flex_none()
                                        .text_size(px(12.))
                                        .text_color(meta)
                                        .child(copies),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1p5()
                            .text_size(px(12.))
                            .text_color(meta)
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis_middle()
                                    .child(folder.clone()),
                            )
                            .when(!date.is_empty(), |sub| {
                                let label = if folder.is_empty() {
                                    date
                                } else {
                                    format!("· {date}")
                                };
                                sub.child(div().flex_none().child(label))
                            }),
                    ),
            )
            .children(preview::location(&hit.path, loc_str).map(|loc| {
                div()
                    .flex_none()
                    .max_w(px(90.))
                    .truncate()
                    .font_family(theme::MONO)
                    .font_weight(FontWeight::MEDIUM)
                    .text_size(px(12.))
                    .text_color(meta)
                    .child(loc)
            }))
    }

    /// A finished search with nothing to show: what was looked at, and one next step.
    fn nothing(&self, cx: &mut Context<Self>) -> Div {
        let p = palette(cx);
        let status = self.core.control.status();
        let unread = status.total.saturating_sub(status.done);
        // While indexing is held back, nothing counts what is left to read.
        let held = self.notice().is_some_and(|n| n.icon.is_some()) && !self.core.model_missing;
        let programs = self.programs();
        let clipboard = self.clipboard();
        let plugin_name = match &self.scope {
            Some(Chip::Plugin { name, .. }) => Some(name.as_str()),
            _ => None,
        };
        let line = match () {
            _ if self.recent() => "No recent file matches".to_string(),
            _ if programs => "No program has that name".to_string(),
            _ if self.windows() => "No open window has that title".to_string(),
            _ if clipboard => {
                if self.query.trim().is_empty() {
                    "Copy text or a screenshot to save it in clipboard history".to_string()
                } else {
                    "No clipboard entry matches".to_string()
                }
            }
            _ if plugin_name.is_some() && self.loading => "Reading…".to_string(),
            _ if plugin_name.is_some() => {
                format!("No results from {}", plugin_name.unwrap_or_default())
            }
            _ if unread > 0 => format!(
                "{} files have not been read yet, so try again later.",
                crate::app::thousands(unread)
            ),
            _ if held => format!(
                "{}. Newer files may not have been read yet.",
                self.notice().map(|n| n.foot).unwrap_or_default()
            ),
            _ => match config::get().folders.len() {
                1 => "Looked in 1 folder".to_string(),
                n => format!("Looked in {n} folders"),
            },
        };
        let q = self.query.trim();
        let heading = if q.is_empty() {
            "Nothing found".to_string()
        } else {
            let mut shown: String = q.chars().take(48).collect();
            if q.chars().count() > 48 {
                shown.push('…');
            }
            format!("Nothing found for “{shown}”")
        };
        let mut ctas = None;
        if !matches!(self.scope, Some(Chip::Similar(_))) {
            let (label, to) = match &self.scope {
                Some(Chip::Only(Scope::Code)) => ("Search documents instead", None),
                Some(Chip::Only(_) | Chip::Plugin { .. }) => ("Search all files instead", None),
                _ => ("Search code instead", Some(Chip::Only(Scope::Code))),
            };
            let switch = Button::new("next-step")
                .primary()
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.scope = to.clone();
                    this.clear(cx);
                    this.search(cx);
                }));
            let folders = (!programs
                && !clipboard
                && !self.windows()
                && plugin_name.is_none()
                && unread == 0
                && !held)
                .then(|| {
                    Button::new("check-folders")
                        .outline()
                        .label("Check folders…")
                        .on_click(cx.listener(|this, _, window, cx| {
                            close(window, cx);
                            settings_window::show(this.core.clone(), cx);
                        }))
                });
            ctas = Some(h_flex().gap_2().child(switch).children(folders));
        }
        v_flex()
            .flex_1()
            .min_h_0()
            .items_center()
            .justify_center()
            .px_8()
            .gap_3()
            .child(
                div()
                    .max_w(px(560.))
                    .truncate()
                    .text_size(px(18.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(heading),
            )
            .child(div().text_color(p.ink2).child(line))
            .children(ctas)
    }

    /// The footer: the indexing state, and what the keys will do.
    fn footer(&self, cx: &mut Context<Self>) -> Div {
        let p = palette(cx);
        let bar = h_flex()
            .h(px(FOOT_H))
            .flex_none()
            .px_3p5()
            .gap_3()
            .items_center()
            .border_t_1()
            .border_color(p.line)
            .text_size(px(12.))
            .text_color(p.ink3);
        let key = |key: &'static str, does: String| {
            h_flex()
                .flex_none()
                .gap_1p5()
                .items_center()
                .child(theme::keycap(key, p))
                .child(does)
        };
        if let Some(error) = &self.open_error {
            let non_file = self.hit(self.selected).is_none();
            return bar
                // The panel's corners: a rounded parent doesn't clip its children's fill.
                .rounded_b(px(RADIUS - 1.))
                .bg(p.error_bg)
                .text_color(p.error)
                .text_size(px(13.))
                .child(
                    theme::icon(IconName::TriangleAlert)
                        .size(px(16.))
                        .text_color(p.error),
                )
                .child(div().flex_1().min_w_0().truncate().child(error.clone()))
                .when(!non_file, |bar| {
                    bar.child(key("Ctrl ↵", "Show folder".into()))
                });
        }
        let status = self.notice().map(|n| {
            let icon = glyph(&n, p.ink3, p);
            let Notice {
                chip, foot, click, ..
            } = n;
            let icon_only = chip.is_empty();
            h_flex()
                .id("footer-status")
                .min_w_0()
                .gap_2()
                .items_center()
                .when(icon_only, |el| {
                    el.h(px(24.))
                        .w(px(24.))
                        .justify_center()
                        .rounded(px(4.))
                        .aria_label(foot.clone())
                        .when(click != Click::Nothing, |el| {
                            el.role(Role::Button)
                                .hover(move |el| el.bg(p.chip))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.click_notice(click, window, cx)
                                }))
                        })
                })
                .children(icon)
                .when(!icon_only, |el| {
                    el.child(div().min_w_0().truncate().child(foot))
                })
        });
        if let Some(pal) = &self.palette {
            let enter_verb = pal.commands.get(self.selected).map(|cmd| match cmd.action {
                CommandAction::Filter(_) => "Prefill",
                _ => "Use",
            });
            let saved = pal
                .commands
                .get(self.selected)
                .is_some_and(|cmd| matches!(cmd.action, CommandAction::Saved(_)));
            return bar
                .child(div().flex_1().min_w_0().children(status))
                .when(saved, |bar| bar.child(key("Ctrl K", "Unpin".into())))
                .children(enter_verb.map(|verb| {
                    key("↵", verb.into())
                        .text_color(p.ink)
                        .font_weight(FontWeight::MEDIUM)
                }))
                .when(!pal.commands.is_empty(), |bar| {
                    bar.child(key("Tab", "Autofill".into()))
                })
                .child(key("Esc", "Dismiss".into()));
        }
        let plugin = self.plugin_hit(self.selected);
        let app = self.app(self.selected);
        let clip = self.clip_hit(self.selected);
        let selected = self.active_hit(self.selected);
        // The grid has no preview pane to offer it in.
        let play = self.audible().filter(|_| self.grid_shown()).map(|hit| {
            let playing = self.playing(&hit);
            let verb = if playing { "Stop" } else { "Play" };
            key(self.play_key(), verb.into())
        });
        // The list's preview pane names the selected file; the grid has only this.
        let named = selected.as_ref().filter(|_| self.grid_shown()).map(|hit| {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            let date = preview::short_date(hit.mtime, now);
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .child(
                    div()
                        .max_w(px(260.))
                        .flex_none()
                        .truncate()
                        .text_color(p.ink)
                        .font_weight(FontWeight::MEDIUM)
                        .child(file_name(&hit.path)),
                )
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis_middle()
                        .child(hit.path.parent().map(tilde).unwrap_or_default()),
                )
                .when(!date.is_empty(), |row| {
                    row.child(div().flex_none().child(format!("· {date}")))
                })
        });
        let left = match named {
            Some(named) => named.children(status.map(|s| s.flex_none().max_w(px(200.)))),
            None => div().flex_1().min_w_0().children(status),
        };
        let plugin_verb = plugin.map(|ph| match ph.item.verb.is_empty() {
            true => ph.item.action.default_verb().to_string(),
            false => ph.item.verb.clone(),
        });
        let launch = app.map(|app| app.verb());
        let clip_verb = clip.map(|_| "Copy".to_string());
        let verb = plugin_verb.or(launch).or(clip_verb).or_else(|| {
            let hit = selected.as_ref()?;
            let key = (hit.path.clone(), hit.loc.clone());
            let details = self.details.get(&key).and_then(Option::as_ref);
            Some(details.map_or_else(|| "Open".to_string(), |d| d.verb.clone()))
        });
        let plugin_secondary =
            plugin.and_then(|ph| ph.item.secondary.as_ref().map(|s| s.verb.clone()));
        let clip_secondary = clip.map(|c| if c.pinned { "Unpin" } else { "Pin" }.to_string());
        let clip_similar = clip.is_some_and(|c| {
            c.kind == crate::clipboard::ClipKind::Image
                && !self.core.model_missing
                && c.image_path.is_some()
        });
        let has_selection =
            plugin.is_some() || app.is_some() || clip.is_some() || selected.is_some();
        bar.child(left)
            .children(play)
            .children(verb.map(|verb| {
                key("↵", verb)
                    .text_color(p.ink)
                    .font_weight(FontWeight::MEDIUM)
            }))
            .children(
                plugin_secondary
                    .or(clip_secondary)
                    .map(|verb| key("Ctrl ↵", verb)),
            )
            .when(clip_similar, |bar| bar.child(key("Tab", "Similar".into())))
            .when(selected.is_some() && !self.core.model_missing, |bar| {
                bar.child(key("Tab", "Similar".into()))
            })
            .when(has_selection, |bar| {
                let open = self.actions_menu.is_some();
                bar.child(
                    div()
                        .id("actions-hint")
                        .role(Role::Button)
                        .aria_label("Open actions menu")
                        .flex_none()
                        .rounded(px(4.))
                        .when(open, |el| el.bg(p.chip).text_color(p.ink))
                        .hover(move |el| el.bg(p.chip).text_color(p.ink))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_actions(cx)))
                        .child(key("Ctrl K", "Actions".into())),
                )
            })
    }

    fn playing(&self, hit: &Hit) -> bool {
        self.audition
            .as_ref()
            .is_some_and(|a| a.key.0 == hit.path && a.key.1 == hit.loc)
    }

    /// The key that toggles playback now: Space types until the selection has been moved.
    fn play_key(&self) -> &'static str {
        match self.stepped {
            true => "Space",
            false => "Ctrl Space",
        }
    }

    /// Under a recording's preview: how to hear it, or that it is playing.
    fn audition_bar(&self, hit: &Hit, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !matches!(
            preview::kind(&hit.path),
            preview::Kind::Audio | preview::Kind::Video
        ) {
            return None;
        }
        let p = palette(cx);
        let playing = self.playing(hit);
        let from = crate::index::extract::mmss(audition::start_of(hit));
        let (icon, says) = match playing {
            true => (IconName::Square, format!("Playing from {from}")),
            false => (IconName::Play, format!("Listen from {from}")),
        };
        let bar = h_flex()
            .id("audition")
            .role(Role::Button)
            .aria_label(if playing { "Stop playback" } else { "Play" })
            .flex_none()
            .px_2p5()
            .py_1p5()
            .gap_2()
            .items_center()
            .rounded(px(RADIUS_ROW))
            .bg(if playing { p.marker } else { p.chip })
            .text_color(if playing { p.marker_ink } else { p.ink2 })
            .text_size(px(12.))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_audition(cx)))
            .child(theme::icon(icon).size(px(13.)).flex_none())
            .child(div().flex_1().min_w_0().truncate().child(says))
            .child(theme::keycap(self.play_key(), p));
        Some(bar.into_any_element())
    }

    fn results(&self, cx: &mut Context<Self>) -> Div {
        let p = palette(cx);
        let nothing = self.rows() == 0 && !self.searching() && self.trouble.is_none();
        let panes = if let Some(pal) = &self.palette {
            h_flex()
                .flex_1()
                .min_h_0()
                .items_start()
                .child(self.palette_list(pal, cx))
                .child(self.palette_pane(pal, p, cx))
        } else {
            match &self.shown {
                _ if nothing => self.nothing(cx),
                _ if self.grid_shown() => self.tiles(cx),
                shown => {
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs() as i64);
                    let file = shown.as_ref().map(|(hit, source, image)| {
                        let key = (hit.path.clone(), hit.loc.clone());
                        let count = hit.match_count();
                        let current = self.active_match.min(count.saturating_sub(1)) + 1;
                        let stepper = (count > 1).then(|| {
                            h_flex()
                                .flex_none()
                                .items_center()
                                .gap_1()
                                .text_size(px(12.))
                                .text_color(p.ink3)
                                .child(
                                    div()
                                        .id("prev-match")
                                        .role(Role::Button)
                                        .aria_label("Previous match in file")
                                        .p_0p5()
                                        .rounded(px(4.))
                                        .hover(move |el| el.bg(p.chip).text_color(p.ink))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.step_match(false, window, cx);
                                        }))
                                        .child(theme::icon(IconName::ChevronLeft).size(px(13.))),
                                )
                                .child(
                                    div()
                                        .font_family(theme::MONO)
                                        .text_size(px(11.))
                                        .child(format!("{current}/{count}")),
                                )
                                .child(
                                    div()
                                        .id("next-match")
                                        .role(Role::Button)
                                        .aria_label("Next match in file")
                                        .p_0p5()
                                        .rounded(px(4.))
                                        .hover(move |el| el.bg(p.chip).text_color(p.ink))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.step_match(true, window, cx);
                                        }))
                                        .child(theme::icon(IconName::ChevronRight).size(px(13.))),
                                )
                                .into_any_element()
                        });
                        let audition = self.audition_bar(hit, cx);
                        preview::pane(
                            preview::Shown {
                                audition,
                                hit,
                                image: image.clone(),
                                details: self.details.get(&key).and_then(Option::as_ref),
                                source: source.clone(),
                                query: &self.query,
                                now,
                                stepper,
                            },
                            p,
                        )
                    });
                    let pane = match (
                        self.plugin_hit(self.selected),
                        self.app(self.selected),
                        self.clip_hit(self.selected),
                    ) {
                        (Some(ph), _, _) => Some(self.plugin_pane(ph, p, cx)),
                        (None, Some(app), _) => Some(self.app_pane(app, p, cx)),
                        (None, None, Some(clip)) => Some(self.clip_pane(clip, now, p)),
                        (None, None, None) => file,
                    };
                    h_flex()
                        .flex_1()
                        .min_h_0()
                        .items_start()
                        .child(self.list(cx))
                        .child(match pane {
                            Some(pane) => pane,
                            None => div().flex_1().h_full().bg(p.well),
                        })
                }
            }
        };
        v_flex()
            .relative()
            .flex_1()
            .min_h_0()
            .children(self.trouble.as_ref().map(|t| self.banner(t, cx)))
            .child(panes)
            // With nothing found and nothing to report, there is no footer to fill.
            .when(
                self.palette.is_some()
                    || !nothing
                    || self.notice().is_some_and(|n| !n.chip.is_empty()),
                |results| results.child(self.footer(cx)),
            )
            .children(self.actions_overlay(cx))
    }

    fn first_run(&self, cx: &mut Context<Self>) -> Div {
        let p = palette(cx);
        let s = self.core.control.status();
        let percent = (s.done * 100).checked_div(s.total).unwrap_or(0) as u8;
        let then = match self.notice() {
            Some(n) if n.icon.is_some() => n.foot,
            _ => s
                .eta
                .map_or_else(|| "estimating…".into(), crate::app::time_left),
        };
        let progress = match s.total {
            0 => then,
            total => format!(
                "{} of {} · {then}",
                crate::app::thousands(s.done),
                crate::app::thousands(total)
            ),
        };
        let folders = &config::get().folders;
        let more = folders.len().saturating_sub(FIRST_RUN_FOLDERS);
        let visible_count = folders.len().min(FIRST_RUN_FOLDERS);
        // Pauses that a press ends; the battery's don't.
        let paused = matches!(
            s.mode,
            Mode::UserPaused | Mode::Snoozed | Mode::ScheduledOff
        );
        let row_els = folders
            .iter()
            .take(FIRST_RUN_FOLDERS)
            .enumerate()
            .map(|(i, f)| {
                let f = &f.path;
                let status = self.first_run_counts.get(f).copied();
                let missing = status == Some(None);
                let (count_text, count_color) = match status {
                    Some(None) => ("missing".to_string(), p.warn),
                    Some(Some(0)) => ("queued".to_string(), p.ink3),
                    Some(Some(1)) => ("1 file".to_string(), p.ink3),
                    Some(Some(n)) => (format!("{} files", crate::app::thousands(n)), p.ink3),
                    None => (String::new(), p.ink3),
                };
                let last = i + 1 == visible_count && more == 0;
                h_flex()
                    .h(px(34.))
                    .px_3()
                    .gap_2p5()
                    .items_center()
                    .when(!last, |r| r.border_b_1().border_color(p.line))
                    .child(
                        theme::icon(IconName::Folder)
                            .size(px(15.))
                            .flex_none()
                            .text_color(if missing { p.warn } else { p.ink3 }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(theme::MONO)
                            .text_size(px(13.))
                            .when(missing, |d| d.text_color(p.warn))
                            .child(f.clone()),
                    )
                    .when(!count_text.is_empty(), |r| {
                        r.child(
                            div()
                                .flex_none()
                                .font_family(theme::MONO)
                                .text_size(px(12.))
                                .text_color(count_color)
                                .child(count_text),
                        )
                    })
            });
        v_flex()
            .p_6()
            .gap_4()
            .child(
                h_flex()
                    .gap_4()
                    .items_center()
                    .child(theme::ring(percent, 48., p))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_size(px(18.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Reading your files for the first time"),
                            )
                            .child(div().text_color(p.ink2).child(progress))
                            .child(div().pt_0p5().text_size(px(13.)).text_color(p.ink2).child(
                                "You can search already; results fill in as files are \
                                         read. Everything stays on this computer.",
                            )),
                    ),
            )
            .child(
                v_flex()
                    .border_1()
                    .border_color(p.line)
                    .rounded(px(RADIUS_BOX))
                    .overflow_hidden()
                    .children(row_els)
                    .when(more > 0, |list| {
                        list.child(
                            h_flex()
                                .h(px(34.))
                                .px_3()
                                .items_center()
                                .text_size(px(12.))
                                .text_color(p.ink3)
                                .child(format!("and {more} more")),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("choose-folders")
                            .primary()
                            .label("Choose folders…")
                            .on_click(cx.listener(|this, _, window, cx| {
                                close(window, cx);
                                settings_window::show(this.core.clone(), cx);
                            })),
                    )
                    .child(
                        Button::new("pause")
                            .outline()
                            .label(if paused { "Resume" } else { "Pause" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.core.control.set_user_paused(!paused);
                                tray::refresh();
                                cx.notify();
                            })),
                    )
                    .children(crate::desktop::shortcut::bound().map(|key| {
                        h_flex()
                            .flex_1()
                            .justify_end()
                            .gap_1p5()
                            .items_center()
                            .text_size(px(12.))
                            .text_color(p.ink3)
                            .child(theme::keycap(key, p))
                            .child("opens anywhere")
                    })),
            )
    }

    fn no_model(&self, cx: &mut Context<Self>) -> Div {
        let p = palette(cx);
        v_flex()
            .p_6()
            .gap_3p5()
            .child(
                div()
                    .text_size(px(18.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("One file to add before searching by meaning"),
            )
            .child(
                div()
                    .text_color(p.ink2)
                    .child("Put the EmbeddingGemma 2 model here, or point to it:"),
            )
            .child(
                div()
                    .px_3()
                    .py_2p5()
                    .bg(p.well)
                    .rounded(px(RADIUS_ROW))
                    .font_family(theme::MONO)
                    .text_size(px(12.))
                    .child(tilde(&crate::app::model_path())),
            )
            .child(
                h_flex().child(
                    Button::new("choose-model")
                        .primary()
                        .label("Choose model file…")
                        .on_click(cx.listener(|this, _, window, cx| this.choose_model(window, cx))),
                ),
            )
            .when(self.core.store.chunk_count() > 0, |panel| {
                panel.child(div().text_size(px(13.)).text_color(p.ink2).child(
                    "Name search works meanwhile. A different model from before \
                             rebuilds the index.",
                ))
            })
    }
}

/// A band's heading.
pub(super) fn band(
    title: impl Into<SharedString>,
    note: impl Into<SharedString>,
    p: Palette,
) -> Div {
    h_flex()
        .flex_none()
        .justify_between()
        .px_2()
        .pt_2()
        .pb_1()
        .text_size(px(12.))
        .text_color(p.ink3)
        .child(div().font_weight(FontWeight::SEMIBOLD).child(title.into()))
        .child(note.into())
}

/// The state's glyph: a ring while indexing, else its icon.
fn glyph(notice: &Notice, color: Hsla, p: Palette) -> Option<AnyElement> {
    match (notice.progress, &notice.icon) {
        (Some(percent), _) => Some(theme::ring(percent, 16., p).into_any_element()),
        (None, Some(icon)) => Some(
            theme::icon(*icon)
                .size(px(16.))
                .text_color(color)
                .into_any_element(),
        ),
        (None, None) => None,
    }
}

impl Render for Launcher {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        let body = self.body(cx);
        self.expanded = body == Body::Results;
        if body == Body::FirstRun {
            self.refresh_first_run_counts(cx);
        }
        self.fit_height(body, window, cx);
        self.sync_placeholder(window, cx);
        self.request(window, cx);
        self.request_tiles(window, cx);
        self.update_preview();
        self.sync_audition();

        v_flex()
            .key_context(CONTEXT)
            .on_action(
                cx.listener(|this, _: &SelectNext, window, cx| this.vertical(true, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SelectPrev, window, cx| this.vertical(false, window, cx)),
            )
            .on_action(cx.listener(|this, _: &PlayAudio, _, cx| {
                // Otherwise it is a space in the query.
                match this.stepped && this.audible().is_some() {
                    true => this.toggle_audition(cx),
                    false => cx.propagate(),
                }
            }))
            .on_action(cx.listener(|this, _: &TogglePlayback, _, cx| this.toggle_audition(cx)))
            .on_action(cx.listener(|this, _: &TileLeft, _, cx| this.sideways(false, cx)))
            .on_action(cx.listener(|this, _: &TileRight, _, cx| this.sideways(true, cx)))
            .on_action(
                cx.listener(|this, _: &PrevMatch, window, cx| this.step_match(false, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &NextMatch, window, cx| this.step_match(true, window, cx)),
            )
            .on_action(cx.listener(|this, _: &ToggleActions, _, cx| this.toggle_actions(cx)))
            .on_action(cx.listener(|this, _: &Close, window, cx| {
                if this.actions_menu.is_some() {
                    this.actions_menu = None;
                    cx.notify();
                } else if this.palette.is_some() {
                    this.dismiss_palette(window, cx);
                } else if this.scope.is_some() {
                    this.step_back(window, cx);
                } else {
                    close(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FindSimilar, window, cx| {
                if this.actions_menu.is_some() {
                    return;
                }
                if this.palette.is_some() {
                    this.apply_command(this.selected, window, cx);
                    return;
                }
                if let Some(clip) = this.clip_hit(this.selected) {
                    if clip.kind == crate::clipboard::ClipKind::Image
                        && !this.core.model_missing
                        && let Some(path) = &clip.image_path
                    {
                        this.example(path.clone(), window, cx);
                    }
                    return;
                }
                match this.hit(this.selected) {
                    Some(hit) if !this.core.model_missing => {
                        this.example(hit.path.clone(), window, cx)
                    }
                    // Nothing is similar to a plugin or app, and the field keeps the keyboard.
                    _ if this.plugin_hit(this.selected).is_some()
                        || this.app(this.selected).is_some() => {}
                    // Nothing to be similar to: Tab moves on to a panel's buttons.
                    _ => cx.propagate(),
                }
            }))
            .on_action(cx.listener(|this, _: &CopySelected, window, cx| {
                if !this.input.read(cx).selected_range().is_empty() {
                    cx.propagate();
                } else {
                    this.copy_selected(false, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CopyPath, window, cx| {
                this.copy_selected(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &StepBack, window, cx| {
                if this.scope.is_some() && this.value(cx).is_empty() {
                    this.step_back(window, cx);
                } else {
                    // An ordinary Backspace.
                    cx.propagate();
                }
            }))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                if let Some(path) = paths.0.first() {
                    this.example(path.clone(), window, cx);
                }
            }))
            .drag_over::<ExternalPaths>(move |style, _, _, _| style.bg(p.chip))
            .size_full()
            .rounded(px(RADIUS))
            .overflow_hidden()
            .text_size(px(14.))
            .line_height(px(20.))
            .text_color(p.ink)
            .child(self.bar(body, cx))
            .map(|panel| match body {
                Body::None => panel,
                Body::Results => panel.child(self.results(cx)),
                Body::FirstRun => panel.child(self.first_run(cx)),
                Body::NoModel => panel.child(self.no_model(cx)),
            })
    }
}
