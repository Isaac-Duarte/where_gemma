//! The launcher: a layer-shell panel anchored in the top part of the screen. It opens as a
//! search bar and grows into two bands of results (names first, then meaning) and the evidence
//! for the selected one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::Core;
use crate::config::power::Mode;
use crate::config::{self, Settings};
use crate::desktop::tray;
use crate::index::embed::{self, Unavailable};
use crate::index::store::{Hit, Quick};
use crate::ui::notice::{Click, Notice, Tone, notice};
use crate::ui::preview::{self, Details, Source, file_name, tilde};
use crate::ui::settings_window;
use crate::ui::theme::{self, Palette, RADIUS, RADIUS_ROW, palette};

actions!(
    launcher,
    [SelectNext, SelectPrev, Close, FindSimilar, StepBack]
);
const CONTEXT: &str = "Launcher";
/// The query field, which has its own uses for Tab and Backspace.
const FIELD: &str = "Launcher > Input";
/// How long a search may run before the name matches replace what's listed and
/// "Searching by meaning…" shows. A warm model answers well inside it, so neither flickers.
const GRACE: Duration = Duration::from_millis(100);
/// While the GPU is busy, a shown query is tried again this often (past the embedder's cooldown).
const RETRY: Duration = Duration::from_secs(12);
/// Name matches listed above the meaning matches.
const NAMES: usize = 3;

