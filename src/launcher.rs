//! The launcher: a layer-shell panel anchored in the top part of the screen. It
//! opens as a search bar and grows into results and a preview when there are any.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui_kit::component::input::{CursorBlink, Input, InputEvent, InputState};
use gpui_kit::component::progress::ProgressCircle;
use gpui_kit::component::{Icon, IconName, h_flex, v_flex};
use gpui_kit::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::Core;
use crate::store::Hit;

actions!(launcher, [SelectNext, SelectPrev, Close]);
const CONTEXT: &str = "Launcher";
/// How long a search may run before the instant matches replace what's listed and the
/// progress line moves. A warm model answers well inside it, so neither flickers.
const GRACE: Duration = Duration::from_millis(100);

const PANEL_W: f32 = 760.;
const BAR_H: f32 = 64.;
const FULL_H: f32 = 500.;
/// gpui-kit's client frame margin for its shadow (`window_border::SHADOW_SIZE`); layer
/// surfaces get the frame too, since they have no server-side decorations.
const PAD: f32 = 20.;
pub const RADIUS: f32 = 14.;
const EXCERPT_LEN: usize = 700;
const CONTEXT_BEFORE: usize = 60;
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Makes the kit's client frame and root surface the launcher's rounded glass panel.
pub fn style_theme(cx: &mut App) {
    let theme = gpui_kit::component::Theme::global_mut(cx);
    theme.window_radius = px(RADIUS);
    theme.tokens.background = glass().into();
    // An idle launcher draws nothing: the caret stops blinking, too.
    theme.cursor_blink = CursorBlink::default().with_idle_timeout(Duration::from_secs(5));
    gpui_kit::component::Theme::sync_base(cx);
}

pub fn glass() -> Hsla {
    hsla(225. / 360., 0.18, 0.08, 0.94)
}
pub fn hairline() -> Hsla {
    hsla(0., 0., 1., 0.08)
}
pub fn muted() -> Hsla {
    hsla(0., 0., 1., 0.52)
}
pub fn text() -> Hsla {
    hsla(0., 0., 1., 0.92)
}
pub fn accent(alpha: f32) -> Hsla {
    hsla(212. / 360., 0.92, 0.62, alpha)
}

/// Repaints the view when the indexing status changes, until the task is dropped.
pub fn watch_status<V: 'static>(core: Arc<Core>, cx: &mut Context<V>) -> Task<()> {
    cx.spawn(async move |this, cx| {
        let mut last = Default::default();
        loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let changed = this.update(cx, |_, cx| {
                let line = (core.status_line(), core.schedule_note());
                if line != last {
                    last = line;
                    cx.notify();
                }
            });
            if changed.is_err() {
                break;
            }
        }
    })
}

/// A status line, with a ring while a pass of any size runs.
pub fn status_row(line: String, progress: Option<u8>) -> Div {
    h_flex()
        .gap_2()
        .items_center()
        .when_some(progress, |row, percent| {
            // A new id per value: the ring jumps to it. Under one id it would animate there
            // frame by frame.
            row.child(
                ProgressCircle::new(("indexing", u64::from(percent)))
                    .value(f32::from(percent))
                    .color(accent(0.9))
                    .accessibility_label("Indexing progress")
                    .size(px(14.)),
            )
        })
        .child(div().min_w_0().child(line))
}

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("down", SelectNext, Some(CONTEXT)),
        KeyBinding::new("up", SelectPrev, Some(CONTEXT)),
        KeyBinding::new("ctrl-n", SelectNext, Some(CONTEXT)),
        KeyBinding::new("ctrl-p", SelectPrev, Some(CONTEXT)),
        KeyBinding::new("escape", Close, Some(CONTEXT)),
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
    let _ = handle.update(cx, |_, _, cx| {
        launcher.update(cx, |l, cx| l.search_like(&path, cx))
    });
}

