//! The settings window, in tabs: folders and exclusions; indexing effort, when to index and the
//! battery levels; the model, theme and shortcut; the launcher's command triggers. One Apply
//! covers them all, and nothing is
//! written until then: dropping a folder drops it from the index, and indexing it again costs GPU
//! hours.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use chrono::{NaiveTime, Timelike as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::time_field::{HourCycle, TimeFieldEvent, TimeFieldState};
use gpui_kit::*;

use crate::app::Core;
use crate::config::schedule;
use crate::config::triggers::{COMMANDS, defaults};
use crate::config::{self, Config, Effort, Field, Row, Settings, Verdict};
use crate::desktop::{open, outputs, tray};
use crate::index::embed;
use crate::index::indexer::{self, Estimate};
use crate::index::store::Store;
use crate::ui::notice;
use crate::ui::theme;

mod draw;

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
    from: Entity<TimeFieldState>,
    to: Entity<TimeFieldState>,
    effort: Option<Effort>,
    _subs: [Subscription; 2],
}

impl BlockRow {
    fn new(id: usize, row: &Row, window: &mut Window, cx: &mut Context<View>) -> Self {
        // Rows come from the file read, so their times are good.
        let [from, to] = [&row.from, &row.to].map(|text| {
            let minute = schedule::minutes(text).unwrap_or_default();
            cx.new(|cx| {
                // The field counts hours as the system writes them, as the rest of the window does.
                let cycle = if *schedule::TWELVE_HOUR {
                    HourCycle::H12
                } else {
                    HourCycle::H23
                };
                let mut field = TimeFieldState::new(window, cx).hour_cycle(cycle);
                let time = NaiveTime::from_hms_opt((minute / 60).into(), (minute % 60).into(), 0);
                field.set_time(time.unwrap_or_default(), window, cx);
                field
            })
        });
        let _subs = [&from, &to]
            .map(|field| cx.subscribe(field, |_, _, _: &TimeFieldEvent, cx| cx.notify()));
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

/// What a folder's estimate depends on: its rules and the global ones.
type Key = (config::Folder, Vec<String>, Vec<String>);

fn key(s: &Settings, folder: &config::Folder) -> Key {
    (folder.clone(), s.exclude.clone(), s.unskip.clone())
}

/// Everything the tester's answer depends on.
type Rules = (Vec<config::Folder>, Vec<String>, Vec<String>);

pub const TABS: [&str; 4] = ["Folders", "Indexing", "General", "Commands"];
/// Places in `TABS`.
pub const FOLDERS_TAB: usize = 0;
pub const INDEXING_TAB: usize = 1;
pub const GENERAL_TAB: usize = 2;
pub const COMMANDS_TAB: usize = 3;

fn tab_of(field: Field) -> usize {
    match field {
        Field::Pattern(_) | Field::Folder(_) | Field::FolderPattern(..) | Field::Unskip(_) => {
            FOLDERS_TAB
        }
        Field::Levels | Field::Block(_) => INDEXING_TAB,
        Field::Model => GENERAL_TAB,
        Field::Trigger(_) => COMMANDS_TAB,
    }
}

/// The tabs holding something Apply would change. `typed` is a pattern not added yet.
fn unapplied(saved: &Settings, now: &Settings, typed: bool) -> Vec<&'static str> {
    let indexing = |s: &Settings| (s.effort, s.full_above, s.pause_below, s.plugged_in_only);
    let changed = [
        typed
            || now.folders != saved.folders
            || now.exclude != saved.exclude
            || now.unskip != saved.unskip,
        indexing(now) != indexing(saved) || now.schedule != saved.schedule,
        now.model != saved.model || now.theme != saved.theme,
        now.triggers != saved.triggers,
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
    // Any rule: the folders carry theirs.
    if written.folders != old.folders
        || written.exclude != old.exclude
        || written.unskip != old.unskip
    {
        core.control.reload();
    }
    tray::refresh();
    // Without a model there is nothing to finish first: load it now.
    if written.model != old.model && core.model_missing {
        eprintln!("where-gemma: can't restart: {}", crate::app::restart());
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
            size(px(760.), px(height)),
            cx,
        ))),
        // The Folders tab's list and pane side by side.
        window_min_size: Some(size(px(680.), px(360.))),
        titlebar: Some(TitlebarOptions {
            title: Some("where-gemma settings".into()),
            ..Default::default()
        }),
        window_decorations: Some(WindowDecorations::Server),
        app_id: Some(crate::app::APP_ID.into()),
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
    /// A pattern for the selected folder's own `exclude`.
    folder_pattern: Entity<InputState>,
    /// The selected folder's depth while limited.
    depth: Entity<InputState>,
    /// A path to explain.
    tester: Entity<InputState>,
    /// What the tester last said, for the path and the rules it was asked with.
    answer: Option<(String, Rules, Verdict)>,
    /// The Folders tab's pick: a folder's place, or `None` for the rules of all folders.
    selected: Option<usize>,
    /// What folders would index, by the rules that make it; `None` while counting.
    estimates: Vec<(Key, Option<Estimate>)>,
    counting: Task<()>,
    /// Bumped to stop the counts under way.
    generation: Arc<AtomicUsize>,
    model: Entity<InputState>,
    full_above: Entity<InputState>,
    pause_below: Entity<InputState>,
    blocks: Vec<BlockRow>,
    /// A new trigger for each of `COMMANDS`.
    trigger_inputs: Vec<Entity<InputState>>,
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
    _subs: [Subscription; 11],
    _trigger_subs: Vec<Subscription>,
}

