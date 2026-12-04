//! The tabs' sections, the footer, and the day strip.

use std::time::SystemTime;

use chrono::{NaiveTime, Timelike as _};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState, NumberInput};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::time_field::{TimeField, TimeFieldState};
use gpui_kit::component::{Disableable as _, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{
    BLOCK, COMMANDS_TAB, CONTEXT, FOLDERS_TAB, Folder, INDEXING_TAB, Model, MoveDown, MoveUp,
    NextTab, PrevTab, TABS, View, unapplied, warning,
};
use crate::config::schedule;
use crate::config::{
    self, BUILTIN_SKIPS, Effort, Field, Kind, Kinds, Repos, Row, ThemeChoice, Verdict,
};
use crate::desktop::open;
use crate::ui::launcher::LOOKS;
use crate::ui::menu::{effort_label, effort_text};
use crate::ui::theme::{self, Palette, RADIUS_BOX, RADIUS_ROW, palette};

impl View {
    /// The Folders tab: the folders on the left, the one picked, or the rules of all, on the right.
    fn folders_tab(
        &self,
        answer: Option<Verdict>,
        fault: Option<Field>,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let pane = match self.selected {
            Some(i) if i < self.draft.folders.len() => self.folder_pane(i, fault, p, cx),
            _ => self.all_folders(fault, p, cx),
        };
        let tester = v_flex()
            .gap_2()
            .child(Input::new(&self.tester).aria_label("Why is this path in or out?"))
            .children(answer.map(|verdict| {
                let short = verdict.why.short();
                let why = short.split_once(" · ").map_or(short.as_str(), |s| s.1);
                h_flex()
                    .id("answer")
                    .role(Role::Status)
                    .aria_label(short.clone())
                    .gap_2()
                    .child(pill(verdict.index, p))
                    .child(div().min_w_0().text_size(px(13.)).child(why.to_string()))
            }));
        let pane = pane.child(
            v_flex()
                .gap_2()
                .p_3()
                .rounded(px(RADIUS_BOX))
                .bg(p.well)
                .map(|well| match self.preview(p) {
                    Some(rows) => well
                        .child(subtitle("Preview"))
                        .child(hint(
                            "A few files it reads, and the first each rule leaves out.",
                            p,
                        ))
                        .child(rows),
                    None => well.child(subtitle("Test a path")),
                })
                .child(tester),
        );
        h_flex()
            .size_full()
            .items_start()
            .child(
                div()
                    .id("folder-list")
                    .w(px(212.))
                    .h_full()
                    .flex_none()
                    .border_r_1()
                    .border_color(p.line)
                    .child(
                        self.folder_list(fault, p, cx)
                            .size_full()
                            .overflow_y_scrollbar(),
                    ),
            )
            .child(
                div()
                    // Each pick keeps its own scroll position.
                    .id(("pane", self.selected.map_or(0, |i| i + 1)))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        pane.size_full()
                            .overflow_y_scrollbar()
                            .px_5()
                            .py_4()
                            .gap_5(),
                    ),
            )
    }

    fn folder_list(&self, fault: Option<Field>, p: Palette, cx: &mut Context<Self>) -> Div {
        let row = |id: ElementId, on: bool, wrong: bool| {
            v_flex()
                .id(id)
                .role(Role::Button)
                .aria_toggled(if on { Toggled::True } else { Toggled::False })
                .tab_index(0)
                .flex_none()
                .min_h(px(50.))
                .justify_center()
                .px(px(10.))
                .py(px(6.))
                .rounded(px(RADIUS_ROW))
                .border_2()
                .border_color(if wrong { p.error } else { transparent_black() })
                .when(on, |row| row.bg(p.chip))
                .when(!on, |row| row.hover(|row| row.bg(p.well)))
                .focus_visible(|row| row.border_color(p.ink))
        };
        let sub = |text: String, color: Hsla| {
            div()
                .truncate()
                .text_size(px(12.))
                .text_color(color)
                .child(text)
        };
        let skipping = BUILTIN_SKIPS
            .iter()
            .filter(|s| !self.draft.unskip.iter().any(|u| u == *s))
            .count();
        let patterns = self.draft.exclude.len();
        let all = row("all-folders".into(), self.selected.is_none(), false)
            .child(div().font_weight(FontWeight::MEDIUM).child("All folders"))
            .child(sub(
                format!(
                    "{skipping} built-ins · {patterns} pattern{}",
                    if patterns == 1 { "" } else { "s" }
                ),
                p.ink3,
            ))
            .on_click(cx.listener(|this, _, window, cx| this.select(None, window, cx)));
        let folders = self.draft.folders.iter().enumerate().map(|(i, folder)| {
            let missing = self.facts.folders.get(&folder.path) == Some(&Folder::Missing);
            let (text, color) = match self.estimate(folder) {
                _ if missing => ("Not found".into(), p.warn),
                Some(Some(e)) => (about(e.files), p.ink3),
                _ => ("Counting…".into(), p.ink3),
            };
            let wrong =
                matches!(fault, Some(Field::Folder(f) | Field::FolderPattern(f, _)) if f == i);
            row(("folder", i).into(), self.selected == Some(i), wrong)
                .child(
                    div()
                        .truncate()
                        .font_family(theme::MONO)
                        .text_size(px(13.))
                        .child(folder.path.clone()),
                )
                .child(sub(text, color))
                .on_click(cx.listener(move |this, _, window, cx| this.select(Some(i), window, cx)))
        });
        let line = || div().flex_none().h(px(1.)).mx_1().my_1p5().bg(p.line);
        v_flex()
            .p_2()
            .gap_0p5()
            .child(all)
            .child(line())
            .children(folders)
            .when(!self.draft.folders.is_empty(), |list| list.child(line()))
            .child(
                h_flex().child(
                    Button::new("add-folder")
                        .ghost()
                        .label("Add folder…")
                        .on_click(cx.listener(|this, _, window, cx| this.add_folders(window, cx))),
                ),
            )
    }

    /// One folder's rules, and what they come to.
    fn folder_pane(
        &self,
        i: usize,
        fault: Option<Field>,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let folder = &self.draft.folders[i];
        let path = folder.path.clone();
        let missing = self.facts.folders.get(&path) == Some(&Folder::Missing);
        let new = !self
            .saved
            .as_ref()
            .is_ok_and(|s| s.folders.iter().any(|f| f.path == path));
        let estimate = self.estimate(folder).and_then(Option::as_ref);
        let summary = match estimate {
            _ if missing => "Not found. Kept in the list and skipped until it is back.".into(),
            None => "Counting…".into(),
            Some(e) => {
                let mut parts = vec![about(e.files)];
                match e.repos {
                    0 => {}
                    1 => parts.push("1 repo".into()),
                    n => parts.push(format!("{n} repos")),
                }
                if !e.skipped.is_empty() {
                    let skipped: Vec<String> = e
                        .skipped
                        .iter()
                        .take(4)
                        .map(|(label, n)| format!("{label} {}", crate::app::thousands(*n)))
                        .collect();
                    parts.push(format!("skipped: {}", skipped.join(", ")));
                }
                parts.join(" · ")
            }
        };
        let note = match (self.located.get(&path), estimate) {
            (Some(was), _) if new => Some(format!(
                "Was {was}. Apply indexes it here and drops the old entries."
            )),
            (_, Some(e)) if new && e.repos > 0 => {
                let found = match e.repos {
                    1 => "1 git repository found.".to_string(),
                    n => format!("{n} git repositories found."),
                };
                Some(match folder.repos {
                    Repos::Index => {
                        format!("{found} Their .git folders and gitignored files are skipped.")
                    }
                    Repos::Skip => format!("{found} Nothing inside them is indexed."),
                })
            }
            _ if new => Some("Indexed after Apply.".into()),
            _ => None,
        };
        let gone = path.clone();
        let header = h_flex()
            .gap_2()
            .items_start()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .font_family(theme::MONO)
                    .font_weight(FontWeight::MEDIUM)
                    .text_size(px(15.))
                    .child(path.clone()),
            )
            .when(missing, |header| {
                header.child(
                    Button::new("locate")
                        .outline()
                        .label("Locate…")
                        .accessibility_label(format!("Locate {path}"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.locate(gone.clone(), window, cx)
                        })),
                )
            })
            .child(
                Button::new("remove-folder")
                    .outline()
                    .label("Remove")
                    .accessibility_label(format!("Remove {path}"))
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.remove_folder(i, window, cx)),
                    ),
            );
        let head = v_flex()
            .gap_1()
            .child(header)
            .child(
                div()
                    .id("summary")
                    .role(Role::Status)
                    .text_size(px(13.))
                    .text_color(if missing { p.warn } else { p.ink2 })
                    .child(summary),
            )
            .children(note.map(|note| hint(note, p)));

        let preset = PRESETS.iter().position(|(_, kinds)| *kinds == folder.kinds);
        let presets = PRESETS.iter().enumerate().map(|(n, &(label, kinds))| {
            theme::segment(("preset", n), label, preset == Some(n), p)
                .tab_index(0)
                .flex_1()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.draft.folders[i].kinds = kinds;
                    cx.notify();
                }))
        });
        let kinds = Kind::ALL.into_iter().map(|kind| {
            let on = folder.kinds[kind as usize];
            toggle(("kind", kind as usize), kind.label(), on, p).on_click(cx.listener(
                move |this, _, _, cx| {
                    let kinds = &mut this.draft.folders[i].kinds;
                    kinds[kind as usize] = !kinds[kind as usize];
                    cx.notify();
                },
            ))
        });
        let what = v_flex()
            .gap_2()
            .child(subtitle("What to index"))
            .child(theme::track(p).children(presets))
            .child(h_flex().flex_wrap().gap_2().children(kinds))
            .when(!folder.kinds.contains(&true), |what| {
                what.child(
                    div()
                        .text_size(px(13.))
                        .text_color(p.error)
                        .child("Pick a kind of file to index."),
                )
            });

        let limited = folder.depth.is_some();
        let depths = [("Unlimited", false), ("Limit", true)]
            .into_iter()
            .enumerate();
        let depths = depths.map(|(n, (label, limit))| {
            theme::segment(("depth", n), label, limited == limit, p)
                .tab_index(0)
                .px_3()
                .on_click(cx.listener(move |this, _, _, cx| {
                    let levels = this.depth.read(cx).value().trim().parse().ok();
                    this.draft.folders[i].depth =
                        limit.then(|| levels.filter(|n| *n >= 1).unwrap_or(3));
                    cx.notify();
                }))
        });
        let depth = v_flex().gap_2().child(subtitle("Depth")).child(
            h_flex()
                .gap_2()
                .child(theme::track(p).children(depths))
                .child(
                    div().w(px(120.)).child(
                        NumberInput::new(&self.depth)
                            .accessibility_label("Levels")
                            .disabled(!limited),
                    ),
                )
                .child(div().text_size(px(13.)).text_color(p.ink3).child("levels")),
        );

        let repos = [("Index", Repos::Index), ("Skip", Repos::Skip)]
            .into_iter()
            .enumerate()
            .map(|(n, (label, repos))| {
                theme::segment(("repos", n), label, folder.repos == repos, p)
                    .tab_index(0)
                    .flex_1()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.draft.folders[i].repos = repos;
                        cx.notify();
                    }))
            });
        let git = v_flex()
            .gap_2()
            .child(subtitle("Git repositories"))
            .child(theme::track(p).children(repos))
            .child(hint(
                match folder.repos {
                    Repos::Index => {
                        ".git folders are never read. Files .gitignore lists are skipped."
                    }
                    Repos::Skip => "Nothing inside a git repository is indexed.",
                },
                p,
            ));

        let chips = folder.exclude.iter().enumerate().map(|(j, pattern)| {
            Button::new(("folder-pattern", j))
                .ghost()
                .bg(p.chip)
                .label(format!("{pattern}  ✕"))
                .font_family(theme::MONO)
                .text_size(px(13.))
                .when(fault == Some(Field::FolderPattern(i, j)), |chip| {
                    chip.border_1().border_color(p.error)
                })
                .accessibility_label(format!("Remove pattern {pattern}"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.draft.folders[i].exclude.remove(j);
                    cx.notify();
                }))
        });
        let exclude = v_flex()
            .gap_2()
            .child(subtitle("Folder excludes"))
            .child(hint("Names, globs or paths, rooted at this folder.", p))
            .when(!folder.exclude.is_empty(), |list| {
                list.child(h_flex().flex_wrap().gap_2().children(chips))
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(
                        Input::new(&self.folder_pattern).aria_label("New pattern to exclude here"),
                    ))
                    .child(
                        Button::new("add-folder-pattern")
                            .outline()
                            .label("Add")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_folder_pattern(window, cx)
                            })),
                    ),
            );
        v_flex()
            .child(head)
            .child(what)
            .child(depth)
            .child(git)
            .child(exclude)
    }

    /// The selected folder's samples: a few files read, and the first each rule leaves out.
    fn preview(&self, p: Palette) -> Option<Div> {
        let folder = self.draft.folders.get(self.selected?)?;
        let root = config::untilde(&folder.path);
        let rows = match self.estimate(folder)? {
            None => vec![hint("Counting…", p).px_3().py_2()],
            Some(e) if e.samples.is_empty() => vec![hint("Nothing in it yet.", p).px_3().py_2()],
            Some(e) => e
                .samples
                .iter()
                .map(|(path, verdict)| {
                    let short = verdict.why.short();
                    let why = short.split_once(" · ").map_or(short.as_str(), |s| s.1);
                    let shown = path.strip_prefix(&root).unwrap_or(path);
                    h_flex()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .border_b_1()
                        .border_color(p.line)
                        .child(pill(verdict.index, p))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis_start()
                                .font_family(theme::MONO)
                                .text_size(px(12.))
                                .child(shown.display().to_string()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .max_w(px(220.))
                                .truncate()
                                .text_size(px(12.))
                                .text_color(p.ink3)
                                .child(why.to_string()),
                        )
                })
                .collect(),
        };
        Some(boxed(p).bg(p.surface).children(rows))
    }

    /// Rules for every folder: the built-in skips, the global patterns.
    fn all_folders(&self, fault: Option<Field>, p: Palette, cx: &mut Context<Self>) -> Div {
        let wrong = match fault {
            Some(Field::Unskip(j)) => self.draft.unskip.get(j).map(String::as_str),
            _ => None,
        };
        let skips = BUILTIN_SKIPS.into_iter().enumerate().map(|(n, name)| {
            let skipping = !self.draft.unskip.iter().any(|u| u == name);
            toggle(("skip", n), name, skipping, p)
                .font_family(theme::MONO)
                .when(wrong == Some(name), |chip| {
                    chip.border_1().border_color(p.error)
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    let unskip = &mut this.draft.unskip;
                    match unskip.iter().position(|u| u == name) {
                        Some(at) => {
                            unskip.remove(at);
                        }
                        None => unskip.push(name.to_string()),
                    }
                    cx.notify();
                }))
        });
        let locked = [".git", "Hidden files", "Secret files"].map(|name| {
            h_flex()
                .id(name)
                .role(Role::Image)
                .aria_label(format!("{name}, always skipped"))
                .gap_1p5()
                .h(px(32.))
                .px_2()
                .rounded(px(RADIUS_ROW))
                .bg(p.chip)
                .text_size(px(13.))
                .text_color(p.ink2)
                .child(
                    theme::icon(gpui_kit::assets::IconName::Lock)
                        .size(px(12.))
                        .text_color(p.ink3),
                )
                .child(name)
        });
        let skips = v_flex()
            .gap_2()
            .child(subtitle("Built-in skips"))
            .child(hint(
                "Pressed ones are skipped in every folder. Press one to walk it.",
                p,
            ))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .children(skips)
                    .children(locked),
            )
            .child(hint(
                "Always skipped: .git, names starting with a dot, and files that look like keys or \
                 passwords.",
                p,
            ));
        v_flex()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("All folders"),
                    )
                    .child(hint("Rules here apply to every folder.", p)),
            )
            .child(skips)
            .child(self.exclude(fault, p, cx))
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
            if i < self.blocks.len() {
                let fault = fault == Some(Field::Block(i));
                list = list.child(self.block(i, &parsed, fault, p, cx));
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
        parsed: &[Option<schedule::Block>],
        fault: bool,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let block = &self.blocks[i];
        let (id, n) = (block.id, i + 1);
        let from = self.time(&block.from, ("from", id), format!("Block {n} starts"), cx);
        let to = self.time(&block.to, ("to", id), format!("Block {n} ends"), cx);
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
                                from.update(cx, |field, cx| field.focus(window, cx));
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
                    .child(from)
                    .child(div().text_size(px(13.)).child("to"))
                    .child(to)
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

    /// One end of a block: a field to type the time in, and a clock to pick it with the mouse.
    fn time(
        &self,
        field: &Entity<TimeFieldState>,
        id: impl Into<ElementId>,
        label: String,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (view, time) = (cx.entity().downgrade(), field.clone());
        let clock = Popover::new("clock")
            .trigger(
                Button::new("clock-button")
                    .ghost()
                    .icon(theme::icon(Lucide::Clock))
                    .accessibility_label(format!("Pick when {}", label.to_lowercase())),
            )
            .content(move |_, _, cx| {
                let p = palette(cx);
                let now = time.read(cx).time();
                let popover = cx.entity();
                let cell =
                    |id: (&'static str, usize), text: String, at: Option<NaiveTime>, close| {
                        let (view, time, popover) = (view.clone(), time.clone(), popover.clone());
                        let at = at.unwrap_or(now);
                        theme::segment(id, text, at == now, p)
                            .tab_index(0)
                            .w(px(52.))
                            .on_click(move |_, window, cx| {
                                time.update(cx, |time, cx| time.set_time(at, window, cx));
                                _ = view.update(cx, |_, cx| cx.notify());
                                if close {
                                    popover.update(cx, |popover, cx| popover.dismiss(window, cx));
                                }
                            })
                    };
                // Picking an hour keeps the minute; picking a minute is the last step.
                let hours = (0..24u16).map(|h| {
                    let at = now.with_hour(h.into());
                    cell(("hour", h.into()), schedule::show_hour(h), at, false)
                });
                let minutes = [0u16, 15, 30, 45].map(|m| {
                    let at = now.with_minute(m.into());
                    cell(("minute", m.into()), format!("{m:02}"), at, true).flex_1()
                });
                v_flex()
                    .gap_2()
                    .child(div().grid().grid_cols(6).gap_0p5().children(hours))
                    .child(theme::track(p).children(minutes))
            });
        h_flex()
            .id(id)
            .role(Role::Group)
            .aria_label(label)
            .child(TimeField::new(field))
            .child(clock)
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

    /// One row per launcher command: its triggers as chips, a field to add one, and Reset.
    /// `fault` is the refused row and why.
    fn triggers_section(
        &self,
        fault: Option<(usize, String)>,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let rows = LOOKS
            .into_iter()
            .enumerate()
            .map(|(i, (name, icon, title, about))| {
                let triggers = self.triggers(i);
                let changed = self.draft.triggers.contains_key(name);
                let why = fault.as_ref().filter(|f| f.0 == i).map(|f| f.1.clone());
                let chips = triggers.iter().enumerate().map(|(j, t)| {
                    let left = triggers.iter().filter(|o| *o != t).cloned().collect();
                    Button::new(("trigger", i * 100 + j))
                        .ghost()
                        .bg(p.chip)
                        .label(format!("{t}  ✕"))
                        .font_family(theme::MONO)
                        .text_size(px(13.))
                        .accessibility_label(format!("Remove trigger {t} of {title}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_triggers(i, Vec::clone(&left), cx);
                        }))
                });
                h_flex()
                    .gap_3()
                    .items_start()
                    .px_3()
                    .py_2p5()
                    .when(i > 0, |row| row.border_t_1().border_color(p.line))
                    .when(why.is_some(), |row| row.bg(p.error.opacity(0.06)))
                    .child(
                        theme::icon(icon)
                            .size(px(18.))
                            .mt_1()
                            .flex_none()
                            .text_color(p.ink2),
                    )
                    .child(
                        v_flex()
                            .w(px(190.))
                            .flex_none()
                            .child(div().font_weight(FontWeight::MEDIUM).child(title))
                            .child(div().text_size(px(12.)).text_color(p.ink3).child(about)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1p5()
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .items_center()
                                    .children(chips)
                                    // Together, so a wrap doesn't part them.
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .child(
                                                div().w(px(100.)).child(
                                                    Input::new(&self.trigger_inputs[i])
                                                        .font_family(theme::MONO)
                                                        .aria_label(format!(
                                                            "New trigger for {title}"
                                                        ))
                                                        .when(why.is_some(), |input| {
                                                            input.border_color(p.error)
                                                        }),
                                                ),
                                            )
                                            .child(
                                                Button::new(("add-trigger", i))
                                                    .outline()
                                                    .label("Add")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.add_trigger(i, window, cx)
                                                        },
                                                    )),
                                            ),
                                    ),
                            )
                            .children(why.map(|why| {
                                div().text_size(px(12.)).text_color(p.error).child(why)
                            })),
                    )
                    .when(changed, |row| {
                        row.child(
                            div()
                                .id(("reset-trigger", i))
                                .role(Role::Button)
                                .aria_label(format!("Reset the triggers of {title}"))
                                .flex_none()
                                .mt_1()
                                .underline()
                                .text_size(px(12.))
                                .text_color(p.ink2)
                                .hover(|s| s.text_color(p.ink))
                                .child("Reset")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.draft.triggers.remove(name);
                                    cx.notify();
                                })),
                        )
                    })
            });
        section(
            "Command triggers",
            "What each launcher command is typed as. The first is the one shown. Each starts with \
             : and is unique, search engine and plugin prefixes included.",
            p,
        )
        .child(boxed(p).children(rows))
    }

    /// How many more files the draft indexes than are indexed now, by the folders counted.
    fn more_files(&self) -> usize {
        self.draft
            .folders
            .iter()
            .filter_map(|f| {
                let indexed = match self.facts.folders.get(&f.path)? {
                    Folder::Files(n) => *n,
                    Folder::Missing => return None,
                };
                let estimate = self.estimate(f)?.as_ref()?;
                Some(estimate.files.saturating_sub(indexed))
            })
            .sum()
    }

    fn footer(&self, refused: Option<String>, p: Palette, cx: &mut Context<Self>) -> Div {
        let tabs = self.saved.as_ref().map_or_else(
            |_| Vec::new(),
            |saved| {
                let typed = !self.pattern.read(cx).value().is_empty()
                    || !self.folder_pattern.read(cx).value().is_empty();
                unapplied(saved, &self.edited(cx), typed)
            },
        );
        let changed = !tabs.is_empty();
        // An error stays up; "Saved" goes once there is something new to apply.
        let (note, error) = match (refused, &self.note) {
            (Some(why), _) => (why, true),
            (None, Some((message, true))) => (message.clone(), true),
            _ if changed => {
                let mut note = format!("Unapplied: {}", tabs.join(", "));
                let more = self.more_files();
                if tabs.contains(&TABS[FOLDERS_TAB]) && more > 0 {
                    note += &format!(" · {} to index after Apply", about(more));
                }
                (note, false)
            }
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

/// The kinds each preset sets, by `Kind as usize`.
const PRESETS: [(&str, Kinds); 4] = [
    ("Everything", [true; 6]),
    ("Documents", [true, false, false, false, false, true]),
    ("Media", [false, false, true, true, true, false]),
    ("Code", [true, true, false, false, false, false]),
];

/// "~1 file", "~8,412 files".
fn about(n: usize) -> String {
    let s = if n == 1 { "" } else { "s" };
    format!("~{} file{s}", crate::app::thousands(n))
}

/// A heading within a pane.
fn subtitle(text: &'static str) -> Div {
    div().font_weight(FontWeight::SEMIBOLD).child(text)
}

/// "In" or "Out", for a path the rules judged.
fn pill(index: bool, p: Palette) -> Div {
    div()
        .flex_none()
        .flex()
        .justify_center()
        .w(px(34.))
        .rounded(px(4.))
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .when(index, |pill| pill.bg(p.ok.opacity(0.15)).text_color(p.ok))
        .when(!index, |pill| pill.bg(p.chip).text_color(p.ink3))
        .child(if index { "In" } else { "Out" })
}

/// A chip that is on or off, ticked while on.
fn toggle(id: impl Into<ElementId>, label: &'static str, on: bool, p: Palette) -> Button {
    let chip = Button::new(id)
        .ghost()
        .toggled(on)
        .label(label)
        .text_size(px(13.));
    if on {
        chip.bg(p.chip).icon(IconName::Check)
    } else {
        chip.border_1().border_color(p.line).text_color(p.ink3)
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
                let tabs = div().px_4().py_3().child(theme::track(p).children(
                    TABS.into_iter().enumerate().map(|(i, name)| {
                        theme::segment(("tab", i), name, self.tab == i, p)
                            .tab_index(0)
                            .flex_1()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.tab = i;
                                cx.notify();
                            }))
                    }),
                ));
                let sections = match self.tab {
                    FOLDERS_TAB => Vec::new(),
                    INDEXING_TAB => vec![
                        self.effort(p, cx),
                        self.when_to_index(fault, p, cx),
                        self.battery(fault == Some(Field::Levels), p, cx),
                    ],
                    COMMANDS_TAB => {
                        let trigger = refused.as_ref().and_then(|(field, why)| match field {
                            Field::Trigger(i) => Some((*i, why.clone())),
                            _ => None,
                        });
                        vec![self.triggers_section(trigger, p, cx)]
                    }
                    _ => vec![
                        self.model(fault == Some(Field::Model), p, cx),
                        self.appearance(p, cx),
                        self.shortcut(p, cx),
                    ],
                };
                let page = if self.tab == FOLDERS_TAB {
                    self.recount(cx);
                    let answer = self.answer(cx);
                    self.folders_tab(answer, fault, p, cx)
                        .border_t_1()
                        .border_color(p.line)
                        .into_any_element()
                } else {
                    v_flex()
                        .size_full()
                        .overflow_y_scrollbar()
                        .px_6()
                        .py_5()
                        .gap_6()
                        // Not shrunk to fit: the page scrolls.
                        .children(sections.into_iter().map(|s| s.flex_none()))
                        .into_any_element()
                };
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
            .bg(p.surface)
            .text_size(px(14.))
            .line_height(px(20.))
            .text_color(p.ink)
            .child(div().flex_1().min_h_0().child(body))
            .child(self.footer(refused.map(|r| r.1), p, cx))
    }
}