/// Opens the launcher (if needed) with `query` typed in.
pub fn find(core: Arc<Core>, query: String, cx: &mut App) {
    let Some((handle, launcher)) = current(cx).or_else(|| open(core, cx)) else {
        return;
    };
    let _ = handle.update(cx, |_, window, cx| {
        launcher.update(cx, |l, cx| {
            l.input.update(cx, |i, cx| i.set_value(query, window, cx));
            l.search_text(cx);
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
    let options = |kind: WindowKind, layer: bool, cx: &App| WindowOptions {
        kind,
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            outer_size(BAR_H, !layer),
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

pub struct Launcher {
    core: Arc<Core>,
    input: Entity<InputState>,
    hits: Vec<Hit>,
    /// The query the current `hits` answer, for highlighting.
    query: String,
    selected: usize,
    /// The user moved the selection, so it follows that file through new results.
    picked: bool,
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
    /// A result is being opened; a second Enter waits.
    opening: bool,
    /// Whether the panel is full height.
    expanded: bool,
    /// The panel height last requested, so the window is only resized on change.
    height: f32,
    /// "Similar to X" while searching by example, or the last error.
    note: Option<String>,
    scroll: ScrollHandle,
    /// Preview image per (path, loc): absent = not asked yet, `None` = rendering.
    thumbs: HashMap<(PathBuf, String), Option<Option<PathBuf>>>,
    /// What the preview pane shows: the selected hit, or the one before it while the
    /// selected hit's image is still on the way.
    shown: Option<(Hit, Option<PathBuf>)>,
    _subs: [Subscription; 2],
    _ticker: Task<()>,
}

/// A failed search: why, and what to list instead (`None` keeps the current results).
type Failed = (String, Option<Vec<Hit>>);
type Search = Box<dyn FnOnce(&Core) -> Result<Vec<Hit>, Failed> + Send>;

struct Job {
    generation: u64,
    query: String,
    note: Option<String>,
    search: Search,
}

/// Where the selection lands in new results: on the picked file if it is still listed.
fn reselect(picked: Option<&Path>, hits: &[Hit]) -> Option<usize> {
    picked.and_then(|p| hits.iter().position(|h| h.path == p))
}

impl Launcher {
    fn new(core: Arc<Core>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search your files…   code: searches code")
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        // Not while the indexer waits out a busy GPU; a search still tries.
        if !core.control.status().waiting {
            core.embedder.prewarm();
        }
        let _sub = cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            InputEvent::Change => this.search_text(cx),
            InputEvent::PressEnter { secondary, .. } => this.open_selected(*secondary, window, cx),
            _ => {}
        });
        let blur = cx.observe_window_activation(window, |_, window, cx| {
            if !window.is_window_active() {
                close(window, cx);
            }
        });
        let _ticker = watch_status(core.clone(), cx);
        Self {
            core,
            input,
            hits: Vec::new(),
            query: String::new(),
            selected: 0,
            picked: false,
            generation: 0,
            answered: 0,
            listed: 0,
            busy: false,
            next: None,
            slow: false,
            opening: false,
            expanded: false,
            height: BAR_H,
            note: None,
            scroll: ScrollHandle::new(),
            thumbs: HashMap::new(),
            shown: None,
            _subs: [_sub, blur],
            _ticker,
        }
    }

    fn search_text(&mut self, cx: &mut Context<Self>) {
        let query = self.input.read(cx).value().trim().to_string();
        if crate::parse_query(&query).1.is_empty() {
            return self.clear(cx);
        }
        let q = query.clone();
        let search = Box::new(move |core: &Core| {
            core.search(&q)
                .map_err(|e| (format!("{e:#}"), core.quick(&q).ok()))
        });
        self.run(cx, query, None, search);
    }

    fn search_like(&mut self, path: &Path, cx: &mut Context<Self>) {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let path = path.to_path_buf();
        self.picked = false;
        let search = Box::new(move |core: &Core| {
            core.search_like(&path)
                .map_err(|e| (format!("{e:#}"), None))
        });
        self.run(
            cx,
            String::new(),
            Some(format!("Similar to {name}")),
            search,
        );
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        (self.answered, self.listed) = (self.generation, self.generation);
        self.next = None;
        self.hits.clear();
        self.query.clear();
        self.note = None;
        self.picked = false;
        self.slow = false;
        cx.notify();
    }

    fn searching(&self) -> bool {
        self.answered < self.generation
    }

    /// Lists instant matches for a typed query, and queues the model's search.
    fn run(&mut self, cx: &mut Context<Self>, query: String, note: Option<String>, search: Search) {
        self.generation += 1;
        let generation = self.generation;
        self.next = Some(Job {
            generation,
            query: query.clone(),
            note,
            search,
        });
        let core = self.core.clone();
        cx.spawn(async move |this, cx| {
            // With nothing to replace, or a model known to be slow, match at once. Else give
            // the model `GRACE` first: when warm it answers, and this costs nothing.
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
            let q = query.clone();
            let quick = cx
                .background_executor()
                .spawn(async move { core.quick(&q).unwrap_or_default() })
                .await;
            let _ = this.update(cx, |this, cx| {
                // Only if newer than what's listed and the model hasn't got there first.
                if generation > this.listed && generation > this.answered && !quick.is_empty() {
                    this.apply(generation, quick, query);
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
                        Ok(hits) => {
                            this.apply(job.generation, hits, job.query);
                            this.note = job.note;
                        }
                        Err((why, instead)) => {
                            if let Some(hits) = instead {
                                this.apply(job.generation, hits, job.query);
                            }
                            this.note = Some(why);
                        }
                    }
                    cx.notify();
                }
                this.pump(cx);
            });
        })
        .detach();
    }

    fn apply(&mut self, generation: u64, hits: Vec<Hit>, query: String) {
        let was = self.hits.get(self.selected).map(|h| h.path.clone());
        let found = reselect(was.as_deref().filter(|_| self.picked), &hits);
        let ix = found.unwrap_or(0);
        // Scroll only when the selection moves, so a wheel-scrolled list stays put.
        if ix != self.selected || was.as_ref() != hits.get(ix).map(|h| &h.path) {
            self.scroll.scroll_to_item(ix);
        }
        self.picked = found.is_some();
        self.selected = ix;
        self.hits = hits;
        self.query = query;
        self.listed = generation;
    }

    fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.hits.len() {
            self.selected = ix;
            self.picked = true;
            self.scroll.scroll_to_item(ix);
            cx.notify();
        }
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
                crate::open::reveal(&path)
            } else {
                crate::open::open(&path, &loc)
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.opening = false;
                match res {
                    Ok(()) => close(window, cx),
                    Err(e) => {
                        this.note = Some(format!("{e:#}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Results, a note, or a finished search with nothing found all need the full panel,
    /// which then stays while the user keeps typing.
    fn wants_expanded(&self, cx: &App) -> bool {
        !self.hits.is_empty()
            || self.note.is_some()
            || ((self.expanded || !self.searching())
                && !self.input.read(cx).value().trim().is_empty())
    }

    /// Resizes the window in one step. Animating it a frame at a time stalled part-open on a
    /// real Plasma session (fine in a nested KWin); don't reintroduce that untested on hardware.
    fn fit_height(&mut self, window: &mut Window) {
        let to = if self.expanded { FULL_H } else { BAR_H };
        if self.height != to {
            self.height = to;
            window.resize(outer_size(to, true));
        }
    }

    /// The note, or the indexing status.
    fn status(&self) -> Div {
        let progress = self.core.control.status().progress();
        status_row(
            self.note.clone().unwrap_or_else(|| self.core.status_line()),
            progress.filter(|_| self.note.is_none()),
        )
    }
}

fn close(window: &mut Window, cx: &mut App) {
    cx.set_global(OpenLauncher(None));
    window.remove_window();
}

impl Render for Launcher {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let expanded = self.wants_expanded(cx);
        self.expanded = expanded;
        self.fit_height(window);
        self.request_thumb(cx);
        self.update_preview(window, cx);

        // The frame's 1px borders and the progress line come out of the bar's height, so the
        // line stays inside the collapsed panel.
        let bar = h_flex()
            .h(px(BAR_H - 3.))
            .flex_none()
            .px_5()
            .gap_3()
            .items_center()
            .child(Icon::new(IconName::Search).size_5().text_color(muted()))
            .child(
                div()
                    .flex_1()
                    .child(Input::new(&self.input).appearance(false).text_size(px(19.))),
            )
            .when(!expanded, |bar| {
                bar.child(div().text_xs().text_color(muted()).child(self.status()))
            });
        // Moves while a slow search runs, so the first (model-loading) query isn't silent.
        let progress =
            div()
                .relative()
                .h(px(1.))
                .w_full()
                .flex_none()
                .overflow_hidden()
                .when(expanded, |line| line.bg(hairline()))
                .when(self.slow && self.searching(), |line| {
                    const W: f32 = 0.3;
                    let sweep = Animation::new(Duration::from_millis(1100))
                        .repeat()
                        .with_easing(ease_in_out)
                        .with_max_fps(60.);
                    let segment = div()
                        .absolute()
                        .top_0()
                        .h_full()
                        .w(relative(W))
                        .bg(accent(0.9));
                    line.child(segment.with_animation("progress", sweep, |s, t| {
                        s.left(relative(t * (1. + W) - W))
                    }))
                });

        v_flex()
            .key_context(CONTEXT)
            .on_action(
                cx.listener(|this, _: &SelectNext, _, cx| this.select(this.selected + 1, cx)),
            )
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| {
                this.select(this.selected.saturating_sub(1), cx)
            }))
            .on_action(cx.listener(|_, _: &Close, window, cx| close(window, cx)))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                if let Some(p) = paths.0.first() {
                    this.search_like(p, cx);
                }
            }))
            .drag_over::<ExternalPaths>(|style, _, _, _| style.bg(accent(0.08)))
            .size_full()
            .rounded(px(RADIUS))
            .text_color(text())
            .overflow_hidden()
            .child(bar)
            .child(progress)
            .when(expanded, |panel| {
                let body = v_flex()
                    .h(px(FULL_H - BAR_H))
                    .flex_none()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_h_0()
                            .child(self.list(cx))
                            .child(self.preview()),
                    )
                    .child(
                        h_flex()
                            .px_5()
                            .py_2()
                            .gap_4()
                            .border_t_1()
                            .border_color(hairline())
                            .text_xs()
                            .text_color(muted())
                            .child("↵ open")
                            .child("ctrl ↵ reveal")
                            .child(div().flex_1())
                            .child(self.status()),
                    );
                panel.child(body)
            })
    }
}