impl Drop for View {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }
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
        let folder_pattern = cx.new(|cx| InputState::new(window, cx).placeholder("drafts/, *.tmp"));
        let depth = cx.new(|cx| {
            InputState::new(window, cx)
                .step(1.)
                .min(1.)
                .max(99.)
                .default_value("3")
        });
        let tester =
            cx.new(|cx| InputState::new(window, cx).placeholder("Why is this path in or out?"));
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
        let folder_enter =
            cx.subscribe_in(&folder_pattern, window, |this, _, event, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.add_folder_pattern(window, cx);
                }
            });
        // Typed or stepped: the limit of a folder whose depth is limited.
        let levels = cx.observe(&depth, |this, depth, cx| {
            let levels = depth.read(cx).value().trim().parse::<u32>().ok();
            let folder = this.selected.and_then(|i| this.draft.folders.get_mut(i));
            if let (Some(folder), Some(n)) = (folder, levels.filter(|n| *n >= 1))
                && folder.depth.is_some_and(|d| d != n)
            {
                folder.depth = Some(n);
                cx.notify();
            }
        });
        let typed = cx.subscribe_in(&model, window, |this, _, event, _, cx| {
            if let InputEvent::Change = event {
                this.look(cx);
            }
        });
        // Typing changes whether there is anything to apply.
        let [a, b, c, d, e, f] = [
            &pattern,
            &model,
            &full_above,
            &pause_below,
            &folder_pattern,
            &tester,
        ]
        .map(|input| cx.observe(input, |_, _, cx| cx.notify()));
        let trigger_inputs: Vec<_> = COMMANDS
            .iter()
            .map(|_| cx.new(|cx| InputState::new(window, cx).placeholder(":new")))
            .collect();
        let _trigger_subs = (trigger_inputs.iter().enumerate())
            .map(|(i, input)| {
                cx.subscribe_in(input, window, move |this, _, event, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.add_trigger(i, window, cx);
                    }
                })
            })
            .collect();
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
            trigger_inputs,
            _trigger_subs,
            removed: None,
            undo: cx.focus_handle(),
            located: HashMap::new(),
            facts: Facts::default(),
            looking: Task::ready(()),
            saved,
            draft,
            pattern,
            folder_pattern,
            depth,
            tester,
            answer: None,
            selected: None,
            estimates: Vec::new(),
            counting: Task::ready(()),
            generation: Arc::default(),
            model,
            full_above,
            pause_below,
            tab,
            refused: None,
            note: None,
            applying: false,
            _clock,
            _subs: [enter, folder_enter, levels, typed, a, b, c, d, e, f, lost],
        };
        this.look(cx);
        this
    }

    /// Looks at the folders and the model again; only the latest look counts.
    fn look(&mut self, cx: &mut Context<Self>) {
        let store = self.core.store.clone();
        let folders = self
            .draft
            .folders
            .iter()
            .map(|f| f.path.clone())
            .collect::<Vec<_>>();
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
        let time = |field: &Entity<TimeFieldState>| {
            let time = field.read(cx).time();
            schedule::hhmm((time.hour() * 60 + time.minute()) as u16)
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
            from.update(cx, |field, cx| field.focus(window, cx));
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

    fn add_folder_pattern(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pattern = self.folder_pattern.read(cx).value().trim().to_string();
        if let Some(folder) = self.selected.and_then(|i| self.draft.folders.get_mut(i))
            && !pattern.is_empty()
            && !folder.exclude.contains(&pattern)
        {
            folder.exclude.push(pattern);
        }
        self.folder_pattern
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    /// What command `i` of `COMMANDS` is typed as in the draft.
    fn triggers(&self, i: usize) -> Vec<String> {
        let name = COMMANDS[i].0;
        self.draft
            .triggers
            .get(name)
            .cloned()
            .unwrap_or_else(|| defaults(name))
    }

    /// Makes `list` command `i`'s triggers; the built-in ones need no override.
    fn set_triggers(&mut self, i: usize, list: Vec<String>, cx: &mut Context<Self>) {
        let name = COMMANDS[i].0;
        if list == defaults(name) {
            self.draft.triggers.remove(name);
        } else {
            self.draft.triggers.insert(name.to_string(), list);
        }
        cx.notify();
    }

    fn add_trigger(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.trigger_inputs[i].read(cx).value().trim().to_string();
        let mut list = self.triggers(i);
        if !typed.is_empty() && !list.contains(&typed) {
            list.push(typed);
            self.set_triggers(i, list, cx);
        }
        self.trigger_inputs[i].update(cx, |input, cx| input.set_value("", window, cx));
    }

    /// Shows folder `i`, or the rules of all folders.
    fn select(&mut self, i: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        self.add_folder_pattern(window, cx);
        self.selected = i;
        let levels = i
            .and_then(|i| self.draft.folders.get(i))
            .and_then(|f| f.depth)
            .unwrap_or(3);
        self.depth.update(cx, |input, cx| {
            input.set_value(levels.to_string(), window, cx)
        });
        cx.notify();
    }

    fn remove_folder(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.folder_pattern
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.draft.folders.remove(i);
        let next = (!self.draft.folders.is_empty()).then(|| i.min(self.draft.folders.len() - 1));
        self.select(next, window, cx);
    }

    /// A folder's estimate: `None` if not asked for, `Some(None)` while counting.
    fn estimate(&self, folder: &config::Folder) -> Option<&Option<Estimate>> {
        let key = key(&self.draft, folder);
        self.estimates
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, e)| e)
    }

    /// Counts what each folder would index under the draft, once edits pause. A new count stops
    /// the one under way; what is counted is kept, so going back to earlier rules costs nothing.
    fn recount(&mut self, cx: &mut Context<Self>) {
        let keys: Vec<Key> = self
            .draft
            .folders
            .iter()
            .map(|f| key(&self.draft, f))
            .collect();
        if keys
            .iter()
            .all(|k| self.estimates.iter().any(|(e, _)| e == k))
        {
            return;
        }
        // Unfinished counts stop below; the ones still wanted start again.
        self.estimates.retain(|(_, e)| e.is_some());
        let wanted: Vec<Key> = keys
            .into_iter()
            .filter(|k| !self.estimates.iter().any(|(e, _)| e == k))
            .collect();
        self.estimates
            .extend(wanted.iter().map(|k| (k.clone(), None)));
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let now = self.generation.clone();
        let config = Arc::new(Config::from_settings(&self.draft));
        self.counting = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(300))
                .await;
            for key in wanted {
                let (config, now) = (config.clone(), now.clone());
                let folder = config::untilde(&key.0.path);
                let stop = move || now.load(Ordering::Relaxed) != generation;
                let estimate = cx
                    .background_executor()
                    .spawn(async move { indexer::estimate(&config, &folder, &stop) })
                    .await;
                let alive = this.update(cx, |this, cx| {
                    if this.generation.load(Ordering::Relaxed) != generation {
                        return;
                    }
                    if let Some(entry) = this.estimates.iter_mut().find(|(k, _)| *k == key) {
                        entry.1 = Some(estimate);
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        });
    }

    /// What the tester says about what is typed in it, under the draft's rules.
    fn answer(&mut self, cx: &App) -> Option<Verdict> {
        let typed = self.tester.read(cx).value().trim().to_string();
        if typed.is_empty() {
            return None;
        }
        let rules: Rules = (
            self.draft.folders.clone(),
            self.draft.exclude.clone(),
            self.draft.unskip.clone(),
        );
        if let Some((path, at, verdict)) = &self.answer
            && *path == typed
            && *at == rules
        {
            return Some(verdict.clone());
        }
        // Asked again only when the path or the rules change: it looks at the disk.
        let verdict = config::explain(
            &Config::from_settings(&self.draft),
            &config::untilde(&typed),
        );
        self.answer = Some((typed, rules, verdict.clone()));
        Some(verdict)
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
        self.pick(options, window, cx, |this, paths, window, cx| {
            let mut first = None;
            for path in paths {
                if !this.draft.folders.iter().any(|f| f.path == path) {
                    this.draft.folders.push(config::Folder::new(path));
                    first = first.or(Some(this.draft.folders.len() - 1));
                }
            }
            if first.is_some() {
                this.select(first, window, cx);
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
            let Some(i) = folders.iter().position(|f| f.path == old) else {
                return;
            };
            if folders.iter().any(|f| f.path == new) {
                folders.remove(i);
            } else {
                folders[i].path = new.clone();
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
        self.add_folder_pattern(window, cx);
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
                        match field {
                            Field::Folder(i) | Field::FolderPattern(i, _) => {
                                this.select(Some(i), window, cx)
                            }
                            Field::Pattern(_) | Field::Unskip(_) => this.select(None, window, cx),
                            _ => {}
                        }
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
        self.selected = self.selected.filter(|&i| i < self.draft.folders.len());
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
        self.start(cx, || open::open(&config::path(), ""));
    }

    /// Runs `work`, which starts a program, off the UI thread: finding and starting it can stall.
    fn start(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
    ) {
        let task = cx.background_executor().spawn(async move { work() });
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

    fn switch_tab(&mut self, by: usize, cx: &mut Context<Self>) {
        self.tab = (self.tab + by) % TABS.len();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    // Not `*`: gpui's own `test` attribute would come with it.
    use super::{Effort, Row, Settings, schedule, unapplied, warning};
    use crate::config::ThemeChoice;

    #[test]
    fn the_footer_names_the_tabs_with_changes() {
        let saved = Settings {
            folders: vec![crate::config::Folder::new("~/Notes")],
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
        now.triggers.insert("code".into(), vec![":src".into()]);
        assert_eq!(unapplied(&saved, &now, false).len(), 4);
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
