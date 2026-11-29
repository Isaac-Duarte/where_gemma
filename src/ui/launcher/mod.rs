//! The launcher: a layer-shell panel anchored in the top part of the screen. It opens as a
//! search bar and grows into bands of results (apps, file names, then meaning) and the evidence
//! for the selected one, or into a grid of thumbnails for images and videos.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
use gpui_kit::*;

use crate::app::Core;
use crate::config::{self, Settings};
use crate::desktop::apps::{self, App as Program};
use crate::index::store::{Hit, Scope};
use crate::ui::notice::{Notice, notice};
use crate::ui::preview::{self, Details, Source, file_name};
use crate::ui::settings_window;
use crate::ui::theme;

mod catalog;
mod draw;
mod grid;
mod search;

use catalog::Catalog;
use grid::Grid;
use search::{Job, Trouble};

actions!(
    launcher,
    [
        SelectNext,
        SelectPrev,
        TileLeft,
        TileRight,
        Close,
        FindSimilar,
        StepBack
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

pub fn init(cx: &mut App) {
    // So the first launcher already has them.
    catalog::rescan(cx);
    cx.bind_keys([
        KeyBinding::new("down", SelectNext, Some(CONTEXT)),
        KeyBinding::new("up", SelectPrev, Some(CONTEXT)),
        KeyBinding::new("ctrl-n", SelectNext, Some(CONTEXT)),
        KeyBinding::new("ctrl-p", SelectPrev, Some(CONTEXT)),
        KeyBinding::new("escape", Close, Some(CONTEXT)),
        KeyBinding::new("tab", FindSimilar, Some(FIELD)),
        KeyBinding::new("backspace", StepBack, Some(FIELD)),
        KeyBinding::new("left", TileLeft, Some(FIELD)),
        KeyBinding::new("right", TileRight, Some(FIELD)),
    ]);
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
            (l.scope, l.back) = (None, Vec::new());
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
        window_background: WindowBackgroundAppearance::Transparent,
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
            262. + 30. * rows as f32
        }
    }
}

/// What the chip in the field narrows the search to.
#[derive(Clone, Debug, PartialEq)]
enum Chip {
    Only(Scope),
    Similar(PathBuf),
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
    placeholder: &'static str,
    scope: Option<Chip>,
    back: Vec<Step>,
    /// The apps that match, listed above the files. Rows count these first, then `hits`.
    apps: Vec<Arc<Program>>,
    /// The first app is a good enough match to be what Enter means.
    good_app: bool,
    /// The name matches, then the rest.
    hits: Vec<Hit>,
    names: usize,
    /// The rest are word matches, the model having failed.
    by_words: bool,
    /// The query the current `hits` answer, for highlighting.
    query: String,
    selected: usize,
    /// The user moved the selection, so it follows that file through new results.
    picked: bool,
    /// They moved it since last typing, so in the grid ← moves it back, not the caret.
    stepped: bool,
    /// The file to select once it is listed, after a step back.
    wanted: Option<PathBuf>,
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
    /// Enter's verb and the file's facts, likewise.
    details: HashMap<Key, Option<Details>>,
    /// What the preview pane shows: the selected hit, or the one before it while the
    /// selected hit's image is still on the way.
    shown: Option<(Hit, Source, Option<Arc<RenderImage>>)>,
    _subs: [Subscription; 3],
    _ticker: Task<()>,
}