impl Launcher {
    fn list(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let rows: Vec<_> = self
            .hits
            .iter()
            .enumerate()
            .map(|(ix, hit)| self.row(ix, hit, now, cx))
            .collect();
        v_flex()
            .id("results")
            .track_scroll(&self.scroll)
            .overflow_y_scroll()
            .w(px(330.))
            .flex_none()
            .h_full()
            .py_2()
            .gap_0p5()
            .when(rows.is_empty(), |list| {
                list.child(
                    div()
                        .px_5()
                        .py_4()
                        .text_sm()
                        .text_color(muted())
                        .child("No matches."),
                )
            })
            .children(rows)
    }

    fn row(&self, ix: usize, hit: &Hit, now: i64, cx: &mut Context<Self>) -> Stateful<Div> {
        let name = hit
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut detail = format!(
            "{}  ·  {}",
            hit.path.parent().map(tilde).unwrap_or_default(),
            short_date(hit.mtime, now)
        );
        if let Some(loc) = loc_label(&hit.path, &hit.loc) {
            detail = format!("{detail}  ·  {loc}");
        }
        let (badge, hue) = badge(&hit.path);
        h_flex()
            .id(ix)
            .mx_2()
            .px_3()
            .py_1p5()
            .gap_3()
            .rounded(px(8.))
            .when(ix == self.selected, |row| row.bg(accent(0.20)))
            .hover(|row| row.bg(hsla(0., 0., 1., 0.04)))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.selected = ix;
                this.picked = true;
                this.open_selected(false, window, cx);
            }))
            .child(
                div()
                    .w(px(38.))
                    .flex_none()
                    .py_0p5()
                    .rounded(px(5.))
                    .text_center()
                    .text_size(px(10.))
                    .font_weight(FontWeight::BOLD)
                    .bg(hsla(hue, 0.55, 0.45, 0.25))
                    .text_color(hsla(hue, 0.8, 0.75, 1.))
                    .child(badge),
            )
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .truncate()
                                    .child(name),
                            )
                            .when(!hit.similar.is_empty(), |title| {
                                title.child(
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .text_color(muted())
                                        .child(format!("+{} similar", hit.similar.len())),
                                )
                            }),
                    )
                    .child(div().text_xs().text_color(muted()).truncate().child(detail)),
            )
    }

    /// Finds or renders the selected hit's preview image off the UI thread.
    fn request_thumb(&mut self, cx: &mut Context<Self>) {
        let Some(hit) = self.hits.get(self.selected) else {
            return;
        };
        let key = (hit.path.clone(), hit.loc.clone());
        if self.thumbs.contains_key(&key) {
            return;
        }
        self.thumbs.insert(key.clone(), None);
        cx.spawn(async move |this, cx| {
            let (path, loc) = key.clone();
            let img = cx
                .background_executor()
                .spawn(async move { crate::extract::preview_image(&path, &loc) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.thumbs.insert(key, Some(img));
                cx.notify();
            });
        })
        .detach();
    }

    /// Moves the preview to the selected hit once its image is rendered and decoded.
    fn update_preview(&mut self, window: &mut Window, cx: &mut App) {
        let Some(hit) = self.hits.get(self.selected) else {
            self.shown = None;
            return;
        };
        let key = (hit.path.clone(), hit.loc.clone());
        let thumb = self.thumbs.get(&key).cloned().flatten();
        let ready = match &thumb {
            Some(Some(path)) => window
                .use_asset::<ImgResourceLoader>(&Resource::Path(path.as_path().into()), cx)
                .is_some(),
            Some(None) => true,
            None => false,
        };
        if ready {
            self.shown = Some((hit.clone(), thumb.flatten()));
        } else if self.shown.is_none() {
            self.shown = Some((hit.clone(), None));
        }
    }

    fn preview(&self) -> Div {
        let pane = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .px_5()
            .py_4()
            .gap_1()
            .border_l_1()
            .border_color(hairline());
        let Some((hit, thumb)) = &self.shown else {
            return pane;
        };
        let thumb = thumb.clone();
        let name = hit
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut meta = format!("Modified {}", long_date(hit.mtime));
        if let Ok(m) = std::fs::metadata(&hit.path) {
            meta = format!("{meta}  ·  {}", human_size(m.len()));
        }
        if let Some(loc) = loc_label(&hit.path, &hit.loc) {
            meta = format!("{meta}  ·  {loc}");
        }
        let code = crate::extract::is_code(&hit.path);
        // For images and video frames the picture is the content; the text is only the name.
        let media_only = thumb.is_some()
            && crate::extract::modality(&hit.path) != Some(crate::embed::Modality::Text);
        let (passage, ranges) = excerpt(&hit.text, &self.query, code);
        let mark = HighlightStyle {
            color: Some(hsla(212. / 360., 0.95, 0.8, 1.)),
            background_color: Some(accent(0.22)),
            font_weight: Some(FontWeight::SEMIBOLD),
            ..Default::default()
        };
        pane.child(
            div()
                .text_base()
                .font_weight(FontWeight::SEMIBOLD)
                .truncate()
                .child(name),
        )
        .child(
            div()
                .text_xs()
                .text_color(muted())
                .truncate()
                .child(tilde(&hit.path)),
        )
        .child(div().text_xs().text_color(muted()).child(meta))
        .when(!hit.similar.is_empty(), |pane| {
            let names: Vec<_> = hit
                .similar
                .iter()
                .filter_map(|p| p.file_name())
                .map(|n| n.to_string_lossy())
                .collect();
            pane.child(
                div()
                    .text_xs()
                    .text_color(muted())
                    .truncate()
                    .child(format!("Near-copies: {}", names.join(", "))),
            )
        })
        .when_some(thumb, |pane, path| {
            pane.child(
                img(path)
                    .mt_3()
                    .w_full()
                    .h(px(if media_only { 300. } else { 120. }))
                    .object_fit(ObjectFit::Contain)
                    .rounded(px(8.)),
            )
        })
        .when(!media_only, |pane| {
            pane.child(
                div()
                    .mt_3()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .text_sm()
                    .line_height(relative(1.55))
                    .text_color(hsla(0., 0., 1., 0.78))
                    .when(code, |d| d.font_family("monospace").text_xs())
                    .child(
                        StyledText::new(passage)
                            .with_highlights(ranges.into_iter().map(|r| (r, mark))),
                    ),
            )
        })
    }
}

