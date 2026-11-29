//! The settings window: folders and exclusions, indexing effort, battery settings and schedule,
//! the model and the shortcut, in tabs. Nothing is written until Apply: dropping a folder drops it from the index,
//! and indexing it again costs GPU hours.

use std::sync::Arc;

use anyhow::{Context as _, Result};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::group_box::{GroupBox, GroupBoxVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, NumberInput};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{Disableable as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::config::{self, Effort, Row, Settings};
use crate::theme::{self, palette};
use crate::{Core, menu, open, outputs, schedule, tray};

/// A schedule block being edited.
struct BlockRow {
    /// As in `Row`.
    at: Option<usize>,
    from: Entity<InputState>,
    to: Entity<InputState>,
    effort: Option<Effort>,
    _subs: [Subscription; 2],
}

impl BlockRow {
    fn new(row: &Row, window: &mut Window, cx: &mut Context<View>) -> Self {
        let [from, to] = [&row.from, &row.to].map(|time| {
            // The row is 24-hour, as the file is; the input is as the system writes it.
            let time = schedule::minutes(time).map_or_else(|| time.clone(), schedule::show);
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(schedule::show(22 * 60))
                    .default_value(time)
            })
        });
        let _subs = [&from, &to].map(|input| cx.observe(input, |_, _, cx| cx.notify()));
        Self {
            at: row.at,
            from,
            to,
            effort: row.effort,
            _subs,
        }
    }
}

/// Each tab's name, and which of `View::form`'s sections it holds: the first, and how many.
const TABS: [(&str, usize, usize); 3] = [("Folders", 0, 2), ("Indexing", 2, 3), ("General", 5, 2)];
/// Places in `TABS`.
pub const INDEXING_TAB: usize = 1;
pub const GENERAL_TAB: usize = 2;

struct OpenSettings(AnyWindowHandle, Entity<View>);
impl Global for OpenSettings {}

/// Opens the settings window at the tab that explains a state.
pub fn show_tab(core: Arc<Core>, tab: usize, cx: &mut App) {
    show(core, cx);
    let Some((handle, view)) = cx.try_global::<OpenSettings>().map(|s| (s.0, s.1.clone())) else {
        return;
    };
    let _ = handle.update(cx, |_, _, cx| {
        view.update(cx, |view, cx| {
            view.tab = tab;
            cx.notify();
        })
    });
}

/// Opens the settings window, or brings the open one to the front.
pub fn show(core: Arc<Core>, cx: &mut App) {
    if let Some(handle) = cx.try_global::<OpenSettings>().map(|s| s.0)
        && handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        return;
    }
    // KWin doesn't shrink a window to fit, and Apply is at the bottom: leave room for a bar and
    // the title on the shortest screen.
    let shortest = outputs::all()
        .ok()
        .and_then(|all| all.iter().map(|o| o.height).min());
    let height = shortest.map_or(700, |h| (h - 100).min(900)) as f32;
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(600.), px(height)),
            cx,
        ))),
        window_min_size: Some(size(px(480.), px(360.))),
        titlebar: Some(TitlebarOptions {
            title: Some("where-gemma settings".into()),
            ..Default::default()
        }),
        window_decorations: Some(WindowDecorations::Server),
        app_id: Some(crate::APP_ID.into()),
        ..Default::default()
    };
    match gpui_kit::open_window(options, cx, |window, cx| {
        theme::follow(window, cx);
        window.activate_window();
        cx.new(|cx| View::new(core, window, cx))
    }) {
        Ok((handle, view)) => cx.set_global(OpenSettings(handle, view)),
        Err(e) => eprintln!("where-gemma: can't open settings: {e:#}"),
    }
}

struct View {
    core: Arc<Core>,
    /// The file's settings as last read or written; why not, if it doesn't parse.
    saved: Result<Settings, String>,
    /// The folders, exclusions, effort and switch being edited; the rest is in the inputs.
    draft: Settings,
    pattern: Entity<InputState>,
    model: Entity<InputState>,
    full_above: Entity<InputState>,
    pause_below: Entity<InputState>,
    blocks: Vec<BlockRow>,
    tab: usize,
    focus: FocusHandle,
    /// What Apply or a button had to say, and whether it is an error.
    note: Option<(String, bool)>,
    _subs: [Subscription; 5],
}

