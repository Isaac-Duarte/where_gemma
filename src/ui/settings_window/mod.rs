//! The settings window, in tabs: folders and exclusions; indexing effort, when to index and the
//! battery levels; the model, theme and shortcut. One Apply covers all three, and nothing is
//! written until then: dropping a folder drops it from the index, and indexing it again costs GPU
//! hours.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, NumberInput};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{Disableable as _, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::Core;
use crate::config::schedule;
use crate::config::{self, Effort, Field, Row, Settings, ThemeChoice};
use crate::desktop::{open, outputs, tray};
use crate::index::embed;
use crate::index::store::Store;
use crate::ui::menu::{effort_label, effort_text};
use crate::ui::notice;
use crate::ui::theme::{self, Palette, RADIUS_ROW, palette};

actions!(settings_window, [NextTab, PrevTab, MoveUp, MoveDown]);
const CONTEXT: &str = "Settings";
/// A schedule block's row, where Alt+Up and Alt+Down reorder.
const BLOCK: &str = "ScheduleBlock";

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-tab", NextTab, Some(CONTEXT)),
        KeyBinding::new("ctrl-shift-tab", PrevTab, Some(CONTEXT)),
        KeyBinding::new("alt-up", MoveUp, Some(BLOCK)),
        KeyBinding::new("alt-down", MoveDown, Some(BLOCK)),
    ]);
}

/// A schedule block being edited.
struct BlockRow {
    /// Keeps the row's elements, and so the focus, with it when it moves.
    id: usize,
    /// As in `Row`.
    at: Option<usize>,
    from: Entity<InputState>,
    to: Entity<InputState>,
    effort: Option<Effort>,
    _subs: [Subscription; 2],
}

impl BlockRow {
    fn new(id: usize, row: &Row, window: &mut Window, cx: &mut Context<View>) -> Self {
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
            id,
            at: row.at,
            from,
            to,
            effort: row.effort,
            _subs,
        }
    }
}

/// What is on disk behind the folders and the model; gathered off the UI thread.
#[derive(Default, PartialEq)]
struct Facts {
    /// By folder as listed; one not here hasn't been looked at.
    folders: HashMap<String, Folder>,
    model: Option<Model>,
}

#[derive(Clone, Copy, PartialEq)]
enum Folder {
    Missing,
    /// How many indexed files are under it.
    Files(usize),
}

#[derive(Clone, Copy, PartialEq)]
enum Model {
    Missing,
    Found,
    /// With no media projector beside it.
    TextOnly,
    Media,
}

impl Facts {
    fn gather(store: &Store, folders: &[String], model: &Path) -> Self {
        let conn = store.conn().ok();
        let look = |folder: &String| {
            let path = config::untilde(folder);
            if !path.is_dir() {
                return Some((folder.clone(), Folder::Missing));
            }
            let files = store.file_count(conn.as_ref()?, Some(&path)).ok()?;
            Some((folder.clone(), Folder::Files(files)))
        };
        // The default model is a symlink; the projector sits beside its target.
        let model = match model.canonicalize() {
            Err(_) => Model::Missing,
            Ok(model) => match embed::find_mmproj(&model) {
                Ok(Some(_)) => Model::Media,
                Ok(None) => Model::TextOnly,
                Err(_) => Model::Found,
            },
        };
        Self {
            folders: folders.iter().filter_map(look).collect(),
            model: Some(model),
        }
    }
}

const TABS: [&str; 3] = ["Folders", "Indexing", "General"];
/// Places in `TABS`.
const FOLDERS_TAB: usize = 0;
pub const INDEXING_TAB: usize = 1;
pub const GENERAL_TAB: usize = 2;

fn tab_of(field: Field) -> usize {
    match field {
        Field::Pattern(_) => FOLDERS_TAB,
        Field::Levels | Field::Block(_) => INDEXING_TAB,
        Field::Model => GENERAL_TAB,
    }
}

/// The tabs holding something Apply would change. `typed` is a pattern not added yet.
fn unapplied(saved: &Settings, now: &Settings, typed: bool) -> Vec<&'static str> {
    let indexing = |s: &Settings| (s.effort, s.full_above, s.pause_below, s.plugged_in_only);
    let changed = [
        typed || now.folders != saved.folders || now.exclude != saved.exclude,
        indexing(now) != indexing(saved) || now.schedule != saved.schedule,
        now.model != saved.model || now.theme != saved.theme,
    ];
    TABS.into_iter()
        .zip(changed)
        .filter_map(|(tab, changed)| changed.then_some(tab))
        .collect()
}