/// The part of `text` around the first query word, with every query-word occurrence
/// as a byte range. Whitespace is collapsed for prose; code keeps its lines.
fn excerpt(text: &str, query: &str, keep_lines: bool) -> (String, Vec<Range<usize>>) {
    let body = if keep_lines {
        text.trim().to_string()
    } else {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let words: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2)
        .map(|w| w.to_ascii_lowercase())
        .collect();
    // ASCII lowercasing keeps byte offsets aligned with the original.
    let lower = body.to_ascii_lowercase();
    let first = words
        .iter()
        .filter_map(|w| lower.find(w.as_str()))
        .min()
        .unwrap_or(0);
    let mut start = floor_char(&body, first.saturating_sub(CONTEXT_BEFORE));
    if start > 0 {
        start = body[start..].find(' ').map_or(start, |i| start + i + 1);
    }
    let end = floor_char(&body, (start + EXCERPT_LEN).min(body.len()));
    let out = format!(
        "{}{}{}",
        if start > 0 { "… " } else { "" },
        &body[start..end],
        if end < body.len() { " …" } else { "" }
    );
    let lo = out.to_ascii_lowercase();
    let mut ranges = Vec::new();
    for w in &words {
        let mut i = 0;
        while let Some(p) = lo[i..].find(w.as_str()) {
            ranges.push(i + p..i + p + w.len());
            i += p + w.len();
        }
    }
    ranges.sort_by_key(|r| r.start);
    ranges.dedup_by(|later, kept| later.start < kept.end);
    (out, ranges)
}

