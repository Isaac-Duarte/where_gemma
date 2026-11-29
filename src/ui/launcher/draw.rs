//! How the launcher looks: the bar, the two bands of results, the preview beside them and the
//! panels shown before anything is typed.

use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::search::Trouble;
use super::{
    BAR_H, Body, CONTEXT, Close, FIRST_RUN_FOLDERS, FOOT_H, FindSimilar, LIST_W, Launcher, ROW_H,
    Scope, SelectNext, SelectPrev, StepBack, close,
};
use crate::config;
use crate::config::power::Mode;
use crate::desktop::tray;
use crate::index::store::Hit;
use crate::ui::notice::{Click, Notice, Tone};
use crate::ui::preview::{self, file_name, tilde};
use crate::ui::settings_window;
use crate::ui::theme::{self, Palette, RADIUS, RADIUS_ROW, palette};

impl Launcher {
    fn bar(&self, body: Body, cx: &mut Context<Self>) -> Div {
        let p = palette(cx);
        let chip = self.scope.as_ref().map(|scope| {
            let label = match scope {
                Scope::Code => "Code".to_string(),
                Scope::Similar(path) => format!("Similar to {}", file_name(path)),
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
        let chip_shown = notice.is_some();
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
                    Input::new(&self.input)
                        .appearance(false)
                        .aria_label("Search your files")
                        .text_size(px(20.)),
                ),
            )
            .children(notice.map(|n| self.status_chip(n, cx)))
            .when(body == Body::Results, |bar| {
                bar.child(
                    div()
                        .flex_none()
                        .text_size(px(12.))
                        .text_color(p.ink3)
                        .child("Esc closes"),
                )
            })
    }

    /// The collapsed bar's state chip.
    fn status_chip(&self, notice: Notice, cx: &mut Context<Self>) -> Stateful<Div> {
        let p = palette(cx);
        let (bg, fg) = match notice.tone {
            Tone::Plain => (p.well, p.ink),
            Tone::Warn => (p.warn_bg, p.warn),
            Tone::Error => (p.error_bg, p.error),
        };
        let click = notice.click;
        h_flex()
            .id("status")
            .flex_none()
            .h(px(36.))
            .px_3()
            .gap_2()
            .items_center()
            .rounded(px(RADIUS_ROW))
            .bg(bg)
            .text_color(fg)
            .text_size(px(13.))
            .font_weight(FontWeight::MEDIUM)
            .children(glyph(&notice, fg, p))
            .child(notice.chip)
            .when(click != Click::Nothing, |chip| chip.role(Role::Button))
            .on_click(cx.listener(move |this, _, window, cx| match click {
                Click::Nothing => {}
                Click::Resume => {
                    this.core.control.set_user_paused(false);
                    tray::refresh();
                    cx.notify();
                }
                Click::Settings(tab) => {
                    close(window, cx);
                    settings_window::show_tab(this.core.clone(), tab, cx);
                }
            }))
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

    fn list(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let p = palette(cx);
        let header = |title: &'static str, note: &'static str| {
            h_flex()
                .flex_none()
                .justify_between()
                .px_2()
                .pt_2()
                .pb_1()
                .text_size(px(12.))
                .text_color(p.ink3)
                .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
                .child(note)
                .into_any_element()
        };
        let rest = match self.scope {
            Some(Scope::Similar(_)) => "Similar files",
            _ if self.by_words => "Words",
            Some(Scope::Code) => "Meaning · code",
            None => "Meaning",
        };
        let mut rows = Vec::new();
        if self.names > 0 {
            rows.push(header("Names", "instant"));
        }
        for (ix, hit) in self.hits.iter().enumerate() {
            if ix == self.names {
                rows.push(header(rest, ""));
            }
            rows.push(self.row(ix, hit, cx).into_any_element());
        }
        if self.hits.len() == self.names && self.slow && self.searching() {
            rows.push(header(rest, ""));
            rows.push(
                div()
                    .flex_none()
                    .px_2p5()
                    .py_1p5()
                    .text_size(px(13.))
                    .text_color(p.ink3)
                    .child("Searching by meaning…")
                    .into_any_element(),
            );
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

    fn row(&self, ix: usize, hit: &Hit, cx: &mut Context<Self>) -> Stateful<Div> {
        let p = palette(cx);
        let selected = ix == self.selected;
        let meta = if selected { p.select_ink2 } else { p.ink3 };
        let folder = hit.path.parent().map(tilde).unwrap_or_default();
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
                        div()
                            .text_size(px(12.))
                            .text_color(meta)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis_middle()
                            .child(folder),
                    ),
            )
            .children(preview::location(&hit.path, &hit.loc).map(|loc| {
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
        let line = match () {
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
        let step = |label: &'static str| Button::new("next-step").outline().label(label);
        let step = match &self.scope {
            Some(Scope::Similar(_)) => None,
            _ if unread == 0 && !held => Some(step("Check folders").on_click(cx.listener(
                |this, _, window, cx| {
                    close(window, cx);
                    settings_window::show(this.core.clone(), cx);
                },
            ))),
            scope => {
                let (label, to) = match scope {
                    Some(Scope::Code) => ("Search documents instead", None),
                    _ => ("Search code instead", Some(Scope::Code)),
                };
                Some(step(label).on_click(cx.listener(move |this, _, _, cx| {
                    this.scope = to.clone();
                    this.clear(cx);
                    this.search(cx);
                })))
            }
        };
        v_flex()
            .flex_1()
            .min_h_0()
            .items_center()
            .justify_center()
            .px_8()
            .gap_3()
            .child(
                div()
                    .text_size(px(18.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Nothing found"),
            )
            .child(div().text_color(p.ink2).child(line))
            .children(step)
    }

    /// The footer: the indexing state, and what the keys will do.
    fn footer(&self, cx: &mut Context<Self>) -> Div {
        let p = palette(cx);
        let bar = h_flex()
            .h(px(FOOT_H))
            .flex_none()
            .px_3p5()
            .gap_4()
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
                .child(key("Ctrl ↵", "Show folder".into()));
        }
        let status = self.notice().map(|n| {
            h_flex()
                .min_w_0()
                .gap_2()
                .items_center()
                .children(glyph(&n, p.ink3, p))
                .child(div().min_w_0().truncate().child(n.foot))
        });
        let selected = self.hits.get(self.selected);
        let verb = selected.map(|hit| {
            let key = (hit.path.clone(), hit.loc.clone());
            let details = self.details.get(&key).and_then(Option::as_ref);
            details.map_or_else(|| "Open".to_string(), |d| d.verb.clone())
        });
        bar.child(div().flex_1().min_w_0().children(status))
            .children(verb.map(|verb| {
                key("↵", verb)
                    .text_color(p.ink)
                    .font_weight(FontWeight::MEDIUM)
            }))
            .when(selected.is_some(), |bar| {
                bar.child(key("Ctrl ↵", "Show in folder".into()))
                    .when(!self.core.model_missing, |bar| {
                        bar.child(key("Tab", "Similar".into()))
                    })
            })
    }

    fn results(&self, cx: &mut Context<Self>) -> Div {
        let p = palette(cx);
        let nothing = self.hits.is_empty() && !self.searching() && self.trouble.is_none();
        let panes = match &self.shown {
            _ if nothing => self.nothing(cx),
            shown => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64);
                let pane = shown.as_ref().map(|(hit, source, image)| {
                    let key = (hit.path.clone(), hit.loc.clone());
                    preview::pane(
                        preview::Shown {
                            hit,
                            image: image.clone(),
                            details: self.details.get(&key).and_then(Option::as_ref),
                            source: source.clone(),
                            query: &self.query,
                            now,
                        },
                        p,
                    )
                });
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
        };
        v_flex()
            .flex_1()
            .min_h_0()
            .children(self.trouble.as_ref().map(|t| self.banner(t, cx)))
            .child(panes)
            // With nothing found and nothing to report, there is no footer to fill.
            .when(!nothing || self.notice().is_some(), |results| {
                results.child(self.footer(cx))
            })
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
        // Pauses that a press ends; the battery's don't.
        let paused = matches!(
            s.mode,
            Mode::UserPaused | Mode::Snoozed | Mode::ScheduledOff
        );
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
                            .child(
                                div()
                                    .text_size(px(18.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Reading your files for the first time"),
                            )
                            .child(div().text_color(p.ink2).child(progress)),
                    ),
            )
            .child(
                v_flex()
                    .px_3()
                    .py_0p5()
                    .border_1()
                    .border_color(p.line)
                    .rounded(px(RADIUS_ROW))
                    .font_family(theme::MONO)
                    .text_size(px(13.))
                    .line_height(px(30.))
                    .children(
                        folders
                            .iter()
                            .take(FIRST_RUN_FOLDERS)
                            .map(|f| div().truncate().child(f.clone())),
                    )
                    .when(more > 0, |list| list.child(format!("and {more} more"))),
            )
            .child(div().text_size(px(13.)).text_color(p.ink2).child(format!(
                "You can search already; results fill in as files are read. Everything stays on \
                 this computer.{}",
                crate::desktop::shortcut::bound()
                    .map(|key| format!(" {key} opens this from anywhere."))
                    .unwrap_or_default(),
            )))
            .child(
                h_flex()
                    .gap_2()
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
                    ),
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
                panel.child(
                    div()
                        .text_size(px(13.))
                        .text_color(p.ink2)
                        .child("Name search works meanwhile."),
                )
            })
    }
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
        self.fit_height(body, window, cx);
        self.sync_placeholder(window, cx);
        self.request(window, cx);
        self.update_preview();

        v_flex()
            .key_context(CONTEXT)
            .on_action(
                cx.listener(|this, _: &SelectNext, _, cx| this.select(this.selected + 1, cx)),
            )
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| {
                this.select(this.selected.saturating_sub(1), cx)
            }))
            .on_action(cx.listener(|this, _: &Close, window, cx| match this.scope {
                Some(_) => this.step_back(window, cx),
                None => close(window, cx),
            }))
            .on_action(cx.listener(|this, _: &FindSimilar, window, cx| {
                match this.hits.get(this.selected) {
                    Some(hit) if !this.core.model_missing => {
                        this.example(hit.path.clone(), window, cx)
                    }
                    // Nothing to be similar to: Tab moves on to a panel's buttons.
                    _ => cx.propagate(),
                }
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