impl View {
    fn new(core: Arc<Core>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let saved = config::read().map_err(|e| format!("{e:#}"));
        let draft = saved.clone().unwrap_or_default();
        let pattern = cx.new(|cx| {
            InputState::new(window, cx).placeholder("node_modules, *.iso or /home/me/old")
        });
        let model = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("The default, in ~/.local/share/where-gemma")
                .default_value(draft.model.clone())
        });
        let [full_above, pause_below] = [draft.full_above, draft.pause_below].map(|percent| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .step(5.)
                    .min(0.)
                    .max(100.)
                    .default_value(percent.to_string())
            })
        });
        let enter = cx.subscribe_in(&pattern, window, |this, _, event, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.add_pattern(window, cx);
            }
        });
        // Typing changes whether there is anything to apply.
        let [a, b, c, d] = [&pattern, &model, &full_above, &pause_below]
            .map(|input| cx.observe(input, |_, _, cx| cx.notify()));
        let blocks = draft
            .schedule
            .iter()
            .map(|row| BlockRow::new(row, window, cx))
            .collect();
        // With nothing focused, no key reaches the window, so Tab couldn't get started.
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            core,
            focus,
            blocks,
            saved,
            draft,
            pattern,
            model,
            full_above,
            pause_below,
            tab: 0,
            note: None,
            _subs: [enter, a, b, c, d],
        }
    }

    /// What is on screen; `None` while a battery level isn't a number.
    fn edited(&self, cx: &App) -> Option<Settings> {
        let percent = |input: &Entity<InputState>| input.read(cx).value().trim().parse().ok();
        Some(Settings {
            model: self.model.read(cx).value().trim().to_string(),
            full_above: percent(&self.full_above)?,
            pause_below: percent(&self.pause_below)?,
            schedule: self.blocks.iter().map(|b| self.row(b, cx)).collect(),
            ..self.draft.clone()
        })
    }

    fn row(&self, block: &BlockRow, cx: &App) -> Row {
        let time = |input: &Entity<InputState>| {
            let typed = input.read(cx).value().trim().to_string();
            schedule::minutes(&typed).map_or(typed, schedule::hhmm)
        };
        Row {
            at: block.at,
            from: time(&block.from),
            to: time(&block.to),
            effort: block.effort,
        }
    }

    /// The schedule editor: a line per block, then Add.
    fn schedule(&self, cx: &mut Context<Self>) -> Div {
        let levels = || {
            let efforts = Effort::ALL.map(|e| (Some(e), menu::effort_label(e)));
            [(None, "Off")].into_iter().chain(efforts)
        };
        let time = |input: &Entity<InputState>, label: &'static str| {
            div()
                .w(px(84.))
                .child(Input::new(input).small().aria_label(label))
        };
        let mut list = v_flex().gap_2();
        for (i, block) in self.blocks.iter().enumerate() {
            let pick = cx.listener(move |this, &effort: &Option<Effort>, _, cx| {
                this.blocks[i].effort = effort;
                cx.notify();
            });
            list = list.child(
                h_flex()
                    .id(("block", i))
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .child(time(&block.from, "From"))
                    .child("to")
                    .child(time(&block.to, "To"))
                    .child(div().flex_1())
                    .child({
                        let p = palette(cx);
                        menu::segmented("level", levels(), Some(block.effort), p, pick)
                    })
                    .child(
                        Button::new("remove-block")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .accessibility_label("Remove block")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.blocks.remove(i);
                                cx.notify();
                            })),
                    ),
            );
        }
        list.child(
            h_flex().child(
                Button::new("add-block")
                    .outline()
                    .small()
                    .icon(IconName::Plus)
                    .label("Add block")
                    .on_click(cx.listener(|this, _, window, cx| {
                        let night = Row {
                            at: None,
                            from: "22:00".into(),
                            to: "08:00".into(),
                            effort: None,
                        };
                        this.blocks.push(BlockRow::new(&night, window, cx));
                        cx.notify();
                    })),
            ),
        )
    }

    fn add_pattern(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pattern = self.pattern.read(cx).value().trim().to_string();
        if !pattern.is_empty() && !self.draft.exclude.contains(&pattern) {
            self.draft.exclude.push(pattern);
        }
        self.pattern
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    /// Asks the desktop's file chooser, then hands what was picked to `take`.
    fn pick(
        &mut self,
        options: PathPromptOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
        take: fn(&mut Self, Vec<String>, &mut Window, &mut Context<Self>),
    ) {
        let paths = cx.prompt_for_paths(options);
        cx.spawn_in(window, async move |this, cx| {
            let picked = paths.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match picked {
                    Ok(Ok(Some(paths))) => {
                        let paths = paths.iter().map(|p| config::tilde(p)).collect();
                        take(this, paths, window, cx);
                    }
                    Ok(Err(e)) => this.note = Some((format!("{e:#}"), true)),
                    // Cancelled.
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(old) = self.saved.clone() else {
            return;
        };
        // A pattern typed but not added yet is meant too.
        self.add_pattern(window, cx);
        let res = (|| -> Result<Settings> {
            let new = self
                .edited(cx)
                .context("the battery levels are whole numbers from 0 to 100")?;
            config::check(&old, &new)?;
            config::write(&old, &new)?;
            config::read()
        })();
        self.note = Some(match res {
            Ok(new) => {
                config::reload();
                let config = config::get();
                self.core.control.set_effort(config.effort());
                self.core.control.set_limits(config.limits());
                self.core.control.set_schedule(config.schedule());
                if new.folders != old.folders || new.exclude != old.exclude {
                    self.core.control.reload();
                }
                tray::refresh();
                let model = new.model != old.model;
                // The theme may have been edited by hand since the window opened.
                theme::apply(window.appearance(), cx);
                // Without a model there is nothing to finish first: load it now.
                let failed = (model && self.core.model_missing).then(crate::restart);
                if let Some(e) = failed {
                    eprintln!("where-gemma: can't restart: {e}");
                }
                // Saved blocks have new places in the file.
                self.blocks = new
                    .schedule
                    .iter()
                    .map(|row| BlockRow::new(row, window, cx))
                    .collect();
                self.draft = new.clone();
                self.saved = Ok(new);
                let note = if model {
                    "Saved. The new model is used once where-gemma restarts."
                } else {
                    "Saved."
                };
                (note.into(), false)
            }
            Err(e) => (format!("{e:#}"), true),
        });
        cx.notify();
    }

    fn open_file(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        // Off the UI thread, as finding the app can stall.
        let task = cx
            .background_executor()
            .spawn(async { open::open(&config::path(), "") });
        cx.spawn(async move |this, cx| {
            if let Err(e) = task.await {
                let _ = this.update(cx, |this, cx| {
                    this.note = Some((format!("{e:#}"), true));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// A list of entries, each with a button that takes it out.
    fn list(
        &self,
        id: &'static str,
        entries: &[String],
        remove: fn(&mut Settings, usize),
        cx: &mut Context<Self>,
    ) -> Div {
        let folders = id == "folder";
        let muted = palette(cx).ink3;
        let home = std::env::var("HOME").unwrap_or_default();
        v_flex().children(entries.iter().enumerate().map(|(i, entry)| {
            let missing = folders && {
                let path = entry.replacen("~/", &format!("{home}/"), 1);
                !std::path::Path::new(&path).is_dir()
            };
            h_flex()
                .gap_2()
                .items_center()
                .child(div().flex_1().min_w_0().truncate().child(entry.clone()))
                .when(missing, |row| {
                    row.child(div().text_xs().text_color(muted).child("not found"))
                })
                .child(
                    Button::new((id, i))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .accessibility_label(format!("Remove {entry}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            remove(&mut this.draft, i);
                            cx.notify();
                        })),
                )
        }))
    }

    fn form(&self, cx: &mut Context<Self>) -> Vec<GroupBox> {
        let p = palette(cx);
        let section = move |title: &'static str, hint: &'static str| {
            GroupBox::new()
                .outline()
                .title(title)
                .child(div().text_xs().text_color(p.ink3).child(hint))
        };
        let row = |label: &'static str| {
            h_flex()
                .gap_3()
                .items_center()
                .justify_between()
                .child(label)
        };
        let percent = |input: &Entity<InputState>| {
            h_flex()
                .gap_2()
                .items_center()
                .child(div().w(px(130.)).child(NumberInput::new(input).small()))
                .child("%")
        };
        let view = cx.entity();
        let plugged_in_only = "Only when plugged in";
        vec![
            section(
                "Folders",
                "Indexed with everything inside. Removing one drops its files from the index.",
            )
            .child(self.list(
                "folder",
                &self.draft.folders,
                |s, i| drop(s.folders.remove(i)),
                cx,
            ))
            .child(
                h_flex().child(
                    Button::new("add-folder")
                        .outline()
                        .small()
                        .icon(IconName::Plus)
                        .label("Add folder…")
                        .on_click(cx.listener(|this, _, window, cx| {
                            let options = PathPromptOptions {
                                files: false,
                                directories: true,
                                multiple: true,
                                prompt: Some("Add".into()),
                            };
                            this.pick(options, window, cx, |this, paths, _, _| {
                                for path in paths {
                                    if !this.draft.folders.contains(&path) {
                                        this.draft.folders.push(path);
                                    }
                                }
                            });
                        })),
                ),
            ),
            section(
                "Exclude",
                "Names, globs or full paths to skip, on top of hidden folders, build output and keys.",
            )
            .child(self.list(
                "pattern",
                &self.draft.exclude,
                |s, i| drop(s.exclude.remove(i)),
                cx,
            ))
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.pattern).small()))
                    .child(
                        Button::new("add-pattern")
                            .outline()
                            .small()
                            .label("Add")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_pattern(window, cx)
                            })),
                    ),
            ),
            section(
                "Effort",
                "Lower effort rests longer between batches. Searches are never slowed.",
            )
            .child(row("Effort").child(menu::effort_buttons(
                Some(self.draft.effort),
                p,
                move |&effort, _, cx| {
                    view.update(cx, |this, cx| {
                        this.draft.effort = effort;
                        cx.notify();
                    })
                },
            ))),
            section(
                "When to index",
                "Only when plugged in indexes nothing on battery. Schedule blocks repeat daily, in \
                 local time, and set the effort or turn indexing off; outside them the effort above \
                 applies, and where they overlap the first one wins.",
            )
            .child(
                row(plugged_in_only).child(
                    Switch::new("plugged-in-only")
                        .checked(self.draft.plugged_in_only)
                        .accessibility_label(plugged_in_only)
                        .on_click(cx.listener(|this, &on: &bool, _, cx| {
                            this.draft.plugged_in_only = on;
                            cx.notify();
                        })),
                ),
            )
            .child(div().pt_2().child("Schedule"))
            .child(self.schedule(cx)),
            section(
                "Battery levels",
                "On battery, indexing is light below the first level and stops below the second.",
            )
            .child(row("Full speed on battery from").child(percent(&self.full_above)))
            .child(row("Pause on battery below").child(percent(&self.pause_below))),
            section(
                "Model",
                "An EmbeddingGemma 2 GGUF. A change takes effect once where-gemma restarts.",
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.model).small()))
                    .child(
                        Button::new("browse-model")
                            .outline()
                            .small()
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
                                        this.model.update(cx, |input, cx| {
                                            input.set_value(path, window, cx)
                                        });
                                    }
                                });
                            })),
                    ),
            ),
            section(
                "Shortcut",
                "KDE keeps the global shortcut that opens the search (Ctrl+Space unless changed).",
            )
            .child(
                h_flex().child(
                    Button::new("shortcut")
                        .outline()
                        .small()
                        .label("Change in System Settings…")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Err(e) = open::launch(&["systemsettings", "kcm_keys"]) {
                                this.note = Some((format!("{e:#}"), true));
                                cx.notify();
                            }
                        })),
                ),
            ),
        ]
    }
}

