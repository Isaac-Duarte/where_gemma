//! The tabs' sections, the footer, and the day strip.

use std::time::SystemTime;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState, NumberInput};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{Disableable as _, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{
    BLOCK, CONTEXT, FOLDERS_TAB, Folder, INDEXING_TAB, Model, MoveDown, MoveUp, NextTab, PrevTab,
    TABS, View, unapplied, warning,
};
use crate::config::schedule;
use crate::config::{Effort, Field, Row, ThemeChoice};
use crate::desktop::open;
use crate::ui::menu::{effort_label, effort_text};
use crate::ui::theme::{self, Palette, RADIUS_BOX, RADIUS_ROW, palette};

impl View {
    fn folders(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let mut list = boxed(p);
        for (i, folder) in self.draft.folders.iter().enumerate() {
            let fact = self.facts.folders.get(folder).copied();
            let missing = fact == Some(Folder::Missing);
            let new = !self
                .saved
                .as_ref()
                .is_ok_and(|s| s.folders.contains(folder));
            let (under, count) = match (fact, self.located.get(folder)) {
                (Some(Folder::Missing), _) => (
                    Some("Not found. Kept in the list and skipped until it is back.".into()),
                    None,
                ),
                (_, Some(was)) if new => (
                    Some(format!(
                        "Was {was}. Apply indexes it here and drops the old entries."
                    )),
                    None,
                ),
                _ if new => (Some("Indexed after Apply".into()), None),
                (Some(Folder::Files(1)), _) => (None, Some("1 file".into())),
                (Some(Folder::Files(n)), _) => {
                    (None, Some(format!("{} files", crate::app::thousands(n))))
                }
                (None, _) => (None, None),
            };
            let (gone, label) = (folder.clone(), format!("Remove {folder}"));
            list = list.child(
                h_flex()
                    .min_h(px(50.))
                    .items_center()
                    .gap_3()
                    .pl(px(14.))
                    .pr_2()
                    .py(px(8.))
                    .border_b_1()
                    .border_color(p.line)
                    .when(missing, |row| row.bg(p.warn_bg).text_color(p.warn))
                    .child(
                        theme::icon(gpui_kit::assets::IconName::Folder)
                            .size(px(16.))
                            .flex_none()
                            .text_color(if missing { p.warn } else { p.ink3 }),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .font_family(theme::MONO)
                                    .text_size(px(13.))
                                    .child(folder.clone()),
                            )
                            .children(under.map(|under| {
                                div()
                                    .text_size(px(12.))
                                    .when(!missing, |line| line.text_color(p.ink3))
                                    .child(under)
                            })),
                    )
                    .children(count.map(|count| {
                        div()
                            .flex_none()
                            .font_family(theme::MONO)
                            .text_size(px(12.))
                            .text_color(p.ink3)
                            .child(count)
                    }))
                    .when(missing, |row| {
                        row.child(
                            Button::new(("locate", i))
                                .outline()
                                .label("Locate…")
                                .accessibility_label(format!("Locate {folder}"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.locate(gone.clone(), window, cx)
                                })),
                        )
                    })
                    .child(
                        Button::new(("remove-folder", i))
                            .ghost()
                            .icon(IconName::Close)
                            .accessibility_label(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.draft.folders.remove(i);
                                cx.notify();
                            })),
                    ),
            );
        }
        section(
            "Folders",
            "Indexed with everything inside. Removing one drops its files from the index on Apply. \
             Code is kept apart; reach it with code:",
            p,
        )
        .child(
            list.child(
                h_flex().px(px(14.)).py_2().child(
                    Button::new("add-folder")
                        .outline()
                        .label("Add folder…")
                        .on_click(cx.listener(|this, _, window, cx| this.add_folders(window, cx))),
                ),
            ),
        )
    }

    fn exclude(&self, fault: Option<Field>, p: Palette, cx: &mut Context<Self>) -> Div {
        let chips = self.draft.exclude.iter().enumerate().map(|(i, pattern)| {
            Button::new(("pattern", i))
                .ghost()
                .bg(p.chip)
                .label(format!("{pattern}  ✕"))
                .font_family(theme::MONO)
                .text_size(px(13.))
                .when(fault == Some(Field::Pattern(i)), |chip| {
                    chip.border_1().border_color(p.error)
                })
                .accessibility_label(format!("Remove pattern {pattern}"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.draft.exclude.remove(i);
                    cx.notify();
                }))
        });
        section(
            "Exclude",
            "Names, globs or full paths to skip, on top of hidden folders, build output and keys. \
             What they match leaves the index on Apply.",
            p,
        )
        .child(h_flex().flex_wrap().gap_2().children(chips))
        .child(
            h_flex()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .child(Input::new(&self.pattern).aria_label("New pattern to exclude")),
                )
                .child(
                    Button::new("add-pattern")
                        .outline()
                        .label("Add")
                        .on_click(cx.listener(|this, _, window, cx| this.add_pattern(window, cx))),
                ),
        )
    }

    fn effort(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let choices = Effort::ALL.into_iter().enumerate().map(|(i, effort)| {
            let on = self.draft.effort == effort;
            theme::segment(("effort", i), effort_label(effort), on, p)
                .tab_index(0)
                .flex_1()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.draft.effort = effort;
                    cx.notify();
                }))
        });
        v_flex()
            .gap_2()
            .child(title("Effort"))
            .child(theme::track(p).children(choices))
            .child(hint(
                format!(
                    "{} Used whenever no schedule block applies. Searches are never slowed.",
                    effort_text(self.draft.effort)
                ),
                p,
            ))
    }

    fn when_to_index(&self, fault: Option<Field>, p: Palette, cx: &mut Context<Self>) -> Div {
        let label = "Only when plugged in";
        let rows: Vec<Row> = self.blocks.iter().map(|b| self.row(b, cx)).collect();
        // A row that makes no sense yet covers nothing.
        let parsed: Vec<_> = rows.iter().map(|r| r.block().ok()).collect();
        let switch = h_flex()
            .gap_4()
            .px(px(14.))
            .py(px(10.))
            .border_1()
            .border_color(p.line)
            .rounded(px(8.))
            .child(
                v_flex()
                    .flex_1()
                    .child(div().font_weight(FontWeight::MEDIUM).child(label))
                    .child(hint("Nothing is indexed on battery.", p)),
            )
            .child(
                Switch::new("plugged-in-only")
                    .checked(self.draft.plugged_in_only)
                    .accessibility_label(label)
                    .on_click(cx.listener(|this, &on: &bool, _, cx| {
                        this.draft.plugged_in_only = on;
                        cx.notify();
                    })),
            );
        let mut list = boxed(p);
        if self.blocks.is_empty() {
            list = list.child(
                div()
                    .px(px(14.))
                    .py_3()
                    .border_b_1()
                    .border_color(p.line)
                    .text_size(px(13.))
                    .text_color(p.ink2)
                    .child("No blocks. The effort above applies all day."),
            );
        }
        let gone = self.removed.as_ref().map(|(i, block)| {
            let row = self.row(block, cx);
            let time = |t: &str| schedule::minutes(t).map_or_else(|| t.into(), schedule::show);
            let what = format!("Removed {}–{}.", time(&row.from), time(&row.to));
            (*i, what)
        });
        let undo = |what: String, cx: &mut Context<Self>| {
            h_flex()
                .gap_3()
                .px(px(14.))
                .py_2()
                .border_b_1()
                .border_color(p.line)
                .child(div().flex_1().child(hint(what, p)))
                .child(
                    Button::new("undo-remove")
                        .outline()
                        .track_focus(&self.undo)
                        .label("Undo")
                        .on_click(cx.listener(|this, _, window, cx| this.undo_remove(window, cx))),
                )
        };
        for i in 0..=self.blocks.len() {
            if let Some((at, what)) = &gone
                && (*at).min(self.blocks.len()) == i
            {
                list = list.child(undo(what.clone(), cx));
            }
            if let Some(row) = rows.get(i) {
                let fault = fault == Some(Field::Block(i));
                list = list.child(self.block(i, row, &parsed, fault, p, cx));
            }
        }
        let list = list.child(
            h_flex().px(px(14.)).py_2().child(
                Button::new("add-block")
                    .outline()
                    .label("Add block")
                    .on_click(cx.listener(|this, _, window, cx| this.add_block(window, cx))),
            ),
        );
        v_flex()
            .gap(px(10.))
            .child(v_flex().child(title("When to index")).child(hint(
                "Pause and snooze come first, then battery, then the schedule, then the effort \
                     above.",
                p,
            )))
            .child(switch)
            .child(
                v_flex()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Schedule"))
                    .child(hint(
                        "Every day, local time. Blocks may cross midnight. Where two overlap, the \
                         first one wins.",
                        p,
                    )),
            )
            .child(strip(&parsed, self.draft.effort, p))
            .child(list)
    }

    /// One schedule block: its times, its level, and what is wrong with it.
    fn block(
        &self,
        i: usize,
        row: &Row,
        parsed: &[Option<schedule::Block>],
        fault: bool,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let block = &self.blocks[i];
        let (id, n) = (block.id, i + 1);
        let readable = |time: &str| schedule::minutes(time).is_some();
        let time = |input: &Entity<InputState>, value: &str, end: &str| {
            div().w(px(88.)).child(
                Input::new(input)
                    .aria_label(format!("Block {n} {end}"))
                    .when(!readable(value), |input| input.border_color(p.error)),
            )
        };
        let levels = [
            None,
            Some(Effort::Low),
            Some(Effort::Medium),
            Some(Effort::High),
        ];
        let levels = levels.into_iter().enumerate().map(|(level, effort)| {
            let label = effort.map_or("Off", effort_label);
            theme::segment(("level", id * 4 + level), label, block.effort == effort, p)
                .tab_index(0)
                .w(px(52.))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.blocks[i].effort = effort;
                    cx.notify();
                }))
        });
        let next_day = parsed[i].is_some_and(|b| b.from > b.to);
        let lost = schedule::lost(parsed, i);
        let wrong = match () {
            _ if !readable(&row.from) || !readable(&row.to) => {
                Some(format!("Use a time like {}.", schedule::show(18 * 60)))
            }
            _ if parsed[i].is_none() => Some("Start and end are the same.".into()),
            _ => lost.as_ref().map(warning),
        };
        let raise = lost.is_some() && i > 0;
        let warn = wrong.map(|text| {
            h_flex()
                .gap_2()
                .ml_5()
                .px_2()
                .py_1()
                .rounded(px(RADIUS_ROW))
                .bg(p.warn_bg)
                .text_color(p.warn)
                .text_size(px(12.))
                .child(div().flex_1().min_w_0().child(text))
                .when(raise, |warn| {
                    warn.child(
                        Button::new(("raise", id))
                            .ghost()
                            .border_1()
                            .border_color(p.warn)
                            .text_color(p.warn)
                            .label("Move up")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.move_block(i, true, cx);
                                // The button may be gone; stay with the block.
                                let from = this.blocks[i - 1].from.clone();
                                from.update(cx, |input, cx| input.focus(window, cx));
                            })),
                    )
                })
        });
        v_flex()
            .id(("block", id))
            .key_context(BLOCK)
            .on_action(cx.listener(move |this, _: &MoveUp, _, cx| this.move_block(i, true, cx)))
            .on_action(cx.listener(move |this, _: &MoveDown, _, cx| this.move_block(i, false, cx)))
            .gap(px(6.))
            .pl_3()
            .pr_2()
            .py_2()
            .border_b_1()
            .border_color(if fault { p.error } else { p.line })
            .child(
                h_flex()
                    .flex_wrap()
                    .gap(px(6.))
                    .child(
                        div()
                            .w_3()
                            .font_family(theme::MONO)
                            .font_weight(FontWeight::MEDIUM)
                            .text_size(px(12.))
                            .text_color(p.ink3)
                            .child(n.to_string()),
                    )
                    .child(time(&block.from, &row.from, "starts"))
                    .child(div().text_size(px(13.)).child("to"))
                    .child(time(&block.to, &row.to, "ends"))
                    .child(
                        div()
                            .w(px(20.))
                            .text_size(px(12.))
                            .text_color(p.ink3)
                            .when(next_day, |day| day.child("+1")),
                    )
                    .child(theme::track(p).ml_auto().children(levels))
                    .child(
                        Button::new(("remove-block", id))
                            .ghost()
                            .icon(IconName::Close)
                            .accessibility_label(format!("Remove block {n}"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.remove_block(i, window, cx)
                            })),
                    ),
            )
            .children(warn)
    }

    fn battery(&self, fault: bool, p: Palette, cx: &App) -> Div {
        let unused = self.draft.plugged_in_only;
        let now = self.edited(cx);
        let valid = now.pause_below < now.full_above && now.full_above <= 100;
        let wrong = !unused && (!valid || fault);
        let level = |label: &'static str, input: &Entity<InputState>| {
            h_flex()
                .gap_3()
                .justify_between()
                .when(unused, |row| row.text_color(p.ink3))
                .child(label)
                .child(
                    h_flex()
                        .gap(px(6.))
                        .child(
                            div()
                                .w(px(120.))
                                .border_1()
                                .border_color(if wrong { p.error } else { transparent_black() })
                                .rounded(px(RADIUS_ROW))
                                .child(
                                    NumberInput::new(input)
                                        .accessibility_label(label)
                                        .disabled(unused),
                                ),
                        )
                        .child("%"),
                )
        };
        let note = match () {
            _ if unused => "Not used while “Only when plugged in” is on.",
            _ if !valid => "The pause level must be below the full-speed level.",
            _ => "Between the two, indexing is light: heavy files wait. Plugging in lifts both.",
        };
        v_flex()
            .gap_2()
            .child(title("Battery levels"))
            .child(level("Full speed on battery from", &self.full_above))
            .child(level("Pause on battery below", &self.pause_below))
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(if wrong { p.error } else { p.ink3 })
                    .child(note),
            )
    }

    fn model(&self, fault: bool, p: Palette, cx: &mut Context<Self>) -> Div {
        let found = self.facts.model.map(|model| match model {
            Model::Missing => ("Not found.", p.warn),
            Model::Found => ("✓ Found.", p.ok),
            Model::TextOnly => (
                "✓ Found. No media projector beside it: only text is searchable.",
                p.ok,
            ),
            Model::Media => (
                "✓ Found. Media projector beside it: pictures, audio and video are searchable.",
                p.ok,
            ),
        });
        section(
            "Model",
            "An EmbeddingGemma 2 GGUF. A change takes effect once where-gemma restarts. A \
             different model rebuilds the index; another quantization of the same one doesn't.",
            p,
        )
        .child(
            h_flex()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .font_family(theme::MONO)
                        .text_size(px(12.))
                        .child(
                            Input::new(&self.model)
                                .aria_label("Model file")
                                .when(fault, |input| input.border_color(p.error)),
                        ),
                )
                .child(
                    Button::new("browse-model")
                        .outline()
                        .label("Browse…")
                        .on_click(cx.listener(|this, _, window, cx| {
                            let options = PathPromptOptions {
                                files: true,
                                directories: false,
                                multiple: false,
                                prompt: Some("Use".into()),
                            };
                            this.pick(options, window, cx, |this, paths, window, cx| {
                                if let Some(path) = paths.into_iter().next() {
                                    this.model
                                        .update(cx, |input, cx| input.set_value(path, window, cx));
                                }
                            });
                        })),
                ),
        )
        .children(found.map(|(text, color)| div().text_size(px(13.)).text_color(color).child(text)))
    }

    fn appearance(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let choices = ThemeChoice::ALL.into_iter().enumerate().map(|(i, choice)| {
            let label = match choice {
                ThemeChoice::Dark => "Dark",
                ThemeChoice::Light => "Light",
                ThemeChoice::System => "System",
            };
            theme::segment(("theme", i), label, self.draft.theme == choice, p)
                .tab_index(0)
                .flex_1()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.draft.theme = choice;
                    cx.notify();
                }))
        });
        section("Theme", "System follows the desktop’s light or dark.", p)
            .child(theme::track(p).children(choices))
    }

    fn shortcut(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let key = crate::desktop::shortcut::bound();
        let hint = match key {
            Some(_) => "KDE keeps the global shortcut that opens the search.",
            None => "No shortcut is set. Give where-gemma one in System Settings.",
        };
        section("Shortcut", hint, p).child(
            h_flex()
                .gap_3()
                .children(key.map(|key| {
                    theme::keycap(key, p)
                        .px(px(10.))
                        .py(px(3.))
                        .text_size(px(13.))
                }))
                .child(
                    Button::new("shortcut")
                        .outline()
                        .label("Change in System Settings…")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.start(cx, || open::launch(&["systemsettings", "kcm_keys"]));
                        })),
                ),
        )
    }

    fn footer(&self, refused: Option<String>, p: Palette, cx: &mut Context<Self>) -> Div {
        let tabs = self.saved.as_ref().map_or_else(
            |_| Vec::new(),
            |saved| {
                let typed = !self.pattern.read(cx).value().is_empty();
                unapplied(saved, &self.edited(cx), typed)
            },
        );
        let changed = !tabs.is_empty();
        // An error stays up; "Saved" goes once there is something new to apply.
        let (note, error) = match (refused, &self.note) {
            (Some(why), _) => (why, true),
            (None, Some((message, true))) => (message.clone(), true),
            _ if changed => (format!("Unapplied: {}", tabs.join(", ")), false),
            (None, note) => (note.clone().map_or_else(String::new, |n| n.0), false),
        };
        h_flex()
            .flex_none()
            .gap_3()
            .px_6()
            .py_3()
            .border_t_1()
            .border_color(p.line)
            .bg(p.well)
            .child(
                h_flex()
                    .id("note")
                    .role(Role::Status)
                    .aria_label(note.clone())
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .text_size(px(13.))
                    .text_color(if error {
                        p.error
                    } else if changed {
                        p.ink2
                    } else {
                        p.ink3
                    })
                    .when(changed && !error, |el| {
                        el.child(div().flex_none().size(px(7.)).rounded_full().bg(p.warn))
                    })
                    .child(div().min_w_0().truncate().child(note)),
            )
            .child(
                Button::new("open-file")
                    .ghost()
                    .label("Open config file")
                    .on_click(cx.listener(Self::open_file)),
            )
            .child(
                Button::new("apply")
                    .primary()
                    .label("Apply")
                    .disabled(!changed || self.applying)
                    .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))),
            )
    }
}