impl Launcher {
    fn new(core: Arc<Core>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx));
        input.update(cx, |input, cx| input.focus(window, cx));
        // Not while the indexer waits out a busy GPU; a search still tries.
        if !core.model_missing && !core.control.status().waiting {
            core.embedder.prewarm();
        }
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
            placeholder: "",
            scope: None,
            back: Vec::new(),
            apps: Vec::new(),
            good_app: false,
            hits: Vec::new(),
            names: 0,
            by_words: false,
            query: String::new(),
            selected: 0,
            picked: false,
            stepped: false,
            wanted: None,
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
            details: HashMap::new(),
            shown: None,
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

    /// The rows that can be selected: the apps, then the files.
    fn rows(&self) -> usize {
        self.apps.len() + self.hits.len()
    }

    /// The file on row `ix`; `None` for an app's.
    fn hit(&self, ix: usize) -> Option<&Hit> {
        self.hits.get(ix.checked_sub(self.apps.len())?)
    }

    /// What tells a row apart: the file, or the app's desktop entry.
    fn path_at(&self, ix: usize) -> Option<&Path> {
        match self.apps.get(ix) {
            Some(app) => Some(&app.file),
            None => self.hit(ix).map(|h| h.path.as_path()),
        }
    }

    /// The list's child that is row `ix`: the band headers sit between rows.
    fn child_of(&self, ix: usize) -> usize {
        if ix == 0 {
            // Keeps the first header in view.
            return 0;
        }
        let (apps, names) = (self.apps.len(), self.names);
        let headers = [
            apps > 0,
            names > 0 && ix >= apps,
            !self.hits.is_empty() && ix >= apps + names,
        ];
        ix + headers.into_iter().filter(|h| *h).count()
    }

    /// The programs scope lists every app and no files.
    fn programs(&self) -> bool {
        self.scope == Some(Chip::Only(Scope::Programs))
    }

    /// Lists the apps for what the field and chip say now; a file scope has none.
    fn list_apps(&mut self, cx: &mut Context<Self>) {
        let all = self.programs();
        let (apps, good) = match cx.try_global::<Catalog>() {
            Some(catalog) if all || self.scope.is_none() => {
                apps::find(&catalog.apps, &self.value(cx), all)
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
        let ix =
            found.unwrap_or_else(|| default_row(self.good_app, self.apps.len(), self.hits.len()));
        let moved = ix != self.selected || was.as_deref() != self.path_at(ix);
        self.picked = found.is_some();
        self.selected = ix;
        // Scroll only when the selection moves, so a wheel-scrolled list stays put.
        if moved {
            self.reveal_selected();
        }
    }

    fn grid_shown(&self) -> bool {
        matches!(self.scope, Some(Chip::Only(only)) if only.is_grid())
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

    /// ↑ and ↓: the next row of the list, or of the grid.
    fn vertical(&mut self, down: bool, cx: &mut Context<Self>) {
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

    /// Opens off the UI thread: finding the default app and D-Bus calls can stall.
    fn open_selected(&mut self, reveal: bool, window: &mut Window, cx: &mut Context<Self>) {
        let app = self.apps.get(self.selected).cloned();
        let file = self
            .hit(self.selected)
            .map(|hit| (hit.path.clone(), hit.loc.clone()));
        // An app has no folder to show.
        if (app.is_some() && reveal) || (app.is_none() && file.is_none()) {
            return;
        }
        if std::mem::replace(&mut self.opening, true) {
            return;
        }
        let task = cx.background_executor().spawn(async move {
            match (app, file) {
                (Some(app), _) => apps::launch(&app),
                (None, Some((path, _))) if reveal => crate::desktop::open::reveal(&path),
                (None, Some((path, loc))) => crate::desktop::open::open(&path, &loc),
                (None, None) => Ok(()),
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.opening = false;
                match res {
                    Ok(()) => close(window, cx),
                    Err(e) => {
                        this.open_error = Some(format!("{e:#}."));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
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
            let Some(path) = paths.first() else {
                return;
            };
            let saved = (|| -> anyhow::Result<()> {
                let old = config::read()?;
                let new = Settings {
                    model: config::tilde(path),
                    ..old.clone()
                };
                config::check(&old, &new).map_err(|(_, e)| e)?;
                config::write(&old, &new)
            })();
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

    fn input_empty(&self, cx: &App) -> bool {
        self.input.read(cx).value().trim().is_empty()
    }

    fn body(&self, cx: &App) -> Body {
        let empty = self.input_empty(cx);
        let like = matches!(self.scope, Some(Chip::Similar(_)));
        let first_run = self.core.control.first_run();
        let results = self.rows() > 0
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
        let says = match self.scope {
            Some(Chip::Similar(_)) => "Backspace to go back",
            Some(Chip::Only(Scope::Code)) => "Describe the code",
            Some(Chip::Only(Scope::Images)) => "Describe the image",
            Some(Chip::Only(Scope::Audio)) => "Describe the recording",
            Some(Chip::Only(Scope::Video)) => "Describe the video",
            Some(Chip::Only(Scope::Programs)) => "Type a program's name",
            _ if !self.core.model_missing => "Describe what you are looking for",
            _ if self.core.store.chunk_count() > 0 => "Search file names",
            _ => "Add the model to start searching",
        };
        if self.placeholder != says {
            self.placeholder = says;
            self.input
                .update(cx, |input, cx| input.set_placeholder(says, window, cx));
        }
    }

    fn notice(&self) -> Option<Notice> {
        let control = &self.core.control;
        notice(&control.status(), control.effort(), self.core.model_missing)
    }

    /// Finds or renders the selected hit's preview image, and reads its details, off the UI
    /// thread.
    fn request(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(hit) = self.hit(self.selected) else {
            return;
        };
        let key = (hit.path.clone(), hit.loc.clone());
        // The grid has no preview pane to fill.
        if !self.grid_shown() && !self.thumbs.contains_key(&key) {
            self.thumbs.insert(key.clone(), None);
            let (path, loc) = key.clone();
            let edge = (PICTURE * window.scale_factor()).ceil() as u32;
            let image = cx.background_executor().spawn(async move {
                let file = crate::index::extract::preview_image(&path, &loc)?;
                preview::thumbnail(&file, edge)
            });
            let key = key.clone();
            cx.spawn(async move |this, cx| {
                let image = image.await;
                let _ = this.update(cx, |this, cx| {
                    this.thumbs.insert(key, Some(image));
                    cx.notify();
                });
            })
            .detach();
        }
        if !self.details.contains_key(&key) {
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
        let ix = ix.saturating_sub(self.apps.len());
        match &self.scope {
            Some(Chip::Similar(example)) => Source::Like(file_name(example)),
            _ if ix < self.names => Source::Name,
            _ if self.by_words => Source::Words,
            _ => Source::Meaning,
        }
    }

    /// Moves the preview to the selected hit once its image is rendered and decoded.
    fn update_preview(&mut self) {
        let Some(hit) = self.hit(self.selected).filter(|_| !self.grid_shown()) else {
            self.shown = None;
            return;
        };
        let key = (hit.path.clone(), hit.loc.clone());
        let thumb = self.thumbs.get(&key).cloned().flatten();
        let source = self.source(self.selected);
        if let Some(image) = thumb {
            self.shown = Some((hit.clone(), source, image));
        } else if self.shown.is_none() {
            self.shown = Some((hit.clone(), source, None));
        }
    }
}

/// Where the selection starts: on an app only if it is a good match, or there is nothing else.
fn default_row(good_app: bool, apps: usize, hits: usize) -> usize {
    match good_app || hits == 0 {
        true => 0,
        false => apps,
    }
}

fn close(window: &mut Window, cx: &mut App) {
    cx.set_global(OpenLauncher(None));
    window.remove_window();
}