/// "a", "a and b", "a, b and c".
fn and(items: &[String]) -> String {
    match items {
        [rest @ .., last] if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => items.concat(),
    }
}

/// What a block that loses time to earlier ones says.
fn warning(lost: &schedule::Lost) -> String {
    let numbers: Vec<String> = lost.to.iter().map(|i| (i + 1).to_string()).collect();
    let (noun, verb) = if numbers.len() == 1 {
        ("block", "covers")
    } else {
        ("blocks", "cover")
    };
    let to = format!("{noun} {}", and(&numbers));
    if lost.never {
        return format!("Never runs: {to} {verb} it.");
    }
    let spans: Vec<String> = lost
        .spans
        .iter()
        .map(|&(from, to)| {
            format!(
                "{}–{}",
                schedule::show(from),
                schedule::show(to % (24 * 60))
            )
        })
        .collect();
    format!("{} goes to {to}.", and(&spans))
}

/// Checks and writes what changed, and puts it into effect; the settings as now on disk, or
/// which field was refused. Blocks, and works with the window gone.
fn put(
    core: &Core,
    old: &Settings,
    new: &Settings,
) -> Result<Settings, (Option<Field>, anyhow::Error)> {
    config::check(old, new).map_err(|(field, e)| (Some(field), e))?;
    let written = config::write(old, new)
        .and_then(|()| config::read())
        .map_err(|e| (None, e))?;
    config::reload();
    let config = config::get();
    core.control.set_effort(config.effort());
    core.control.set_limits(config.limits());
    core.control.set_schedule(config.schedule());
    if written.folders != old.folders || written.exclude != old.exclude {
        core.control.reload();
    }
    tray::refresh();
    // Without a model there is nothing to finish first: load it now.
    if written.model != old.model && core.model_missing {
        eprintln!("where-gemma: can't restart: {}", crate::restart());
    }
    Ok(written)
}

struct OpenSettings(AnyWindowHandle, Entity<View>);
impl Global for OpenSettings {}

/// Opens the settings window at the tab that explains a state.
pub fn show_tab(core: Arc<Core>, tab: usize, cx: &mut App) {
    show_at(core, Some(tab), cx);
}

/// Opens the settings window, or brings the open one to the front.
pub fn show(core: Arc<Core>, cx: &mut App) {
    show_at(core, None, cx);
}

/// Brings the open window to the front, at `tab` if given; false if there is none.
fn activate(tab: Option<usize>, cx: &mut App) -> bool {
    let Some((handle, view)) = cx.try_global::<OpenSettings>().map(|s| (s.0, s.1.clone())) else {
        return false;
    };
    let activated = handle.update(cx, |_, window, cx| {
        window.activate_window();
        if let Some(tab) = tab {
            view.update(cx, |view, cx| {
                view.tab = tab;
                cx.notify();
            });
        }
    });
    activated.is_ok()
}

fn show_at(core: Arc<Core>, tab: Option<usize>, cx: &mut App) {
    if activate(tab, cx) {
        return;
    }
    // Asking the compositor and reading the file: not on the UI thread.
    let asked = cx.background_executor().spawn(async {
        let shortest = outputs::all()
            .ok()
            .and_then(|all| all.iter().map(|o| o.height).min());
        (shortest, config::read().map_err(|e| format!("{e:#}")))
    });
    cx.spawn(async move |cx| {
        let (shortest, saved) = asked.await;
        cx.update(|cx| {
            // Asked for again before the first one opened.
            if !activate(tab, cx) {
                open_window(core, saved, shortest, tab.unwrap_or(FOLDERS_TAB), cx);
            }
        });
    })
    .detach();
}

fn open_window(
    core: Arc<Core>,
    saved: Result<Settings, String>,
    shortest: Option<i32>,
    tab: usize,
    cx: &mut App,
) {
    // KWin doesn't shrink a window to fit, and Apply is at the bottom: leave room for a bar and
    // the title on the shortest screen.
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
        cx.new(|cx| View::new(core, saved, tab, window, cx))
    }) {
        Ok((handle, view)) => cx.set_global(OpenSettings(handle, view)),
        Err(e) => eprintln!("where-gemma: can't open settings: {e:#}"),
    }
}

