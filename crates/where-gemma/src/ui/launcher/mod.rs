//! The launcher: a layer-shell panel anchored in the top part of the screen. It opens as a
//! search bar and grows into bands of results (apps, file names, then meaning) and the evidence
//! for the selected one, or into a grid of thumbnails for images and videos.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
use gpui_kit::*;

use crate::app::Core;
use crate::clipboard::{ClipHit, ClipKind};
use crate::config::{self, Settings};
use crate::desktop::apps::{self, App as Program, Kind};
use crate::desktop::windows;
use crate::history;
use crate::index::filter;
use crate::index::store::{FilterFacets, Hit, Scope};
use crate::plugins::PluginHit;
use crate::ui::notice::{Notice, notice};
use crate::ui::preview::{self, Details, Source, file_name};
use crate::ui::settings_window;
use crate::ui::theme;
use where_gemma_plugin::Action;

mod actions;
mod audition;
mod catalog;
mod clipboard;
mod commands;
mod draw;
mod grid;
mod plugins;
mod search;

use catalog::Catalog;
pub(crate) use commands::LOOKS;
use grid::Grid;
use search::{Job, Trouble};

actions!(
    launcher,
    [
        SelectNext,
        SelectPrev,
        TileLeft,
        TileRight,
        PrevMatch,
        NextMatch,
        ToggleActions,
        Close,
        FindSimilar,
        StepBack,
        CopySelected,
        CopyPath,
        PlayAudio,
        TogglePlayback
    ]
);
const CONTEXT: &str = "Launcher";
/// The query field, which has its own uses for Tab and Backspace.
const FIELD: &str = "Launcher > Input";

const PANEL_W: f32 = 880.;
const BAR_H: f32 = 60.;
/// The least height that holds the field's right-click menu: Linux has no native popup, so
/// gpui draws it inside the window.
const MENU_H: f32 = 180.;
const FULL_H: f32 = 560.;
const FOOT_H: f32 = 44.;
const LIST_W: f32 = 340.;
/// The preview's picture is no wider or taller than this.
const PICTURE: f32 = PANEL_W - LIST_W - 40.;
const ROW_H: f32 = 50.;
const MISSING_H: f32 = 320.;
/// Bounded background list preview decodes, texture cache size, and arrow-hold debounce.
const PREVIEW_JOBS: usize = 2;
const PREVIEW_KEPT: usize = 32;
const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(60);
/// Folders listed on the first-run panel before "and n more".
const FIRST_RUN_FOLDERS: usize = 6;
/// gpui-kit's client frame margin for its shadow (`window_border::SHADOW_SIZE`); layer
/// surfaces get the frame too, since they have no server-side decorations.
const PAD: f32 = 20.;

/// The notice, whether this is the first run, and the counts and time left where shown.
type Drawn = (Option<Notice>, bool, Option<(usize, usize, Option<String>)>);

/// Looks every second and repaints only when what `drawn` says the view draws has changed, until
/// the task is dropped.
pub fn watch<V: 'static, T: PartialEq + 'static>(
    cx: &mut Context<V>,
    drawn: impl Fn(&V) -> T + 'static,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        let mut last = None;
        loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let changed = this.update(cx, |view, cx| {
                let now = Some(drawn(view));
                if now != last {
                    last = now;
                    cx.notify();
                }
            });
            if changed.is_err() {
                break;
            }
        }
    })
}

pub(super) fn schedule_reap(plugins: &Arc<crate::plugins::Registry>, exec: &BackgroundExecutor) {
    if !plugins.has_running_workers() || !plugins.start_reaper() {
        return;
    }
    let plugins = plugins.clone();
    let timer_exec = exec.clone();
    exec.spawn(async move {
        loop {
            timer_exec
                .timer(crate::plugins::WORKER_IDLE_REAP + Duration::from_secs(1))
                .await;
            plugins.reap_idle();
            if !plugins.has_running_workers() {
                plugins.finish_reaper();
                if !plugins.has_running_workers() || !plugins.start_reaper() {
                    break;
                }
            }
        }
    })
    .detach();
}

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("down", SelectNext, Some(CONTEXT)),
        KeyBinding::new("up", SelectPrev, Some(CONTEXT)),
        KeyBinding::new("ctrl-n", SelectNext, Some(CONTEXT)),
        KeyBinding::new("ctrl-p", SelectPrev, Some(CONTEXT)),
        KeyBinding::new("alt-left", PrevMatch, Some(FIELD)),
        KeyBinding::new("alt-left", PrevMatch, Some(CONTEXT)),
        KeyBinding::new("ctrl-[", PrevMatch, Some(FIELD)),
        KeyBinding::new("ctrl-[", PrevMatch, Some(CONTEXT)),
        KeyBinding::new("alt-right", NextMatch, Some(FIELD)),
        KeyBinding::new("alt-right", NextMatch, Some(CONTEXT)),
        KeyBinding::new("ctrl-]", NextMatch, Some(FIELD)),
        KeyBinding::new("ctrl-]", NextMatch, Some(CONTEXT)),
        KeyBinding::new("ctrl-k", ToggleActions, Some(FIELD)),
        KeyBinding::new("ctrl-k", ToggleActions, Some(CONTEXT)),
        KeyBinding::new("escape", Close, Some(CONTEXT)),
        KeyBinding::new("tab", FindSimilar, Some(FIELD)),
        KeyBinding::new("backspace", StepBack, Some(FIELD)),
        KeyBinding::new("left", TileLeft, Some(FIELD)),
        KeyBinding::new("right", TileRight, Some(FIELD)),
        KeyBinding::new("ctrl-c", CopySelected, Some(FIELD)),
        KeyBinding::new("ctrl-c", CopySelected, Some(CONTEXT)),
        KeyBinding::new("ctrl-shift-c", CopyPath, Some(FIELD)),
        KeyBinding::new("ctrl-shift-c", CopyPath, Some(CONTEXT)),
        KeyBinding::new("space", PlayAudio, Some(FIELD)),
        KeyBinding::new("ctrl-space", TogglePlayback, Some(FIELD)),
        KeyBinding::new("ctrl-space", TogglePlayback, Some(CONTEXT)),
    ]);
    // A launcher the compositor closed must not stay alive, playing.
    cx.on_window_closed(|cx, id| {
        let open = cx.try_global::<OpenLauncher>().and_then(|o| o.0.as_ref());
        if open.is_some_and(|(handle, _)| handle.window_id() == id) {
            cx.set_global(OpenLauncher(None));
        }
        cx.spawn(async move |cx| {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            if cx.update(|cx| cx.windows().is_empty()) {
                cx.background_executor()
                    .spawn(async {
                        // SAFETY: takes no pointer; returns freed heap pages after window drop.
                        unsafe { libc::malloc_trim(0) };
                    })
                    .detach();
            }
        })
        .detach();
    })
    .detach();
}

#[derive(Clone)]
struct OpenLauncher(Option<(AnyWindowHandle, Entity<Launcher>)>);
impl Global for OpenLauncher {}

/// The window size for a panel `h` tall. `pad` adds the frame's margin, which every resize
/// counts; only a layer surface's first size leaves it to the compositor's configure.
fn outer_size(h: f32, pad: bool) -> Size<Pixels> {
    let pad = if pad { 2. * PAD } else { 0. };
    size(px(PANEL_W + pad), px(h + pad))
}

/// The open launcher, if its window still exists.
fn current(cx: &mut App) -> Option<(AnyWindowHandle, Entity<Launcher>)> {
    let (handle, launcher) = cx.try_global::<OpenLauncher>()?.0.clone()?;
    handle.update(cx, |_, _, _| ()).ok()?;
    Some((handle, launcher))
}