fn floor_char(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Where in the file a hit is, when that helps: pages, slides, timestamps, code lines.
fn loc_label(path: &Path, loc: &str) -> Option<String> {
    if let Some(n) = loc.strip_prefix('L') {
        return crate::extract::is_code(path).then(|| format!("line {n}"));
    }
    if let Some(n) = loc.strip_prefix('p').filter(|n| n.parse::<u32>().is_ok()) {
        return Some(format!("page {n}"));
    }
    (loc != "image" && !loc.is_empty()).then(|| loc.to_string())
}

/// (year, month 1-12, day) of a unix day number (Howard Hinnant's civil_from_days).
fn civil(days: i64) -> (i64, usize, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m as usize, d)
}

// shortcut: dates are UTC, so a file saved late in the evening can show the next day; use the local offset if that matters.
fn short_date(mtime: i64, now: i64) -> String {
    let (y, m, d) = civil(mtime.div_euclid(86_400));
    let (ny, _, _) = civil(now.div_euclid(86_400));
    if y == ny {
        format!("{} {d}", MONTHS[m - 1])
    } else {
        format!("{} {y}", MONTHS[m - 1])
    }
}

fn long_date(mtime: i64) -> String {
    let (y, m, d) = civil(mtime.div_euclid(86_400));
    format!("{} {d}, {y}", MONTHS[m - 1])
}