/// A section's heading.
fn title(text: &'static str) -> Div {
    div()
        .text_size(px(16.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(text)
}

fn hint(text: impl Into<SharedString>, p: Palette) -> Div {
    div()
        .text_size(px(13.))
        .text_color(p.ink3)
        .child(text.into())
}

fn section(name: &'static str, about: &'static str, p: Palette) -> Div {
    v_flex().gap_2().child(title(name)).child(hint(about, p))
}

/// A bordered list.
fn boxed(p: Palette) -> Div {
    v_flex()
        .border_1()
        .border_color(p.line)
        .rounded(px(RADIUS_BOX))
        .overflow_hidden()
}

/// The day at a glance: a bar for each stretch, as tall as its level, dashed while off. It shows
/// the edit, so its effect is seen before Apply.
fn strip(blocks: &[Option<schedule::Block>], normal: Effort, p: Palette) -> impl IntoElement {
    let height = |effort: Option<Effort>| match effort {
        None => 10.,
        Some(Effort::Low) => 20.,
        Some(Effort::Medium) => 34.,
        Some(Effort::High) => 48.,
    };
    let part = |minutes: u16| relative(f32::from(minutes) / (24. * 60.));
    let mut said = Vec::new();
    let mut bars = h_flex()
        .relative()
        .items_end()
        .h(px(72.))
        .border_b_2()
        .border_color(p.ink);
    for (from, to, block) in schedule::day(blocks) {
        let effort = match block.and_then(|i| blocks[i]) {
            Some(block) => block.effort,
            None => Some(normal),
        };
        let level = effort.map_or("Off", effort_label);
        let end = schedule::show(to % (24 * 60));
        said.push(format!("{} to {end} {level}", schedule::show(from)));
        let bar = div().w_full().h(px(height(effort))).rounded_t(px(4.));
        let bar = match effort {
            None => bar.border_2().border_dashed().border_color(p.ink),
            Some(_) => bar.bg(if block.is_some() { p.ink } else { p.line }),
        };
        bars = bars.child(
            v_flex()
                .flex_none()
                .w(part(to - from))
                .px(px(1.))
                .gap_0p5()
                .items_center()
                .overflow_hidden()
                // A name needs about two hours' width.
                .when(to - from >= 130, |stretch| {
                    stretch.child(
                        div()
                            .whitespace_nowrap()
                            .text_size(px(12.))
                            .line_height(px(16.))
                            .map(|name| match block {
                                Some(_) => name.font_weight(FontWeight::SEMIBOLD),
                                None => name.text_color(p.ink3),
                            })
                            .child(level),
                    )
                })
                .child(bar),
        );
    }
    let now = schedule::minute_of_day(SystemTime::now());
    let bars = bars.child(
        div()
            .absolute()
            .left(part(now))
            .top_0()
            .bottom(px(-6.))
            .w(px(2.))
            .bg(p.error),
    );
    let ticks = [0, 6, 12, 18, 0].map(|hour| schedule::show(hour * 60));
    let key = |swatch: Div, name: String| h_flex().gap(px(6.)).child(swatch).child(name);
    let square = || div().size_3();
    v_flex()
        .id("strip")
        .role(Role::Image)
        .aria_label(format!("The day: {}", said.join("; ")))
        .gap_1()
        .child(bars)
        .child(
            h_flex()
                .justify_between()
                .font_family(theme::MONO)
                .text_size(px(12.))
                .text_color(p.ink3)
                .children(ticks),
        )
        .child(
            h_flex()
                .flex_wrap()
                .gap_x_4()
                .gap_y_1()
                .text_size(px(12.))
                .text_color(p.ink2)
                .child(key(square().rounded(px(2.)).bg(p.ink), "Block".into()))
                .child(key(
                    square().rounded(px(2.)).bg(p.line),
                    "Effort above".into(),
                ))
                .child(key(
                    square().border_2().border_dashed().border_color(p.ink),
                    "Off".into(),
                ))
                .child(key(
                    div().w(px(2.)).h_3().bg(p.error),
                    format!("Now, {}", schedule::show(now)),
                )),
        )
}

impl Render for View {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        let refused = self
            .refused
            .as_ref()
            .filter(|(at, ..)| *at == self.edited(cx))
            .map(|(_, field, why)| (*field, why.clone()));
        let fault = refused.as_ref().map(|r| r.0);
        let body = match &self.saved {
            Ok(_) => {
                // One tab stop: the arrows move along it, Enter or Space picks.
                let tabs = TabBar::new("tabs")
                    .underline()
                    .px_6()
                    .selected_index(self.tab)
                    .children(TABS.map(|name| Tab::new().label(name)))
                    .on_click(cx.listener(|this, &tab: &usize, _, cx| {
                        this.tab = tab;
                        cx.notify();
                    }));
                let sections = match self.tab {
                    FOLDERS_TAB => vec![self.folders(p, cx), self.exclude(fault, p, cx)],
                    INDEXING_TAB => vec![
                        self.effort(p, cx),
                        self.when_to_index(fault, p, cx),
                        self.battery(fault == Some(Field::Levels), p, cx),
                    ],
                    _ => vec![
                        self.model(fault == Some(Field::Model), p, cx),
                        self.appearance(p, cx),
                        self.shortcut(p, cx),
                    ],
                };
                let page = v_flex()
                    .size_full()
                    .overflow_y_scrollbar()
                    .px_6()
                    .py_5()
                    .gap_6()
                    // Not shrunk to fit: the page scrolls.
                    .children(sections.into_iter().map(|s| s.flex_none()));
                v_flex()
                    .size_full()
                    .child(tabs)
                    // Its own id, so that each tab keeps its own scroll position.
                    .child(div().id(("page", self.tab)).flex_1().min_h_0().child(page))
                    .into_any_element()
            }
            Err(e) => v_flex()
                .p_6()
                .gap_3()
                .child("config.toml has an error. Fix it by hand, then open Settings again.")
                .child(hint(e.clone(), p))
                .into_any_element(),
        };
        v_flex()
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &NextTab, _, cx| this.switch_tab(1, cx)))
            .on_action(cx.listener(|this, _: &PrevTab, _, cx| this.switch_tab(TABS.len() - 1, cx)))
            .size_full()
            .text_size(px(14.))
            .line_height(px(20.))
            .text_color(p.ink)
            .child(div().flex_1().min_h_0().child(body))
            .child(self.footer(refused.map(|r| r.1), p, cx))
    }
}