impl Render for View {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        let body = match &self.saved {
            Ok(_) => {
                let (_, first, count) = TABS[self.tab];
                // One tab stop: the arrows move along it, Enter or Space picks.
                let tabs = TabBar::new("tabs")
                    .underline()
                    .px_4()
                    .selected_index(self.tab)
                    .children(TABS.map(|(name, ..)| Tab::new().label(name)))
                    .on_click(cx.listener(|this, &tab: &usize, _, cx| {
                        this.tab = tab;
                        cx.notify();
                    }));
                let page = v_flex()
                    .size_full()
                    .overflow_y_scrollbar()
                    .p_4()
                    .gap_4()
                    .children(self.form(cx).into_iter().skip(first).take(count));
                v_flex()
                    .size_full()
                    .child(tabs)
                    // Its own id, so that each tab keeps its own scroll position.
                    .child(div().id(("page", self.tab)).flex_1().min_h_0().child(page))
                    .into_any_element()
            }
            Err(e) => v_flex()
                .p_4()
                .gap_3()
                .child("config.toml has an error. Fix it by hand, then open Settings again.")
                .child(div().text_xs().text_color(p.ink3).child(e.clone()))
                .into_any_element(),
        };
        let changed = self.saved.as_ref().is_ok_and(|saved| {
            self.edited(cx).as_ref() != Some(saved) || !self.pattern.read(cx).value().is_empty()
        });
        let footer = h_flex()
            .flex_none()
            .gap_2()
            .px_4()
            .py_3()
            .items_center()
            .border_t_1()
            .border_color(p.line)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(p.ink3)
                    // An error stays up; "Saved" goes once there is something new to apply.
                    .when_some(
                        self.note.as_ref().filter(|(_, error)| *error || !changed),
                        |note, (message, error)| {
                            note.when(*error, |note| note.text_color(p.error))
                                .child(message.clone())
                        },
                    ),
            )
            .child(
                Button::new("open-file")
                    .ghost()
                    .small()
                    .label("Open config file")
                    .on_click(cx.listener(Self::open_file)),
            )
            .child(
                Button::new("apply")
                    .primary()
                    .small()
                    .label("Apply")
                    .disabled(!changed)
                    .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))),
            );
        v_flex()
            .track_focus(&self.focus)
            .size_full()
            .text_sm()
            .text_color(p.ink)
            .child(div().flex_1().min_h_0().child(body))
            .child(footer)
    }
}