fn human_size(bytes: u64) -> String {
    let mut v = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if v < 1024. || unit == "GB" {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{v:.1} {unit}")
            };
        }
        v /= 1024.;
    }
    unreachable!()
}

/// Short type label and hue for the result badge.
fn badge(path: &Path) -> (String, f32) {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let hue = match ext.as_str() {
        "pdf" => 0.,
        "docx" | "odt" | "md" | "txt" => 212.,
        "pptx" | "odp" => 25.,
        "xlsx" | "ods" | "csv" => 140.,
        _ if crate::extract::is_code(path) => 165.,
        _ => 260.,
    };
    (
        ext.chars().take(4).collect::<String>().to_uppercase(),
        hue / 360.,
    )
}

fn tilde(path: &Path) -> String {
    let s = path.to_string_lossy();
    match std::env::var("HOME") {
        Ok(home) if s.starts_with(&home) => format!("~{}", &s[home.len()..]),
        _ => s.into_owned(),
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: the gpui glob would shadow `#[test]`.
    use super::{civil, excerpt, human_size, loc_label, long_date, reselect, short_date};
    use crate::store::Hit;
    use std::path::Path;

    #[test]
    fn the_picked_file_stays_selected() {
        let hit = |path: &str| Hit {
            path: path.into(),
            loc: String::new(),
            text: String::new(),
            score: 0.,
            mtime: 0,
            similar: Vec::new(),
        };
        let hits = [hit("/a"), hit("/b")];
        assert_eq!(reselect(Some(Path::new("/b")), &hits), Some(1));
        assert_eq!(reselect(Some(Path::new("/gone")), &hits), None);
        assert_eq!(reselect(None, &hits), None);
    }

    #[test]
    fn excerpt_centers_on_the_match_and_marks_words() {
        let text = format!(
            "{} The dentist invoice is due.  Pay the Dentist soon.",
            "filler ".repeat(100)
        );
        let (out, ranges) = excerpt(&text, "dentist bill", false);
        assert!(out.starts_with("… "));
        assert!(out.contains("The dentist invoice"));
        let marked: Vec<&str> = ranges.iter().map(|r| &out[r.clone()]).collect();
        assert_eq!(marked, ["dentist", "Dentist"]);
        assert!(!out.contains("  "), "prose whitespace is collapsed");
    }

    #[test]
    fn excerpt_without_a_keyword_starts_at_the_top() {
        let (out, ranges) = excerpt("héllo wörld\n  next", "xyz", true);
        assert_eq!(out, "héllo wörld\n  next");
        assert!(ranges.is_empty());
    }

    #[test]
    fn dates_and_sizes() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(20_515), (2026, 3, 3));
        let now = 1_795_000_000; // 2026-11-17
        assert_eq!(short_date(1_772_500_000, now), "Mar 3");
        assert_eq!(short_date(1_741_000_000, now), "Mar 2025");
        assert_eq!(long_date(1_772_500_000), "Mar 3, 2026");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(12_800), "12.5 KB");
    }

    #[test]
    fn locations_only_when_useful() {
        assert_eq!(loc_label(Path::new("a.md"), "L199"), None);
        assert_eq!(
            loc_label(Path::new("a.rs"), "L12").as_deref(),
            Some("line 12")
        );
        assert_eq!(
            loc_label(Path::new("a.pdf"), "p3").as_deref(),
            Some("page 3")
        );
        assert_eq!(
            loc_label(Path::new("a.mp4"), "01:30").as_deref(),
            Some("01:30")
        );
        assert_eq!(loc_label(Path::new("a.jpg"), "image"), None);
    }
}