/// Opens the launcher, or closes it if it is open.
pub fn toggle(core: Arc<Core>, cx: &mut App) {
    match current(cx) {
        Some((handle, _)) => {
            cx.set_global(OpenLauncher(None));
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        None => {
            open(core, cx);
        }
    }
}

/// Opens the launcher if it isn't open.
pub fn show(core: Arc<Core>, cx: &mut App) {
    if current(cx).is_none() {
        open(core, cx);
    }
}

/// Opens the launcher (if needed) showing files similar to `path`.
pub fn similar(core: Arc<Core>, path: PathBuf, cx: &mut App) {
    let Some((handle, launcher)) = current(cx).or_else(|| open(core, cx)) else {
        return;
    };
    let _ = handle.update(cx, |_, window, cx| {
        launcher.update(cx, |l, cx| l.example(path, window, cx))
    });
}

/// Opens the launcher (if needed) with `query` typed in.
pub fn find(core: Arc<Core>, query: String, cx: &mut App) {
    let Some((handle, launcher)) = current(cx).or_else(|| open(core, cx)) else {
        return;
    };
    let _ = handle.update(cx, |_, window, cx| {
        launcher.update(cx, |l, cx| {
            (l.scope, l.palette, l.back) = (None, None, Vec::new());
            l.set_query(query, window, cx);
            l.typed(window, cx);
        })
    });
}

fn open(core: Arc<Core>, cx: &mut App) -> Option<(AnyWindowHandle, Entity<Launcher>)> {
    // KWin puts an output-less layer surface on the active output, which is only known after
    // mapping, and gpui can't move a mapped surface's margin: size for the shortest display.
    let top = cx
        .displays()
        .iter()
        .map(|d| d.bounds().size.height * 0.2)
        .min()
        .unwrap_or(px(200.));
    // The first-run and missing-model panels are there from the start, so open at their height.
    let height = panel_height(idle_body(&core));
    let options = |kind: WindowKind, layer: bool, cx: &App| WindowOptions {
        kind,
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            outer_size(height, !layer),
            cx,
        ))),
        titlebar: None,
        // KWin and ext-background-effect compositors blur behind the frame; others show it plain.
        window_background: WindowBackgroundAppearance::Blurred,
        app_id: Some(crate::app::APP_ID.into()),
        is_resizable: false,
        ..Default::default()
    };
    // A layer surface can be placed (top-centered), stays above fullscreen apps and
    // off the taskbar. Compositors without wlr-layer-shell get a plain window.
    let layer = WindowKind::LayerShell(LayerShellOptions {
        namespace: "where-gemma".into(),
        layer: Layer::Overlay,
        anchor: Anchor::TOP,
        margin: Some((top, px(0.), px(0.), px(0.))),
        // Exclusive would hold the keyboard on wlroots; OnDemand lets a click elsewhere take focus,
        // which closes the launcher, as KRunner does.
        keyboard_interactivity: KeyboardInteractivity::OnDemand,
        ..Default::default()
    });
    let try_open = |kind: WindowKind, layer: bool, cx: &mut App| {
        let core = core.clone();
        gpui_kit::open_window(options(kind, layer, cx), cx, |window, cx| {
            theme::follow(window, cx);
            cx.new(|cx| Launcher::new(core, window, cx))
        })
    };
    match try_open(layer, true, cx).or_else(|_| try_open(WindowKind::Normal, false, cx)) {
        Ok(opened) => {
            cx.set_global(OpenLauncher(Some(opened.clone())));
            Some(opened)
        }
        Err(e) => {
            eprintln!("where-gemma: can't open launcher: {e:#}");
            None
        }
    }
}

/// What is under the bar before anything is typed.
fn idle_body(core: &Core) -> Body {
    match () {
        _ if core.model_missing => Body::NoModel,
        _ if core.control.first_run() => Body::FirstRun,
        _ => Body::None,
    }
}

/// Fixed heights: none depends on what the window measures.
fn panel_height(body: Body) -> f32 {
    match body {
        Body::None => BAR_H,
        Body::Results => FULL_H,
        Body::NoModel => MISSING_H,
        Body::FirstRun => {
            let folders = config::get().folders.len();
            let rows = folders.min(FIRST_RUN_FOLDERS) + usize::from(folders > FIRST_RUN_FOLDERS);
            252. + 34. * rows as f32
        }
    }
}

/// What the chip in the field narrows the search to.
#[derive(Clone, Debug, PartialEq)]
enum Chip {
    Only(Scope),
    Plugin {
        id: String,
        name: String,
        prefix: String,
    },
    Similar(PathBuf),
    SimilarImage {
        id: u64,
        bytes: Arc<Vec<u8>>,
        scope: Scope,
    },
}

/// Where Backspace on an empty field returns to.
struct Step {
    scope: Option<Chip>,
    query: String,
    selected: Option<PathBuf>,
}

/// What is under the bar.
#[derive(Clone, Copy, PartialEq)]
enum Body {
    None,
    FirstRun,
    NoModel,
    Results,
}

type Key = (PathBuf, String);

pub struct Launcher {
    core: Arc<Core>,
    input: Entity<InputState>,
    placeholder: String,
    scope: Option<Chip>,
    palette: Option<commands::PaletteState>,
    facets: FilterFacets,
    actions_menu: Option<actions::ActionMenu>,
    back: Vec<Step>,
    /// Built-in and external plugin matches, merged at the top of the list.
    builtin_hits: Vec<PluginHit>,
    external_hits: Vec<PluginHit>,
    plugin_hits: Vec<PluginHit>,
    fallback_hits: Vec<PluginHit>,
    plugin_gen: u64,
    /// The apps that match, listed after plugins and above the files.
    apps: Vec<Arc<Program>>,
    /// The first app is a good enough match to be what Enter means.
    good_app: bool,
    /// Matching clipboard history entries when scoped to `Clipboard`.
    clip_hits: Vec<ClipHit>,
    /// The name matches, then the rest.
    hits: Vec<Hit>,
    names: usize,
    /// The rest are word matches, the model having failed.
    by_words: bool,
    /// The query the current `hits` answer, for highlighting.
    query: String,
    selected: usize,
    active_match: usize,
    /// The user moved the selection, so it follows that file through new results.
    picked: bool,
    /// They moved it since last typing, so in the grid ← moves it back, not the caret.
    stepped: bool,
    /// The file to select once it is listed, after a step back.
    wanted: Option<PathBuf>,
    /// Which recent query ↑ last put in the field.
    recall: Option<usize>,
    /// The sound of the selected recording or video, while it plays.
    audition: Option<audition::Audition>,
    /// A plugin is still reading what it answers from.
    loading: bool,
    /// Counts searches asked for; `answered` and `listed` are the newest one the model has
    /// answered and the one `hits` came from.
    generation: u64,
    answered: u64,
    listed: u64,
    /// One model search runs at a time; only the latest waits behind it.
    busy: bool,
    next: Option<Job>,
    /// The running search has outlasted `GRACE`.
    slow: bool,
    trouble: Option<Trouble>,
    show_detail: bool,
    /// Why the last Enter did nothing, until the next keystroke.
    open_error: Option<String>,
    /// A result is being opened; a second Enter waits.
    opening: bool,
    /// Whether results were showing at the last render.
    expanded: bool,
    /// The panel height last requested, so the window is only resized on change.
    height: f32,
    scroll: ScrollHandle,
    grid: Grid,
    /// Preview image per (path, loc): absent = not asked yet, `None` = rendering.
    thumbs: HashMap<Key, Option<Option<Arc<RenderImage>>>>,
    preview_order: VecDeque<Key>,
    preview_jobs: usize,
    preview_pending: Option<Key>,
    preview_ready: Option<Key>,
    preview_timer: Option<Task<()>>,
    /// Enter's verb and the file's facts, likewise.
    details: HashMap<Key, Option<Details>>,
    /// What the preview pane shows: the selected hit, or the one before it while the
    /// selected hit's image is still on the way.
    shown: Option<(Hit, Source, Option<Arc<RenderImage>>)>,
    first_run_counts: HashMap<String, Option<usize>>,
    first_run_done: Option<usize>,
    _subs: [Subscription; 3],
    _ticker: Task<()>,
}