struct View {
    core: Arc<Core>,
    /// The file's settings as last read or written; why not, if it doesn't parse.
    saved: Result<Settings, String>,
    /// What is being edited that isn't in an input or a block row.
    draft: Settings,
    pattern: Entity<InputState>,
    model: Entity<InputState>,
    full_above: Entity<InputState>,
    pause_below: Entity<InputState>,
    blocks: Vec<BlockRow>,
    next_id: usize,
    /// The block just removed and where it was, for Undo.
    removed: Option<(usize, BlockRow)>,
    undo: FocusHandle,
    /// Folders located again: the new path, and the one it replaced.
    located: HashMap<String, String>,
    facts: Facts,
    looking: Task<()>,
    tab: usize,
    focus: FocusHandle,
    /// Why the last Apply was refused, and at what: shown until something is edited.
    refused: Option<(Settings, Field, String)>,
    /// What Apply or a button had to say, and whether it is an error.
    note: Option<(String, bool)>,
    /// A write is on its way.
    applying: bool,
    /// Moves the strip's "now" along, and looks at the disk again.
    _clock: Task<()>,
    _subs: [Subscription; 7],
}

impl View {
    fn new(
        core: Arc<Core>,
        saved: Result<Settings, String>,
        tab: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let draft = saved.clone().unwrap_or_default();
        let pattern = cx.new(|cx| {
            InputState::new(window, cx).placeholder("node_modules, *.iso or a full path")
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
        let typed = cx.subscribe_in(&model, window, |this, _, event, _, cx| {
            if let InputEvent::Change = event {
                this.look(cx);
            }
        });
        // Typing changes whether there is anything to apply.
        let [a, b, c, d] = [&pattern, &model, &full_above, &pause_below]
            .map(|input| cx.observe(input, |_, _, cx| cx.notify()));
        let blocks: Vec<BlockRow> = draft
            .schedule
            .iter()
            .enumerate()
            .map(|(i, row)| BlockRow::new(i, row, window, cx))
            .collect();
        let _clock = cx.spawn(async move |this, cx| {
            loop {
                let now = SystemTime::now();
                let next = schedule::whole_minute(now + Duration::from_millis(1));
                let wait = next.duration_since(now).unwrap_or_default();
                cx.background_executor().timer(wait).await;
                let alive = this.update(cx, |this, cx| {
                    this.look(cx);
                    // Only the strip shows the time.
                    if this.tab == INDEXING_TAB {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        // With nothing focused, no key reaches the window, so Tab couldn't get started. The same
        // once what was focused is no longer drawn: another tab, a removed row.
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let lost = cx.on_focus_lost(window, |this, window, cx| window.focus(&this.focus, cx));
        let mut this = Self {
            core,
            focus,
            next_id: blocks.len(),
            blocks,
            removed: None,
            undo: cx.focus_handle(),
            located: HashMap::new(),
            facts: Facts::default(),
            looking: Task::ready(()),
            saved,
            draft,
            pattern,
            model,
            full_above,
            pause_below,
            tab,
            refused: None,
            note: None,
            applying: false,
            _clock,
            _subs: [enter, typed, a, b, c, d, lost],
        };
        this.look(cx);
        this
    }

    /// Looks at the folders and the model again; only the latest look counts.
    fn look(&mut self, cx: &mut Context<Self>) {
        let store = self.core.store.clone();
        let folders = self.draft.folders.clone();
        let model = config::model_file(self.model.read(cx).value().trim());
        let facts = cx
            .background_executor()
            .spawn(async move { Facts::gather(&store, &folders, &model) });
        self.looking = cx.spawn(async move |this, cx| {
            let facts = facts.await;
            let _ = this.update(cx, |this, cx| {
                if this.facts != facts {
                    this.facts = facts;
                    cx.notify();
                }
            });
        });
    }

    /// What is on screen. A battery level that isn't a number reads as one out of range.
    fn edited(&self, cx: &App) -> Settings {
        let percent =
            |input: &Entity<InputState>| input.read(cx).value().trim().parse().unwrap_or(u8::MAX);
        Settings {
            model: self.model.read(cx).value().trim().to_string(),
            full_above: percent(&self.full_above),
            pause_below: percent(&self.pause_below),
            schedule: self.blocks.iter().map(|b| self.row(b, cx)).collect(),
            ..self.draft.clone()
        }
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

    fn add_block(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let midday = Row {
            at: None,
            from: "12:00".into(),
            to: "13:00".into(),
            effort: Some(Effort::Low),
        };
        let block = BlockRow::new(self.next_id, &midday, window, cx);
        self.next_id += 1;
        self.blocks.push(block);
        cx.notify();
    }

    fn remove_block(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.removed = Some((i, self.blocks.remove(i)));
        // The button just pressed is gone; Enter now takes it back.
        window.focus(&self.undo, cx);
        cx.notify();
    }

    fn undo_remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((i, block)) = self.removed.take() {
            let from = block.from.clone();
            self.blocks.insert(i.min(self.blocks.len()), block);
            from.update(cx, |input, cx| input.focus(window, cx));
            cx.notify();
        }
    }

    /// Moves block `i` one place up the list, or down: earlier blocks win.
    fn move_block(&mut self, i: usize, up: bool, cx: &mut Context<Self>) {
        let other = if up { i.checked_sub(1) } else { Some(i + 1) };
        if let Some(other) = other.filter(|&o| o < self.blocks.len()) {
            self.blocks.swap(i, other);
            cx.notify();
        }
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
        take: impl FnOnce(&mut Self, Vec<String>, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let paths = cx.prompt_for_paths(options);
        cx.spawn_in(window, async move |this, cx| {
            let picked = paths.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match picked {
                    Ok(Ok(Some(paths))) => {
                        let paths = paths.iter().map(|p| config::tilde(p)).collect();
                        take(this, paths, window, cx);
                        this.look(cx);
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

    fn add_folders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let options = PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("Add".into()),
        };
        self.pick(options, window, cx, |this, paths, _, _| {
            for path in paths {
                if !this.draft.folders.contains(&path) {
                    this.draft.folders.push(path);
                }
            }
        });
    }

    /// Asks where a folder that isn't there has gone, and puts that in its place.
    fn locate(&mut self, old: String, window: &mut Window, cx: &mut Context<Self>) {
        let options = PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Use".into()),
        };
        self.pick(options, window, cx, move |this, paths, _, _| {
            let folders = &mut this.draft.folders;
            let Some(new) = paths.into_iter().next() else {
                return;
            };
            let Some(i) = folders.iter().position(|f| *f == old) else {
                return;
            };
            if folders.contains(&new) {
                folders.remove(i);
            } else {
                folders[i] = new.clone();
                this.located.insert(new, old);
            }
        });
    }

    /// Writes the edit off the UI thread, then starts editing from what is on disk.
    // shortcut: what is typed in the milliseconds the write takes is lost when it lands.
    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(old) = self.saved.clone() else {
            return;
        };
        if self.applying {
            return;
        }
        self.applying = true;
        // A pattern typed but not added yet is meant too.
        self.add_pattern(window, cx);
        let new = self.edited(cx);
        self.note = None;
        self.refused = None;
        let core = self.core.clone();
        let (was, edit) = (old.clone(), new.clone());
        let task = cx
            .background_executor()
            .spawn(async move { put(&core, &was, &edit) });
        cx.spawn_in(window, async move |this, cx| {
            let done = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.applying = false;
                match done {
                    Ok(written) => this.saved_as(old, written, window, cx),
                    Err((Some(field), e)) => {
                        this.tab = tab_of(field);
                        let why = notice::capitalized(format!("{e:#}."));
                        this.refused = Some((new, field, why));
                    }
                    Err((None, e)) => this.note = Some((format!("{e:#}"), true)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Starts editing from what was just written.
    fn saved_as(
        &mut self,
        old: Settings,
        new: Settings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let model = new.model != old.model;
        // The theme may also have been edited by hand since the window opened.
        theme::apply(window.appearance(), cx);
        // Saved blocks have new places in the file.
        let first = self.next_id;
        self.next_id += new.schedule.len();
        self.blocks = (first..)
            .zip(&new.schedule)
            .map(|(id, row)| BlockRow::new(id, row, window, cx))
            .collect();
        self.removed = None;
        self.located.clear();
        self.draft = new.clone();
        self.saved = Ok(new);
        let note = if model {
            "Saved. The new model is used once where-gemma restarts."
        } else {
            "Saved."
        };
        self.note = Some((note.into(), false));
        self.look(cx);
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

    fn folders(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let mut list = boxed(p);
        for (i, folder) in self.draft.folders.iter().enumerate() {
            let fact = self.facts.folders.get(folder).copied();
            let missing = fact == Some(Folder::Missing);
            let new = !self
                .saved
                .as_ref()
                .is_ok_and(|s| s.folders.contains(folder));
            let under = match (fact, self.located.get(folder)) {
                (Some(Folder::Missing), _) => {
                    "Not found. Kept in the list and skipped until it is back.".into()
                }
                (_, Some(was)) if new => {
                    format!("Was {was}. Apply indexes it here and drops the old entries.")
                }
                _ if new => "Indexed after Apply".into(),
                (Some(Folder::Files(1)), _) => "1 file".into(),
                (Some(Folder::Files(n)), _) => format!("{} files", crate::thousands(n)),
                (None, _) => String::new(),
            };
            let (gone, label) = (folder.clone(), format!("Remove {folder}"));
            list = list.child(
                h_flex()
                    .gap_3()
                    .pl(px(14.))
                    .pr_2()
                    .py(px(6.))
                    .border_b_1()
                    .border_color(p.line)
                    .when(missing, |row| row.bg(p.warn_bg).text_color(p.warn))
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
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .when(!missing, |line| line.text_color(p.ink3))
                                    .child(under),
                            ),
                    )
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
            "An EmbeddingGemma 2 GGUF. A change takes effect once where-gemma restarts.",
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
                            if let Err(e) = open::launch(&["systemsettings", "kcm_keys"]) {
                                this.note = Some((format!("{e:#}"), true));
                                cx.notify();
                            }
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
                div()
                    .id("note")
                    .role(Role::Status)
                    .aria_label(note.clone())
                    .flex_1()
                    .min_w_0()
                    .text_size(px(13.))
                    .text_color(if error { p.error } else { p.ink3 })
                    .child(note),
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

    fn switch_tab(&mut self, by: usize, cx: &mut Context<Self>) {
        self.tab = (self.tab + by) % TABS.len();
        cx.notify();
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
        .rounded(px(8.))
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

#[cfg(test)]
mod tests {
    // Not `*`: gpui's own `test` attribute would come with it.
    use super::{Effort, Row, Settings, ThemeChoice, schedule, unapplied, warning};

    #[test]
    fn the_footer_names_the_tabs_with_changes() {
        let saved = Settings {
            folders: vec!["~/Notes".into()],
            ..Settings::default()
        };
        let none: [&str; 0] = [];
        assert_eq!(unapplied(&saved, &saved, false), none);
        assert_eq!(unapplied(&saved, &saved, true), ["Folders"]);
        let mut now = saved.clone();
        now.theme = ThemeChoice::Light;
        now.schedule.push(Row {
            at: None,
            from: "12:00".into(),
            to: "13:00".into(),
            effort: Some(Effort::Low),
        });
        assert_eq!(unapplied(&saved, &now, false), ["Indexing", "General"]);
        now.folders.clear();
        assert_eq!(unapplied(&saved, &now, false).len(), 3);
    }

    #[test]
    fn a_losing_block_says_where_its_time_goes() {
        let lost = |never, to: &[usize]| schedule::Lost {
            never,
            spans: vec![(7 * 60, 8 * 60), (23 * 60, 0)],
            to: to.to_vec(),
        };
        let [a, b, c, d] = [7, 8, 23, 0].map(|h| schedule::show(h * 60));
        assert_eq!(
            warning(&lost(false, &[1])),
            format!("{a}–{b} and {c}–{d} goes to block 2.")
        );
        assert_eq!(warning(&lost(true, &[0])), "Never runs: block 1 covers it.");
        assert_eq!(
            warning(&lost(true, &[0, 1, 3])),
            "Never runs: blocks 1, 2 and 4 cover it."
        );
    }
}