const PANEL_W: f32 = 880.;
const BAR_H: f32 = 60.;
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
    cx.bind_keys([
        KeyBinding::new("down", SelectNext, Some(CONTEXT)),
        KeyBinding::new("up", SelectPrev, Some(CONTEXT)),
        KeyBinding::new("ctrl-n", SelectNext, Some(CONTEXT)),
        KeyBinding::new("ctrl-p", SelectPrev, Some(CONTEXT)),
        KeyBinding::new("escape", Close, Some(CONTEXT)),
        KeyBinding::new("tab", FindSimilar, Some(FIELD)),
        KeyBinding::new("backspace", StepBack, Some(FIELD)),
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
        app_id: Some(crate::APP_ID.into()),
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
enum Scope {
    Code,
    Similar(PathBuf),
}

/// Where Backspace on an empty field returns to.
struct Step {
    scope: Option<Scope>,
    query: String,
    selected: Option<PathBuf>,
}

/// A search's answer: name matches, and everything else in its own order.
#[derive(Default)]
struct Found {
    names: Vec<Hit>,
    rest: Vec<Hit>,
}

/// The two bands as one list: up to `NAMES` name matches, then the rest without them. Also
/// says how many are names.
fn bands(found: Found) -> (Vec<Hit>, usize) {
    let Found {
        mut names,
        mut rest,
    } = found;
    names.truncate(NAMES);
    rest.retain(|h| names.iter().all(|n| n.path != h.path));
    let n = names.len();
    names.append(&mut rest);
    (names, n)
}

/// What can be listed without the model: the names, then the files with the words.
fn without_model(quick: Quick) -> Found {
    let Quick { mut names, words } = quick;
    let mut rest = names.split_off(names.len().min(NAMES));
    rest.extend(words);
    Found { names, rest }
}

/// Why meaning results are missing.
#[derive(Clone, Debug, PartialEq)]
struct Trouble {
    headline: String,
    /// The raw error, shown on request.
    detail: String,
    /// Resolves by itself: amber, and tried again.
    waiting: bool,
}

impl Trouble {
    fn missing_model() -> Self {
        Self {
            headline: "The model file is missing. Showing name and word matches only.".into(),
            detail: String::new(),
            waiting: false,
        }
    }

    fn search(e: &anyhow::Error) -> Self {
        let detail = format!("{e:#}");
        let busy = e.is::<Unavailable>() && embed::device_error(&detail);
        let headline = match () {
            _ if busy => "Waiting for graphics memory. Showing name and word matches.",
            _ if e.is::<Unavailable>() => {
                "The model could not be loaded. Showing name and word matches only."
            }
            _ => "Search by meaning failed. Showing name and word matches only.",
        };
        Self {
            headline: headline.into(),
            detail,
            waiting: busy,
        }
    }
}

/// A failed search: why, and what to list instead (`None` keeps the current results).
type Failed = (Trouble, Option<Found>);
type Search = Box<dyn FnOnce(&Core) -> Result<Found, Failed> + Send>;

struct Job {
    generation: u64,
    query: String,
    search: Search,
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
    scope: Option<Scope>,
    back: Vec<Step>,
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
    /// Preview image per (path, loc): absent = not asked yet, `None` = rendering.
    thumbs: HashMap<Key, Option<Option<Arc<RenderImage>>>>,
    /// Enter's verb and the file's facts, likewise.
    details: HashMap<Key, Option<Details>>,
    /// What the preview pane shows: the selected hit, or the one before it while the
    /// selected hit's image is still on the way.
    shown: Option<(Hit, Source, Option<Arc<RenderImage>>)>,
    _subs: [Subscription; 2],
    _ticker: Task<()>,
}

/// Where the selection lands in new results: on the picked file if it is still listed.
fn reselect(picked: Option<&Path>, hits: &[Hit]) -> Option<usize> {
    picked.and_then(|p| hits.iter().position(|h| h.path == p))
}

/// The rest of a query typed with the `code:` prefix.
fn code_prefix(typed: &str) -> Option<&str> {
    Some(typed.trim_start().strip_prefix("code:")?.trim_start())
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
            hits: Vec::new(),
            names: 0,
            by_words: false,
            query: String::new(),
            selected: 0,
            picked: false,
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
            thumbs: HashMap::new(),
            details: HashMap::new(),
            shown: None,
            _subs: [typed, blur],
            _ticker,
        }
    }

    /// Everything of the indexing state that the launcher draws. The counts and time left
    /// move every second, so they count only where a panel shows them.
    fn indexing_drawn(&self) -> Drawn {
        let control = &self.core.control;
        let first_run = control.first_run();
        let counts = (first_run || self.hits.is_empty()).then(|| {
            let s = control.status();
            (s.done, s.total, s.eta.map(crate::time_left))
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

    /// The field changed.
    fn typed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_error = None;
        if let Some(rest) = code_prefix(&self.value(cx)).map(str::to_string) {
            (self.scope, self.back) = (Some(Scope::Code), Vec::new());
            self.set_query(rest, window, cx);
        }
        // Typing replaces a search by example with a search by words.
        if matches!(self.scope, Some(Scope::Similar(_))) {
            if self.value(cx).trim().is_empty() {
                return;
            }
            (self.scope, self.back) = (None, Vec::new());
            self.clear(cx);
        }
        self.search(cx);
    }

    /// Searches for what the field and chip say now.
    fn search(&mut self, cx: &mut Context<Self>) {
        if let Some(Scope::Similar(path)) = self.scope.clone() {
            return self.search_like(path, cx);
        }
        let query = self.value(cx).trim().to_string();
        if query.is_empty() {
            return self.clear(cx);
        }
        let full = match self.scope {
            Some(Scope::Code) => format!("code:{query}"),
            _ => query.clone(),
        };
        let q = full.clone();
        let search = Box::new(move |core: &Core| {
            if core.model_missing {
                let quick = core.quick(&q).unwrap_or_default();
                return Err((Trouble::missing_model(), Some(without_model(quick))));
            }
            // Side by side: reading every file name mustn't delay the model's answer.
            let (quick, found) = std::thread::scope(|s| {
                let found = s.spawn(|| core.search(&q));
                (core.quick(&q).unwrap_or_default(), found.join())
            });
            match found.unwrap_or_else(|_| Err(anyhow::anyhow!("the search stopped"))) {
                Ok(rest) => Ok(Found {
                    names: quick.names,
                    rest,
                }),
                Err(e) => Err((Trouble::search(&e), Some(without_model(quick)))),
            }
        });
        self.run(cx, query, Some(full), search);
    }

    /// Shows files like `path`, as a step that Backspace undoes if there was something to
    /// return to.
    fn example(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.value(cx);
        if self.scope.is_some() || !query.trim().is_empty() {
            self.back.push(Step {
                scope: self.scope.take(),
                query,
                selected: self.hits.get(self.selected).map(|h| h.path.clone()),
            });
        }
        self.set_query(String::new(), window, cx);
        self.open_error = None;
        self.scope = Some(Scope::Similar(path.clone()));
        self.clear(cx);
        self.search_like(path, cx);
    }

    fn search_like(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.picked = false;
        let search = Box::new(move |core: &Core| {
            let found = match core.model_missing {
                true => Err(anyhow::anyhow!(
                    "Finding similar files needs the model file."
                )),
                false => core.search_like(&path),
            };
            match found {
                Ok(rest) => Ok(Found {
                    names: Vec::new(),
                    rest,
                }),
                Err(e) => {
                    let mut trouble = Trouble::search(&e);
                    // Nothing else to show, so the error is the headline.
                    trouble.headline = format!("{e:#}");
                    trouble.detail.clear();
                    Err((trouble, Some(Found::default())))
                }
            }
        });
        self.run(cx, String::new(), None, search);
    }

    fn step_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.back.pop() {
            Some(step) => {
                self.scope = step.scope;
                self.set_query(step.query, window, cx);
                self.clear(cx);
                self.wanted = step.selected;
            }
            // Nothing to return to: the chip goes, the words stay.
            None => {
                if matches!(self.scope.take(), Some(Scope::Similar(_))) {
                    self.clear(cx);
                }
            }
        }
        self.search(cx);
        cx.notify();
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        (self.answered, self.listed) = (self.generation, self.generation);
        self.next = None;
        self.hits.clear();
        self.names = 0;
        self.query.clear();
        self.trouble = None;
        self.picked = false;
        self.wanted = None;
        self.slow = false;
        cx.notify();
    }

    fn searching(&self) -> bool {
        self.answered < self.generation
    }

    /// Queues the model's search, and lists the name matches (`typed` names them) if it takes a
    /// while.
    fn run(
        &mut self,
        cx: &mut Context<Self>,
        query: String,
        typed: Option<String>,
        search: Search,
    ) {
        self.generation += 1;
        let generation = self.generation;
        self.next = Some(Job {
            generation,
            query: query.clone(),
            search,
        });
        let core = self.core.clone();
        cx.spawn(async move |this, cx| {
            // With nothing to replace, or a model known to be slow, match names at once. Else
            // give the model `GRACE` first: when warm it answers, and this costs nothing.
            let Ok(at_once) = this.update(cx, |this, _| this.hits.is_empty() || this.slow) else {
                return;
            };
            if !at_once {
                cx.background_executor().timer(GRACE).await;
            }
            if this
                .update(cx, |this, _| this.answered >= generation)
                .unwrap_or(true)
            {
                return;
            }
            let names = match typed {
                Some(typed) => {
                    cx.background_executor()
                        .spawn(async move { core.quick(&typed).unwrap_or_default().names })
                        .await
                }
                None => Vec::new(),
            };
            let _ = this.update(cx, |this, cx| {
                // Only if newer than what's listed and the model hasn't got there first.
                let new = generation > this.listed && generation > this.answered;
                if new && !(names.is_empty() && this.hits.is_empty()) {
                    let rest = Vec::new();
                    this.apply(generation, Found { names, rest }, query);
                    this.by_words = false;
                    cx.notify();
                }
            });
            if at_once {
                cx.background_executor().timer(GRACE).await;
            }
            let _ = this.update(cx, |this, cx| {
                if generation > this.answered {
                    this.slow = true;
                    cx.notify();
                }
            });
        })
        .detach();
        self.pump(cx);
        cx.notify();
    }

    /// Starts the waiting model search, if none is running.
    fn pump(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(job) = self.next.take() else {
            return;
        };
        self.busy = true;
        let core = self.core.clone();
        cx.spawn(async move |this, cx| {
            let search = job.search;
            let res = cx
                .background_executor()
                .spawn(async move { search(&core) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                // Results for an older query still beat a still older list.
                if job.generation >= this.listed {
                    this.answered = job.generation;
                    this.slow &= this.searching();
                    match res {
                        Ok(found) => {
                            this.apply(job.generation, found, job.query);
                            this.by_words = false;
                            this.trouble = None;
                        }
                        Err((trouble, instead)) => {
                            if let Some(found) = instead {
                                this.apply(job.generation, found, job.query);
                                this.by_words = true;
                            }
                            if trouble.waiting {
                                this.retry_later(job.generation, cx);
                            }
                            this.trouble = Some(trouble);
                        }
                    }
                    if !this.searching() {
                        this.wanted = None;
                    }
                    cx.notify();
                }
                this.pump(cx);
            });
        })
        .detach();
    }

    /// Searches again in a while, if the same query is still waiting for the GPU.
    fn retry_later(&self, generation: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RETRY).await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation && this.trouble.as_ref().is_some_and(|t| t.waiting)
                {
                    this.search(cx);
                }
            });
        })
        .detach();
    }

    fn apply(&mut self, generation: u64, mut found: Found, query: String) {
        // Names already on screen for this search don't move.
        if self.listed == generation {
            found.names = self.hits[..self.names].to_vec();
        }
        let (hits, names) = bands(found);
        let was = self.hits.get(self.selected).map(|h| h.path.clone());
        let keep = self
            .wanted
            .as_deref()
            .or(was.as_deref().filter(|_| self.picked));
        let found = reselect(keep, &hits);
        let ix = found.unwrap_or(0);
        let moved = ix != self.selected || was.as_ref() != hits.get(ix).map(|h| &h.path);
        self.picked = found.is_some();
        self.selected = ix;
        self.hits = hits;
        self.names = names;
        self.query = query;
        self.listed = generation;
        // Scroll only when the selection moves, so a wheel-scrolled list stays put.
        if moved {
            self.reveal_selected();
        }
    }

    /// The list's child that is row `ix`: the band headers sit between rows.
    fn child_of(&self, ix: usize) -> usize {
        match ix {
            // Keeps the first header in view.
            0 => 0,
            _ => ix + usize::from(self.names > 0) + usize::from(ix >= self.names),
        }
    }

    fn reveal_selected(&self) {
        self.scroll.scroll_to_item(self.child_of(self.selected));
    }

    fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.open_error = None;
        if ix < self.hits.len() {
            self.selected = ix;
            self.picked = true;
            self.wanted = None;
            self.reveal_selected();
        }
        cx.notify();
    }

    /// Opens off the UI thread: finding the default app and D-Bus calls can stall.
    fn open_selected(&mut self, reveal: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hit) = self.hits.get(self.selected) else {
            return;
        };
        if std::mem::replace(&mut self.opening, true) {
            return;
        }
        let (path, loc) = (hit.path.clone(), hit.loc.clone());
        let task = cx.background_executor().spawn(async move {
            if reveal {
                crate::desktop::open::reveal(&path)
            } else {
                crate::desktop::open::open(&path, &loc)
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
                Ok(()) => crate::restart().into(),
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
        let like = matches!(self.scope, Some(Scope::Similar(_)));
        let first_run = self.core.control.first_run();
        let results = !self.hits.is_empty()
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
    fn fit_height(&mut self, body: Body, window: &mut Window) {
        let to = panel_height(body);
        if self.height != to {
            self.height = to;
            window.resize(outer_size(to, true));
        }
    }

    fn sync_placeholder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let says = match self.scope {
            Some(Scope::Similar(_)) => "Backspace to go back",
            Some(Scope::Code) => "Describe the code",
            None if !self.core.model_missing => "Describe what you are looking for",
            None if self.core.store.chunk_count() > 0 => "Search file names",
            None => "Add the model to start searching",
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
        let Some(hit) = self.hits.get(self.selected) else {
            return;
        };
        let key = (hit.path.clone(), hit.loc.clone());
        if !self.thumbs.contains_key(&key) {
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

    fn source(&self, ix: usize) -> Source {
        match &self.scope {
            Some(Scope::Similar(example)) => Source::Like(file_name(example)),
            _ if ix < self.names => Source::Name,
            _ if self.by_words => Source::Words,
            _ => Source::Meaning,
        }
    }

    /// Moves the preview to the selected hit once its image is rendered and decoded.
    fn update_preview(&mut self) {
        let Some(hit) = self.hits.get(self.selected) else {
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

fn close(window: &mut Window, cx: &mut App) {
    cx.set_global(OpenLauncher(None));
    window.remove_window();
}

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
                crate::thousands(unread)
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
            _ => s.eta.map_or_else(|| "estimating…".into(), crate::time_left),
        };
        let progress = match s.total {
            0 => then,
            total => format!(
                "{} of {} · {then}",
                crate::thousands(s.done),
                crate::thousands(total)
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
                    .child(tilde(&crate::model_path())),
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
        self.fit_height(body, window);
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

#[cfg(test)]
mod tests {
    // Not `super::*`: the gpui glob would shadow `#[test]`.
    use super::{Found, Quick, bands, code_prefix, reselect, without_model};
    use crate::index::store::Hit;
    use std::path::Path;

    fn hit(path: &str) -> Hit {
        Hit {
            path: path.into(),
            loc: String::new(),
            text: String::new(),
            score: 0.,
            mtime: 0,
            similar: Vec::new(),
        }
    }

    fn hits(paths: &[&str]) -> Vec<Hit> {
        paths.iter().map(|p| hit(p)).collect()
    }

    fn paths(hits: &[Hit]) -> Vec<&str> {
        hits.iter().map(|h| h.path.to_str().unwrap()).collect()
    }

    #[test]
    fn the_picked_file_stays_selected() {
        let hits = hits(&["/a", "/b"]);
        assert_eq!(reselect(Some(Path::new("/b")), &hits), Some(1));
        assert_eq!(reselect(Some(Path::new("/gone")), &hits), None);
        assert_eq!(reselect(None, &hits), None);
    }

    #[test]
    fn names_lead_and_are_not_repeated() {
        let (all, names) = bands(Found {
            names: hits(&["/n1", "/n2"]),
            rest: hits(&["/m1", "/n2", "/m2"]),
        });
        assert_eq!((paths(&all), names), (vec!["/n1", "/n2", "/m1", "/m2"], 2));
        // At most three names; a fourth stays wherever meaning ranked it.
        let (all, names) = bands(Found {
            names: hits(&["/1", "/2", "/3", "/4"]),
            rest: hits(&["/m", "/4"]),
        });
        assert_eq!(
            (paths(&all), names),
            (vec!["/1", "/2", "/3", "/m", "/4"], 3)
        );
        // Without the model, the names past three lead the word matches.
        let (all, names) = bands(without_model(Quick {
            names: hits(&["/1", "/2", "/3", "/4"]),
            words: hits(&["/w"]),
        }));
        assert_eq!(
            (paths(&all), names),
            (vec!["/1", "/2", "/3", "/4", "/w"], 3)
        );
        assert_eq!(bands(Found::default()).1, 0);
    }

    #[test]
    fn the_code_prefix_becomes_a_chip() {
        assert_eq!(code_prefix("code:"), Some(""));
        assert_eq!(code_prefix(" code: retry loop"), Some("retry loop"));
        assert_eq!(code_prefix("code"), None);
        assert_eq!(code_prefix("the code: of law"), None);
    }
}