impl Launcher {
    fn new(core: Arc<Core>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx));
        input.update(cx, |input, cx| input.focus(window, cx));
        let typed = cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            InputEvent::Change => this.typed(window, cx),
            InputEvent::PressEnter { secondary, .. } => this.open_selected(*secondary, window, cx),
            _ => {}
        });
        let blur = cx.observe_window_activation(window, |_, window, cx| {
            if !window.is_window_active() {
                close(window, cx);
            }
        });
        // What was installed or removed since the last look.
        catalog::rescan(cx);
        let plugin_registry = core.plugins.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .spawn(async move { plugin_registry.reload() })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.plugin_scoped() {
                    this.search(cx);
                }
            });
        })
        .detach();
        let facet_core = core.clone();
        cx.spawn(async move |this, cx| {
            let facets = cx
                .background_executor()
                .spawn(async move {
                    let roots = config::get().roots();
                    facet_core
                        .store
                        .conn()
                        .and_then(|conn| facet_core.store.filter_facets(&conn, &roots))
                        .unwrap_or_default()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.facets = facets;
                let raw = this.value(cx);
                let in_val = matches!(
                    this.palette.as_ref().map(|p| p.mode),
                    Some(commands::PaletteMode::FilterValue { .. })
                );
                if (in_val || this.palette.is_none())
                    && let Some(pal) = commands::match_palette(
                        &raw,
                        this.scope.as_ref(),
                        &this.core.plugins.list(),
                        &this.facets,
                        in_val,
                        this.core.control.shown_effort(),
                    )
                {
                    this.palette = Some(pal);
                    this.clear(cx);
                    this.selected = 0;
                }
                cx.notify();
            });
        })
        .detach();
        let scanned = cx.observe_global::<Catalog>(|this, cx| this.list_apps(cx));
        let _ticker = watch(cx, Self::indexing_drawn);
        let height = panel_height(idle_body(&core));
        // A resize asked for before the surface's first configure is lost (`find` with the
        // missing-model panel up, say): ask once more, never in a loop.
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let _ = this.update_in(cx, |this, window, _| {
                if this.height != height {
                    window.resize(outer_size(this.height, true));
                }
            });
        })
        .detach();
        Self {
            core,
            input,
            placeholder: String::new(),
            scope: None,
            palette: None,
            facets: FilterFacets::default(),
            actions_menu: None,
            back: Vec::new(),
            builtin_hits: Vec::new(),
            external_hits: Vec::new(),
            plugin_hits: Vec::new(),
            fallback_hits: Vec::new(),
            plugin_gen: 0,
            apps: Vec::new(),
            good_app: false,
            clip_hits: Vec::new(),
            hits: Vec::new(),
            names: 0,
            by_words: false,
            query: String::new(),
            selected: 0,
            active_match: 0,
            picked: false,
            stepped: false,
            wanted: None,
            recall: None,
            audition: None,
            loading: false,
            generation: 0,
            answered: 0,
            listed: 0,
            busy: false,
            next: None,
            slow: false,
            trouble: None,
            show_detail: false,
            open_error: None,
            opening: false,
            expanded: false,
            height,
            scroll: ScrollHandle::new(),
            grid: Grid::default(),
            thumbs: HashMap::new(),
            preview_order: VecDeque::new(),
            preview_jobs: 0,
            preview_pending: None,
            preview_ready: None,
            preview_timer: None,
            details: HashMap::new(),
            shown: None,
            first_run_counts: HashMap::new(),
            first_run_done: None,
            _subs: [typed, blur, scanned],
            _ticker,
        }
    }

    /// Everything of the indexing state that the launcher draws. The counts and time left
    /// move every second, so they count only where a panel shows them.
    fn indexing_drawn(&self) -> Drawn {
        let control = &self.core.control;
        let first_run = control.first_run();
        let counts = (first_run || self.rows() == 0).then(|| {
            let s = control.status();
            (s.done, s.total, s.eta.map(crate::app::time_left))
        });
        (self.notice(), first_run, counts)
    }

    fn value(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    /// Puts `text` in the field without searching.
    fn set_query(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, cx| input.set_value(text, window, cx));
    }

    /// The rows that can be selected: commands while palette is open, else plugins, apps, clipboard, files.
    fn rows(&self) -> usize {
        match &self.palette {
            Some(pal) => pal.commands.len(),
            None => {
                self.plugin_hits.len()
                    + self.apps.len()
                    + self.clip_hits.len()
                    + self.hits.len()
                    + self.fallback_hits.len()
            }
        }
    }

    pub(super) fn plugin_hit(&self, ix: usize) -> Option<&PluginHit> {
        if let Some(ph) = self.plugin_hits.get(ix) {
            return Some(ph);
        }
        let tail =
            self.plugin_hits.len() + self.apps.len() + self.clip_hits.len() + self.hits.len();
        self.fallback_hits.get(ix.checked_sub(tail)?)
    }

    pub(super) fn app(&self, ix: usize) -> Option<&Arc<Program>> {
        self.apps.get(ix.checked_sub(self.plugin_hits.len())?)
    }

    pub(super) fn clip_hit(&self, ix: usize) -> Option<&ClipHit> {
        self.clip_hits
            .get(ix.checked_sub(self.plugin_hits.len() + self.apps.len())?)
    }

    /// The file on row `ix`; `None` for a plugin, app, or clipboard row.
    fn hit(&self, ix: usize) -> Option<&Hit> {
        self.hits
            .get(ix.checked_sub(self.plugin_hits.len() + self.apps.len() + self.clip_hits.len())?)
    }

    /// The selected file's hit with `active_match` applied (for preview, footer, and Enter).
    pub(super) fn active_hit(&self, ix: usize) -> Option<Hit> {
        let hit = self.hit(ix)?;
        if ix == self.selected {
            Some(hit.at_match(self.active_match))
        } else {
            Some(hit.clone())
        }
    }

    /// What tells a row apart: plugin key, file, clipboard key, or app's desktop entry.
    fn path_at(&self, ix: usize) -> Option<&Path> {
        if let Some(ph) = self.plugin_hit(ix) {
            Some(&ph.key)
        } else if let Some(app) = self.app(ix) {
            Some(&app.file)
        } else if let Some(clip) = self.clip_hit(ix) {
            Some(&clip.key)
        } else {
            self.hit(ix).map(|h| h.path.as_path())
        }
    }

    /// The list's child that is row `ix`: the band headers sit between rows.
    fn child_of(&self, ix: usize) -> usize {
        if let Some(pal) = &self.palette {
            let groups: Vec<_> = pal.commands.iter().map(|c| c.group).collect();
            return commands::palette_child_index(&groups, ix);
        }
        let plugin_ids: Vec<&str> = self
            .plugin_hits
            .iter()
            .map(|h| h.plugin_id.as_str())
            .collect();
        let fallback_ids: Vec<&str> = self
            .fallback_hits
            .iter()
            .map(|h| h.plugin_id.as_str())
            .collect();
        list_child_index(
            &plugin_ids,
            self.apps.len(),
            self.clip_hits.len(),
            self.names,
            self.hits.len(),
            &fallback_ids,
            ix,
        )
    }

    /// The programs scope lists every app and no files.
    fn programs(&self) -> bool {
        self.scope == Some(Chip::Only(Scope::Programs))
    }

    pub(super) fn clipboard(&self) -> bool {
        self.scope == Some(Chip::Only(Scope::Clipboard))
    }

    fn recent(&self) -> bool {
        self.scope == Some(Chip::Only(Scope::Recent))
    }

    fn windows(&self) -> bool {
        self.scope == Some(Chip::Only(Scope::Windows))
    }

    /// Has an on-demand plugin read what changed, off the UI thread, then asks it again.
    fn load_plugin(&mut self, id: String, cx: &mut Context<Self>) {
        let registry = self.core.plugins.clone();
        self.loading = true;
        cx.spawn(async move |this, cx| {
            let asked = id.clone();
            let loaded = cx
                .background_executor()
                .spawn(async move { registry.load(&asked) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                let scoped =
                    matches!(&this.scope, Some(Chip::Plugin { id: now, .. }) if *now == id);
                if loaded && scoped && this.palette.is_none() {
                    this.search(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn plugin_scoped(&self) -> bool {
        matches!(self.scope, Some(Chip::Plugin { .. }))
    }

    fn sync_plugins(&mut self) {
        let mut merged = Vec::with_capacity(self.builtin_hits.len() + self.external_hits.len());
        merged.extend(self.builtin_hits.iter().cloned());
        merged.extend(self.external_hits.iter().cloned());
        merged.sort_by_key(|h| std::cmp::Reverse(h.item.priority));
        let split = merged.partition_point(|h| h.item.priority >= 0);
        let fallback = merged.split_off(split);
        self.relist(|this| {
            this.plugin_hits = merged;
            this.fallback_hits = fallback;
        });
    }

    /// Lists the apps for what the field and chip say now; a file scope or active filter has none.
    fn list_apps(&mut self, cx: &mut Context<Self>) {
        let all = self.programs();
        let value = self.value(cx);
        let (apps, good) = match cx.try_global::<Catalog>() {
            Some(catalog)
                if self.palette.is_none()
                    && (all || (self.scope.is_none() && !filter::has_filter_syntax(&value))) =>
            {
                apps::find(&catalog.apps, &value, all)
            }
            _ => (Vec::new(), false),
        };
        self.relist(|this| (this.apps, this.good_app) = (apps, good));
        cx.notify();
    }

    /// Changes the rows and puts the selection back: on the picked one if it is still listed,
    /// else on the default.
    fn relist(&mut self, change: impl FnOnce(&mut Self)) {
        let was = self.path_at(self.selected).map(Path::to_path_buf);
        let keep = self
            .wanted
            .clone()
            .or_else(|| was.clone().filter(|_| self.picked));
        change(self);
        let rows = (0..self.rows()).filter_map(|ix| self.path_at(ix));
        let found = search::reselect(keep.as_deref(), rows);
        let ix = found.unwrap_or_else(|| {
            default_row(
                self.plugin_scoped(),
                self.plugin_hits.first().map(|h| h.item.priority),
                self.plugin_hits.len(),
                self.good_app,
                self.apps.len(),
                self.clip_hits.len(),
                self.hits.len(),
            )
        });
        let moved = ix != self.selected || was.as_deref() != self.path_at(ix);
        self.picked = found.is_some();
        self.selected = ix;
        if was.as_deref() != self.path_at(ix) {
            self.active_match = 0;
        } else if let Some(hit) = self.hit(ix) {
            if self.active_match >= hit.match_count() {
                self.active_match = 0;
            }
        } else {
            self.active_match = 0;
        }
        // Scroll only when the selection moves, so a wheel-scrolled list stays put.
        if moved {
            self.reveal_selected();
        }
    }

    fn grid_shown(&self) -> bool {
        self.palette.is_none()
            && matches!(
                self.scope,
                Some(Chip::Only(only) | Chip::SimilarImage { scope: only, .. }) if only.is_grid()
            )
    }

    fn reveal_selected(&self) {
        match self.grid_shown() {
            true => self.grid.reveal(self.names, self.hits.len(), self.selected),
            false => self.scroll.scroll_to_item(self.child_of(self.selected)),
        }
    }

    /// Selects without scrolling: under a pointer, a second click must find the same tile.
    fn pick(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.open_error = None;
        if ix < self.rows() {
            if self.selected != ix {
                self.active_match = 0;
            }
            self.selected = ix;
            self.picked = true;
            self.stepped = true;
            self.wanted = None;
        }
        cx.notify();
    }

    fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.pick(ix, cx);
        if ix < self.rows() {
            self.reveal_selected();
        }
    }

    pub(super) fn step_match(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(hit) = self.hit(self.selected) else {
            return;
        };
        let count = hit.match_count();
        if count <= 1 || self.palette.is_some() || self.actions_menu.is_some() || self.grid_shown()
        {
            return;
        }
        self.active_match = if forward {
            (self.active_match + 1) % count
        } else {
            (self.active_match + count - 1) % count
        };
        if let Some(next_hit) = self.active_hit(self.selected) {
            self.preview_ready = Some((next_hit.path, next_hit.loc));
        }
        self.request(window, cx);
        self.update_preview();
        cx.notify();
    }

    /// What the field and chip ask for, as it could be typed again; `None` with nothing typed
    /// or for a search by example.
    fn full_query(&self, cx: &App) -> Option<String> {
        let words = self.value(cx);
        let words = words.trim();
        let prefix = match &self.scope {
            None => String::new(),
            Some(Chip::Only(only)) => only.prefix(),
            Some(Chip::Plugin { prefix, .. }) => prefix.clone(),
            Some(Chip::Similar(_) | Chip::SimilarImage { .. }) => return None,
        };
        (!words.is_empty()).then(|| format!("{prefix} {words}").trim_start().to_string())
    }

    /// Keeps the query a result was activated from, for ↑.
    fn remember(&self, cx: &App) {
        // ↑ then Enter must not repeat a power action.
        let app = self.app(self.selected);
        if app.is_some_and(|app| app.kind == Kind::Session) {
            return;
        }
        if let Some(query) = self.full_query(cx) {
            history::searched(&query);
        }
    }

    /// ↑ on an empty bar brings back the last query; again, with the selection still at the
    /// top and the text untouched, the one before. Says whether the key was used.
    fn recall_older(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let empty = self.scope.is_none() && self.palette.is_none() && self.value(cx).is_empty();
        let at_top = !self.stepped || self.selected == 0;
        if !empty && (self.recall.is_none() || !at_top) {
            return false;
        }
        let recent = history::load().recent;
        let next = match self.recall {
            Some(at) if !empty && recent.get(at) == self.full_query(cx).as_ref() => at + 1,
            _ if empty => 0,
            _ => return false,
        };
        // At the oldest the key does nothing.
        if let Some(query) = recent.get(next) {
            self.clear(cx);
            self.prefill_example(query.clone(), window, cx);
            self.recall = Some(next);
        }
        !recent.is_empty()
    }

    /// ↑ and ↓: the next row of the list, or of the grid, or the open action menu.
    fn vertical(&mut self, down: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.actions_menu {
            let len = menu.items.len();
            if len > 0 {
                menu.selected = if down {
                    (menu.selected + 1) % len
                } else {
                    (menu.selected + len - 1) % len
                };
                cx.notify();
            }
            return;
        }
        if !down && self.recall_older(window, cx) {
            return;
        }
        // Even at an end of the list, the arrows say the selection is what's being worked.
        self.stepped |= self.rows() > 0;
        let ix = match self.grid_shown() {
            true => grid::step(self.names, self.hits.len(), self.selected, down),
            false if down => self.selected + 1,
            false => self.selected.saturating_sub(1),
        };
        self.select(ix, cx);
    }

    /// ← and → are the grid's only where they wouldn't edit the text: the caret at its end,
    /// and for ←, a selection moved since the last keystroke.
    fn sideways(&mut self, right: bool, cx: &mut Context<Self>) {
        let input = self.input.read(cx);
        let caret = input.selected_range();
        let at_end = caret.is_empty() && caret.end == input.value().len();
        let to = match right {
            true => Some(self.selected + 1).filter(|ix| *ix < self.rows()),
            false => self.selected.checked_sub(1).filter(|_| self.stepped),
        };
        match to {
            Some(ix) if at_end && self.grid_shown() => self.select(ix, cx),
            _ => cx.propagate(),
        }
    }

    fn launch_in_bg(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        work: impl FnOnce() -> anyhow::Result<Option<String>> + Send + 'static,
    ) {
        if std::mem::replace(&mut self.opening, true) {
            return;
        }
        let task = cx.background_executor().spawn(async move { work() });
        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.opening = false;
                match res {
                    Ok(copy) => {
                        if let Some(text) = copy {
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                        }
                        close(window, cx);
                    }
                    Err(e) => {
                        this.open_error = Some(format!("{e:#}."));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn execute_plugin_action(
        &mut self,
        plugin_id: String,
        item_id: String,
        secondary: bool,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            Action::Copy { text } => {
                // Wayland clipboard writes require focus and an input serial, before closing.
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                close(window, cx);
            }
            Action::Open { target } => {
                self.launch_in_bg(window, cx, move || {
                    crate::desktop::open::launch(&["xdg-open", &target])?;
                    Ok(None)
                });
            }
            Action::Launch { argv, cwd } => {
                self.launch_in_bg(window, cx, move || {
                    crate::desktop::open::launch_in(&argv, cwd.as_deref().map(Path::new))?;
                    Ok(None)
                });
            }
            Action::Callback => {
                let core = self.core.clone();
                let exec = cx.background_executor().clone();
                self.launch_in_bg(window, cx, move || {
                    if plugin_id == windows::ID {
                        windows::activate(&item_id)?;
                        return Ok(None);
                    }
                    let res = core.plugins.activate(&plugin_id, &item_id, secondary);
                    schedule_reap(&core.plugins, &exec);
                    match res? {
                        Some(Action::Copy { text }) => Ok(Some(text)),
                        Some(Action::Open { target }) => {
                            crate::desktop::open::launch(&["xdg-open", &target])?;
                            Ok(None)
                        }
                        Some(Action::Launch { argv, cwd }) => {
                            crate::desktop::open::launch_in(&argv, cwd.as_deref().map(Path::new))?;
                            Ok(None)
                        }
                        None | Some(Action::Callback) => Ok(None),
                    }
                });
            }
        }
    }

    pub(super) fn refresh_first_run_counts(&mut self, cx: &mut Context<Self>) {
        let done = self.core.control.status().done;
        if self.first_run_done == Some(done) {
            return;
        }
        self.first_run_done = Some(done);
        let core = self.core.clone();
        let folders: Vec<String> = config::get()
            .folders
            .iter()
            .map(|f| f.path.clone())
            .collect();
        cx.spawn(async move |this, cx| {
            let counts: HashMap<String, Option<usize>> = cx
                .background_executor()
                .spawn(async move {
                    folders
                        .into_iter()
                        .map(|folder| {
                            let path = config::untilde(&folder);
                            if !path.is_dir() {
                                return (folder, None);
                            }
                            let count = core
                                .store
                                .with_read_conn(|conn| core.store.file_count(conn, Some(&path)))
                                .unwrap_or(0);
                            (folder, Some(count))
                        })
                        .collect()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.first_run_counts = counts;
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn toggle_actions(&mut self, cx: &mut Context<Self>) {
        if self.actions_menu.is_some() {
            self.actions_menu = None;
            cx.notify();
            return;
        }
        if let Some(pal) = &self.palette {
            // A saved search is the one command with something to do besides use it.
            let saved = pal.commands.get(self.selected).map(|cmd| &cmd.action);
            if let Some(commands::CommandAction::Saved(query)) = saved {
                let items = vec![actions::pin_search(query.clone(), true)];
                self.actions_menu = Some(actions::ActionMenu {
                    title: query.clone(),
                    subtitle: "Saved search".into(),
                    items,
                    selected: 0,
                });
                cx.notify();
            }
            return;
        }
        let (mut title, mut subtitle, mut items) = if let Some(ph) = self.plugin_hit(self.selected)
        {
            let sub = if ph.item.subtitle.is_empty() {
                ph.plugin_name.clone()
            } else {
                ph.item.subtitle.clone()
            };
            (
                ph.item.title.clone(),
                sub,
                actions::build_plugin_actions(ph),
            )
        } else if let Some(app) = self.app(self.selected) {
            let kind = match app.kind {
                crate::desktop::apps::Kind::App => "Application",
                crate::desktop::apps::Kind::Settings => "System settings",
                crate::desktop::apps::Kind::Session => "Session",
            };
            (
                app.name.clone(),
                kind.into(),
                actions::build_app_actions(app),
            )
        } else if let Some(clip) = self.clip_hit(self.selected) {
            (
                crate::clipboard::clip_title(clip),
                "Clipboard".into(),
                actions::build_clipboard_actions(clip, self.core.model_missing),
            )
        } else if let Some(hit) = self.active_hit(self.selected) {
            let key = (hit.path.clone(), hit.loc.clone());
            let open_verb = self
                .details
                .get(&key)
                .and_then(Option::as_ref)
                .map_or_else(|| "Open".to_string(), |d| d.verb.clone());
            let roots = config::get().roots();
            (
                preview::file_name(&hit.path),
                hit.path.parent().map(preview::tilde).unwrap_or_default(),
                actions::build_file_actions(&hit, open_verb, self.core.model_missing, &roots),
            )
        } else {
            (String::new(), String::new(), Vec::new())
        };
        if let Some(query) = self.full_query(cx) {
            let pinned = history::load().saved.contains(&query);
            let mut pin = actions::pin_search(query.clone(), pinned);
            if items.is_empty() {
                title = query;
                subtitle = "Current search".into();
            } else {
                pin.sep_before = true;
            }
            items.push(pin);
        }
        if !items.is_empty() {
            self.actions_menu = Some(actions::ActionMenu {
                title,
                subtitle,
                items,
                selected: 0,
            });
            cx.notify();
        }
    }

    pub(super) fn run_action_menu(
        &mut self,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(menu) = self.actions_menu.take() else {
            return;
        };
        let pick = index.unwrap_or(menu.selected);
        let Some(item) = menu.items.into_iter().nth(pick) else {
            cx.notify();
            return;
        };
        cx.notify();
        if item.op.activates() {
            self.remember(cx);
            self.audition = None;
        }
        match item.op {
            actions::MenuOp::OpenFile { path, loc } => {
                self.launch_in_bg(window, cx, move || {
                    crate::desktop::open::open(&path, &loc)?;
                    history::opened(&path);
                    Ok(None)
                });
            }
            actions::MenuOp::ToggleSaved(query) => {
                history::toggle_saved(&query);
                if self.palette.is_some() {
                    self.typed(window, cx);
                }
            }
            actions::MenuOp::RevealFile(path) => {
                self.launch_in_bg(window, cx, move || {
                    crate::desktop::open::reveal(&path)?;
                    Ok(None)
                });
            }
            actions::MenuOp::CopyImage(path) => {
                self.launch_in_bg(window, cx, move || {
                    crate::desktop::open::copy_image(&path)?;
                    Ok(None)
                });
            }
            actions::MenuOp::CopyFile(path) => {
                self.launch_in_bg(window, cx, move || {
                    crate::desktop::open::copy_file(&path)?;
                    Ok(None)
                });
            }
            actions::MenuOp::CopyText(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                close(window, cx);
            }
            actions::MenuOp::FindSimilar(path) => {
                self.example(path, window, cx);
            }
            actions::MenuOp::ExcludePath(path) => {
                let core = self.core.clone();
                cx.spawn_in(window, async move |this, cx| {
                    let res = cx
                        .background_executor()
                        .spawn(async move {
                            actions::exclude_from_index(&core, &path)?;
                            let roots = config::get().roots();
                            let facets = core
                                .store
                                .conn()
                                .and_then(|c| core.store.filter_facets(&c, &roots))
                                .unwrap_or_default();
                            anyhow::Ok(facets)
                        })
                        .await;
                    let _ = this.update_in(cx, |this, _, cx| match res {
                        Ok(facets) => {
                            this.facets = facets;
                            this.search(cx);
                            cx.notify();
                        }
                        Err(e) => {
                            this.open_error = Some(format!("{e:#}."));
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
            actions::MenuOp::LaunchApp(app) => {
                self.launch_in_bg(window, cx, move || {
                    apps::launch(&app)?;
                    Ok(None)
                });
            }
            actions::MenuOp::PluginAction {
                plugin_id,
                item_id,
                secondary,
                action,
            } => {
                self.execute_plugin_action(plugin_id, item_id, secondary, action, window, cx);
            }
            actions::MenuOp::CopyClip(clip) => {
                self.copy_clip_and_close(clip, window, cx);
            }
            actions::MenuOp::TogglePinClip(id) => {
                self.mutate_clip(window, cx, move |core| {
                    let conn = core.clipboard.conn()?;
                    core.clipboard.toggle_pin(&conn, id)?;
                    Ok(())
                });
            }
            actions::MenuOp::DeleteClip(id) => {
                self.mutate_clip(window, cx, move |core| {
                    let conn = core.clipboard.conn()?;
                    core.clipboard.delete(&conn, id)
                });
            }
            actions::MenuOp::ClearClips => {
                self.mutate_clip(window, cx, move |core| {
                    let conn = core.clipboard.conn()?;
                    core.clipboard.clear(&conn, false)?;
                    Ok(())
                });
            }
        }
    }

    fn copy_clip_and_close(&mut self, clip: ClipHit, window: &mut Window, cx: &mut Context<Self>) {
        match clip.kind {
            ClipKind::Text => {
                cx.write_to_clipboard(ClipboardItem::new_string(clip.text));
                close(window, cx);
            }
            ClipKind::Image => {
                let Some(path) = clip.image_path else {
                    return;
                };
                self.launch_in_bg(window, cx, move || {
                    crate::desktop::open::copy_image(&path)?;
                    Ok(None)
                });
            }
        }
    }

    fn mutate_clip(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        op: impl FnOnce(&Core) -> anyhow::Result<()> + Send + 'static,
    ) {
        let core = self.core.clone();
        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { op(&core) })
                .await;
            let _ = this.update_in(cx, |this, _, cx| {
                match res {
                    Ok(()) => this.search(cx),
                    Err(e) => this.open_error = Some(format!("{e:#}.")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens off the UI thread: finding the default app and D-Bus calls can stall.
    fn open_selected(&mut self, reveal: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.actions_menu.is_some() {
            self.run_action_menu(None, window, cx);
            return;
        }
        if self.palette.is_some() {
            self.apply_command(self.selected, window, cx);
            return;
        }
        if let Some(ph) = self.plugin_hit(self.selected).cloned() {
            let action = match reveal {
                true => ph.item.secondary.map(|s| s.action),
                false => Some(ph.item.action),
            };
            let Some(action) = action else { return };
            self.remember(cx);
            self.execute_plugin_action(ph.plugin_id, ph.item.id, reveal, action, window, cx);
            return;
        }
        if let Some(clip) = self.clip_hit(self.selected).cloned() {
            if reveal {
                let id = clip.id;
                self.mutate_clip(window, cx, move |core| {
                    let conn = core.clipboard.conn()?;
                    core.clipboard.toggle_pin(&conn, id)?;
                    Ok(())
                });
            } else {
                self.remember(cx);
                self.copy_clip_and_close(clip, window, cx);
            }
            return;
        }
        let app = self.app(self.selected).cloned();
        let file = self
            .active_hit(self.selected)
            .map(|hit| (hit.path, hit.loc));
        // An app has no folder to show.
        if (app.is_some() && reveal) || (app.is_none() && file.is_none()) {
            return;
        }
        self.remember(cx);
        // The player takes over.
        self.audition = None;
        self.launch_in_bg(window, cx, move || {
            match (app, file) {
                (Some(app), _) => apps::launch(&app)?,
                (None, Some((path, _))) if reveal => crate::desktop::open::reveal(&path)?,
                (None, Some((path, loc))) => {
                    crate::desktop::open::open(&path, &loc)?;
                    history::opened(&path);
                }
                (None, None) => {}
            }
            Ok(None)
        });
    }

    fn apply_command(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pal) = &self.palette else {
            return;
        };
        let Some(cmd) = pal.commands.get(ix).cloned() else {
            return;
        };
        let mode = pal.mode;
        if let commands::CommandAction::Act(name) = cmd.action {
            let value = self.value(cx);
            let arg = value.trim_start().split_once(char::is_whitespace);
            let arg = arg.map_or("", |(_, arg)| arg).trim();
            match commands::parse_act(name, arg) {
                Some(act) => self.run_act(act, window, cx),
                // Picked from a few letters: its trigger in the field, and its examples.
                None if arg.is_empty() => self.prefill_example(cmd.prefix, window, cx),
                // A word it doesn't take: the palette stays up, saying so.
                None => {}
            }
            return;
        }
        self.palette = None;
        match cmd.action {
            commands::CommandAction::Scope(scope) => {
                self.scope = Some(Chip::Only(scope));
                self.set_query(String::new(), window, cx);
                self.clear(cx);
                self.search(cx);
            }
            commands::CommandAction::Plugin { id, name, prefix } => {
                self.load_plugin(id.clone(), cx);
                self.scope = Some(Chip::Plugin { id, name, prefix });
                self.set_query(String::new(), window, cx);
                self.clear(cx);
                self.search(cx);
            }
            commands::CommandAction::Filter(tok) => {
                let next = match mode {
                    commands::PaletteMode::Leading => tok,
                    commands::PaletteMode::Trailing { prefix_end } => {
                        let old = self.value(cx);
                        format!("{}{tok}", old.get(..prefix_end).unwrap_or(""))
                    }
                    commands::PaletteMode::FilterValue { token_start } => {
                        let old = self.value(cx);
                        format!("{}{tok}", old.get(..token_start).unwrap_or(""))
                    }
                };
                self.set_query(next, window, cx);
                self.typed(window, cx);
            }
            commands::CommandAction::Saved(query) => {
                self.clear(cx);
                self.prefill_example(query, window, cx);
            }
            commands::CommandAction::Act(_) => {}
        }
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    /// Does what an action says, through the tray menu's and Settings' own paths, and closes.
    fn run_act(&mut self, act: commands::Act, window: &mut Window, cx: &mut Context<Self>) {
        let core = self.core.clone();
        let appearance = window.appearance();
        close(window, cx);
        match act {
            commands::Act::Settings(None) => settings_window::show(core, cx),
            commands::Act::Settings(Some(tab)) => settings_window::show_tab(core, tab, cx),
            commands::Act::Pause => core.control.set_user_paused(true),
            commands::Act::Resume => core.control.set_user_paused(false),
            commands::Act::Snooze(long) => core.control.snooze(long),
            commands::Act::Mode(effort) => crate::ui::menu::pick_effort(&core, effort, cx),
            commands::Act::Theme(choice) => {
                let saved = cx
                    .background_executor()
                    .spawn(async move { config::save_key("theme", choice.name()) });
                let app: &mut App = cx;
                app.spawn(async move |cx| match saved.await {
                    Ok(()) => {
                        config::reload();
                        cx.update(|cx| theme::apply(appearance, cx));
                    }
                    Err(e) => eprintln!("where-gemma: theme not saved: {e:#}"),
                })
                .detach();
            }
            commands::Act::Quit => cx.quit(),
        }
        crate::desktop::tray::refresh();
    }

    fn prefill_example(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.scope = None;
        self.back.clear();
        self.palette = None;
        let text = if text.trim_start().starts_with(':') && !text.contains(char::is_whitespace) {
            format!("{text} ")
        } else {
            text
        };
        self.set_query(text, window, cx);
        self.input.update(cx, |input, cx| input.focus(window, cx));
        self.typed(window, cx);
    }

    fn dismiss_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pal) = self.palette.take() else {
            return;
        };
        match pal.mode {
            commands::PaletteMode::Leading => {
                self.set_query(String::new(), window, cx);
            }
            commands::PaletteMode::Trailing { prefix_end } => {
                let old = self.value(cx);
                let kept = old.get(..prefix_end).unwrap_or("").trim_end().to_string();
                self.set_query(kept, window, cx);
            }
            commands::PaletteMode::FilterValue { .. } => {}
        }
        self.input.update(cx, |input, cx| input.focus(window, cx));
        self.search(cx);
        cx.notify();
    }

    fn copy_selected(&mut self, path_only: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.is_some() || self.actions_menu.is_some() || self.rows() == 0 {
            return;
        }
        self.remember(cx);
        if let Some(ph) = self.plugin_hit(self.selected).cloned() {
            let text = match ph.item.action {
                Action::Copy { text } => text,
                Action::Open { target } => target,
                Action::Launch { cwd: Some(dir), .. } => dir,
                Action::Launch { argv, .. } => argv.join(" "),
                Action::Callback => ph.item.title,
            };
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            close(window, cx);
            return;
        }
        if let Some(app) = self.app(self.selected) {
            // A session action has no file to name.
            if app.kind == Kind::Session {
                return;
            }
            cx.write_to_clipboard(ClipboardItem::new_string(
                app.file.to_string_lossy().into_owned(),
            ));
            close(window, cx);
            return;
        }
        if let Some(clip) = self.clip_hit(self.selected).cloned() {
            match (path_only, clip.kind, &clip.image_path) {
                (true, ClipKind::Image, Some(p)) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        p.to_string_lossy().into_owned(),
                    ));
                    close(window, cx);
                }
                _ => self.copy_clip_and_close(clip, window, cx),
            }
            return;
        }
        let Some(hit) = self.active_hit(self.selected) else {
            return;
        };
        let path = hit.path;
        if path_only {
            cx.write_to_clipboard(ClipboardItem::new_string(
                path.to_string_lossy().into_owned(),
            ));
            close(window, cx);
        } else if preview::kind(&path) == preview::Kind::Image {
            self.launch_in_bg(window, cx, move || {
                crate::desktop::open::copy_image(&path)?;
                Ok(None)
            });
        } else {
            self.launch_in_bg(window, cx, move || {
                crate::desktop::open::copy_file(&path)?;
                Ok(None)
            });
        }
    }

    fn handle_paste(
        &mut self,
        item: &ClipboardItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        for entry in &item.entries {
            match entry {
                ClipboardEntry::Image(img) => {
                    self.example_image(img.id, img.bytes.clone(), window, cx);
                    return true;
                }
                ClipboardEntry::ExternalPaths(paths) => {
                    if let Some(path) = paths.0.first() {
                        self.example(path.clone(), window, cx);
                        return true;
                    }
                }
                ClipboardEntry::String(_) => {}
            }
        }
        false
    }

    /// Asks for the model, saves the choice and starts the app over to load it.
    fn choose_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let core = self.core.clone();
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Use".into()),
        });
        // The chooser takes the keyboard, which would close the launcher anyway.
        close(window, cx);
        let app: &mut App = cx;
        app.spawn(async move |cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.first().cloned() else {
                return;
            };
            let saved = cx
                .background_executor()
                .spawn(async move {
                    let old = config::read()?;
                    let new = Settings {
                        model: config::tilde(&path),
                        ..old.clone()
                    };
                    config::check(&old, &new).map_err(|(_, e)| e)?;
                    config::write(&old, &new)?;
                    config::reload();
                    Ok::<(), anyhow::Error>(())
                })
                .await;
            let error = match saved {
                Ok(()) => crate::app::restart().into(),
                Err(e) => e,
            };
            eprintln!("where-gemma: model not changed: {error:#}");
            // The settings window shows the model and says what is wrong with it.
            cx.update(|cx| settings_window::show(core, cx));
        })
        .detach();
    }

    fn body(&self, cx: &App) -> Body {
        let raw = self.value(cx);
        let (_, pending_filter, pending_words) = crate::app::parse_query(&raw);
        let empty = raw.trim().is_empty()
            || (self.palette.is_none()
                && !self.programs()
                && !self.clipboard()
                && !self.recent()
                && !self.windows()
                && !self.plugin_scoped()
                && self.rows() == 0
                && !self.searching()
                && self.trouble.is_none()
                && self.open_error.is_none()
                && pending_filter.is_empty()
                && pending_words.is_empty());
        let like = matches!(
            self.scope,
            Some(Chip::Similar(_) | Chip::SimilarImage { .. })
        );
        let first_run = self.core.control.first_run();
        let results = self.palette.is_some()
            || self.rows() > 0
            || self.trouble.is_some()
            || self.open_error.is_some()
            || (self.slow && self.searching())
            || ((self.expanded || !self.searching()) && (!empty || like))
            // From a first-run panel straight to results, without folding to a bar between.
            || (!empty && (first_run || self.core.model_missing));
        match () {
            _ if results => Body::Results,
            _ if !empty || self.scope.is_some() => Body::None,
            _ => idle_body(&self.core),
        }
    }

    /// Resizes the window in one step, between fixed heights. Animating it a frame at a time
    /// stalled part-open on a real Plasma session (fine in a nested KWin); don't reintroduce
    /// that untested on hardware.
    fn fit_height(&mut self, body: Body, window: &mut Window, cx: &App) {
        let mut to = panel_height(body);
        // The field's popup has the focus, not the field: its right-click menu is open. A press
        // on the field's frame also unfocuses the field, so that alone doesn't say.
        let input = self.input.read(cx);
        if input.has_selection_focus(window, cx) && !input.focus_handle(cx).is_focused(window) {
            to = to.max(MENU_H);
        }
        if self.height != to {
            self.height = to;
            window.resize(outer_size(to, true));
        }
    }

    fn sync_placeholder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let says = match &self.scope {
            Some(Chip::Similar(_) | Chip::SimilarImage { .. }) => {
                "Backspace to go back".to_string()
            }
            Some(Chip::Only(Scope::Code)) => "Describe the code".to_string(),
            Some(Chip::Only(Scope::Images)) => "Describe the image".to_string(),
            Some(Chip::Only(Scope::Audio)) => "Describe the recording".to_string(),
            Some(Chip::Only(Scope::Video)) => "Describe the video".to_string(),
            Some(Chip::Only(Scope::Programs)) => "Type a program's name".to_string(),
            Some(Chip::Only(Scope::Clipboard)) => "Search copied text & images".to_string(),
            Some(Chip::Only(Scope::Recent)) => "Filter recent files".to_string(),
            Some(Chip::Only(Scope::Windows)) => "Type a window's title".to_string(),
            Some(Chip::Plugin { name, .. }) => format!("Search {name}"),
            _ if !self.core.model_missing => {
                "Search files, apps, settings, or type / for commands".to_string()
            }
            _ if self.core.store.chunk_count() > 0 => "Search file names".to_string(),
            _ => "Add the model to start searching".to_string(),
        };
        if self.placeholder != says {
            self.placeholder = says.clone();
            self.input
                .update(cx, |input, cx| input.set_placeholder(says, window, cx));
        }
    }

    fn notice(&self) -> Option<Notice> {
        let control = &self.core.control;
        notice(&control.status(), control.effort(), self.core.model_missing)
    }

    fn record_preview_lru(&mut self, key: Key) {
        self.preview_order.retain(|k| k != &key);
        self.preview_order.push_back(key);
    }

    fn evict_thumbs(&mut self, keep: Option<&Key>, window: &mut Window) {
        let mut remaining = self.preview_order.len();
        while self.thumbs.len() > PREVIEW_KEPT && remaining > 0 {
            remaining -= 1;
            let Some(old) = self.preview_order.pop_front() else {
                break;
            };
            let shown_key = self
                .shown
                .as_ref()
                .is_some_and(|s| s.0.path == old.0 && s.0.loc == old.1);
            let loading = matches!(self.thumbs.get(&old), Some(None));
            if keep == Some(&old) || shown_key || loading {
                self.preview_order.push_back(old);
                continue;
            }
            if let Some(Some(Some(img))) = self.thumbs.remove(&old) {
                let _ = window.drop_image(img);
            }
        }
    }

    /// Returns true if `key` may start background preview/detail work now; while stepping through
    /// rows, waits `PREVIEW_DEBOUNCE` so holding `↓` doesn't queue work for skipped rows.
    fn preview_ready_for(&mut self, key: &Key, cx: &mut Context<Self>) -> bool {
        if !self.stepped || self.preview_ready.as_ref() == Some(key) {
            return true;
        }
        if self.preview_pending.as_ref() != Some(key) {
            let target = key.clone();
            self.preview_pending = Some(target.clone());
            self.preview_timer = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(PREVIEW_DEBOUNCE).await;
                let _ = this.update(cx, |this, cx| {
                    this.preview_ready = Some(target);
                    cx.notify();
                });
            }));
        }
        false
    }

    /// Finds or renders the selected hit's preview image, and reads its details, off the UI
    /// thread. Caps in-flight image decodes and evicts old textures via `window.drop_image`.
    fn request(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(clip) = self.clip_hit(self.selected) {
            let key = clip.image_path.clone().map(|p| (p, String::new()));
            if let Some(key) = key {
                if !self.thumbs.contains_key(&key)
                    && self.preview_jobs < PREVIEW_JOBS
                    && self.preview_ready_for(&key, cx)
                {
                    self.preview_jobs += 1;
                    self.thumbs.insert(key.clone(), None);
                    let path = key.0.clone();
                    let edge = (PICTURE * window.scale_factor()).ceil() as u32;
                    let image = cx
                        .background_executor()
                        .spawn(async move { preview::thumbnail(&path, edge) });
                    let key_done = key.clone();
                    cx.spawn(async move |this, cx| {
                        let image = image.await;
                        let _ = this.update(cx, |this, cx| {
                            this.preview_jobs = this.preview_jobs.saturating_sub(1);
                            this.thumbs.insert(key_done.clone(), Some(image));
                            this.record_preview_lru(key_done);
                            cx.notify();
                        });
                    })
                    .detach();
                } else if matches!(self.thumbs.get(&key), Some(Some(_))) {
                    self.record_preview_lru(key.clone());
                }
                self.evict_thumbs(Some(&key), window);
            }
            return;
        }
        let Some(hit) = self.active_hit(self.selected) else {
            return;
        };
        let key = (hit.path.clone(), hit.loc.clone());
        let ready = self.preview_ready_for(&key, cx);
        // The grid has no preview pane to fill.
        if !self.grid_shown() {
            if !self.thumbs.contains_key(&key) && self.preview_jobs < PREVIEW_JOBS && ready {
                self.preview_jobs += 1;
                self.thumbs.insert(key.clone(), None);
                let (path, loc) = key.clone();
                let edge = (PICTURE * window.scale_factor()).ceil() as u32;
                let image = cx.background_executor().spawn(async move {
                    let file = crate::index::extract::preview_image(&path, &loc)?;
                    preview::thumbnail(&file, edge)
                });
                let key_done = key.clone();
                cx.spawn(async move |this, cx| {
                    let image = image.await;
                    let _ = this.update(cx, |this, cx| {
                        this.preview_jobs = this.preview_jobs.saturating_sub(1);
                        this.thumbs.insert(key_done.clone(), Some(image));
                        this.record_preview_lru(key_done);
                        cx.notify();
                    });
                })
                .detach();
            } else if matches!(self.thumbs.get(&key), Some(Some(_))) {
                self.record_preview_lru(key.clone());
            }
            self.evict_thumbs(Some(&key), window);
        }
        if !self.details.contains_key(&key) && ready {
            self.details.insert(key.clone(), None);
            let (path, loc) = key.clone();
            let details = cx
                .background_executor()
                .spawn(async move { preview::details(&path, &loc) });
            cx.spawn(async move |this, cx| {
                let details = details.await;
                let _ = this.update(cx, |this, cx| {
                    this.details.insert(key, Some(details));
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// Why the file on row `ix` is listed.
    fn source(&self, ix: usize) -> Source {
        let ix = ix.saturating_sub(self.plugin_hits.len() + self.apps.len());
        match &self.scope {
            Some(Chip::Similar(example)) => Source::Like(file_name(example)),
            Some(Chip::SimilarImage { .. }) => Source::Like("clipboard image".into()),
            Some(Chip::Only(Scope::Recent)) => Source::Recent,
            _ if ix < self.names => Source::Name,
            _ if self.by_words => Source::Words,
            _ => Source::Meaning,
        }
    }

    /// Moves the preview to the selected hit once its image is rendered and decoded.
    fn update_preview(&mut self) {
        let Some(hit) = self
            .active_hit(self.selected)
            .filter(|_| !self.grid_shown())
        else {
            self.shown = None;
            return;
        };
        let key = (hit.path.clone(), hit.loc.clone());
        let thumb = self.thumbs.get(&key).cloned().flatten();
        let source = self.source(self.selected);
        let text_only = matches!(
            preview::kind(&hit.path),
            preview::Kind::Code | preview::Kind::Lines | preview::Kind::Doc
        );
        if let Some(image) = thumb {
            self.shown = Some((hit, source, image));
        } else if text_only || self.shown.is_none() {
            self.shown = Some((hit, source, None));
        }
    }
}

/// Maps row index `ix` to its element index inside `list()`, accounting for band headers.
fn list_child_index(
    plugin_ids: &[&str],
    apps: usize,
    clips: usize,
    names: usize,
    hits: usize,
    fallback_ids: &[&str],
    ix: usize,
) -> usize {
    if ix == 0 {
        // Keeps the first header in view.
        return 0;
    }
    let plugins = plugin_ids.len();
    let plugin_end = ix.min(plugins.saturating_sub(1));
    let plugin_headers = if plugins == 0 {
        0
    } else {
        (0..=plugin_end)
            .filter(|&k| k == 0 || plugin_ids[k] != plugin_ids[k - 1])
            .count()
    };
    let tail = plugins + apps + clips + hits;
    let fallback_headers = if fallback_ids.is_empty() || ix < tail {
        0
    } else {
        let end = (ix - tail).min(fallback_ids.len() - 1);
        (0..=end)
            .filter(|&k| k == 0 || fallback_ids[k] != fallback_ids[k - 1])
            .count()
    };
    let headers = [
        apps > 0 && ix >= plugins,
        clips > 0 && ix >= plugins + apps,
        names > 0 && ix >= plugins + apps + clips,
        hits > 0 && ix >= plugins + apps + clips + names,
    ];
    ix + plugin_headers + fallback_headers + headers.into_iter().filter(|h| *h).count()
}

/// Where the selection starts: strong or scoped plugins first, then good app matches, else clips/files.
fn default_row(
    plugin_scoped: bool,
    top_plugin_priority: Option<i32>,
    plugins: usize,
    good_app: bool,
    apps: usize,
    clips: usize,
    hits: usize,
) -> usize {
    if plugins > 0 && (plugin_scoped || top_plugin_priority.is_some_and(|p| p >= 80)) {
        0
    } else if good_app {
        plugins
    } else if clips > 0 || hits > 0 {
        plugins + apps
    } else if apps > 0 {
        plugins
    } else {
        0
    }
}

fn close(window: &mut Window, cx: &mut App) {
    cx.set_global(OpenLauncher(None));
    window.remove_window();
}

#[cfg(test)]
mod tests {
    use super::{default_row, list_child_index};

    #[test]
    fn list_child_index_accounts_for_plugin_apps_and_file_headers() {
        let plugins = ["calc", "uuid", "uuid"];
        let fallback = ["search-google"];
        assert_eq!(list_child_index(&plugins, 2, 0, 1, 2, &fallback, 0), 0);
        assert_eq!(list_child_index(&plugins, 2, 0, 1, 2, &fallback, 1), 3);
        assert_eq!(list_child_index(&plugins, 2, 0, 1, 2, &fallback, 2), 4);
        assert_eq!(list_child_index(&plugins, 2, 0, 1, 2, &fallback, 3), 6);
        assert_eq!(list_child_index(&plugins, 2, 0, 1, 2, &fallback, 5), 9);
        assert_eq!(list_child_index(&plugins, 2, 0, 1, 2, &fallback, 6), 11);
        assert_eq!(list_child_index(&plugins, 2, 0, 1, 2, &fallback, 7), 13);
        assert_eq!(list_child_index(&[], 0, 0, 2, 3, &[], 2), 4);
        assert_eq!(list_child_index(&[], 0, 3, 0, 0, &[], 1), 2);
    }

    #[test]
    fn default_row_prefers_high_priority_plugins_then_apps_then_files() {
        assert_eq!(default_row(false, Some(100), 1, true, 2, 0, 5), 0);
        assert_eq!(default_row(true, Some(10), 1, false, 0, 0, 0), 0);
        assert_eq!(default_row(false, Some(20), 1, true, 2, 0, 5), 1);
        assert_eq!(default_row(false, Some(20), 1, false, 2, 0, 5), 3);
        assert_eq!(default_row(false, None, 0, false, 0, 4, 0), 0);
        assert_eq!(default_row(false, None, 0, false, 2, 0, 0), 0);
        assert_eq!(default_row(false, None, 0, false, 0, 0, 0), 0);
    }
}
