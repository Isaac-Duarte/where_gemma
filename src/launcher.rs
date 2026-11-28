//! The launcher: a dark glass panel with a query field, ranked results and a preview.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::Core;
use crate::store::Hit;

actions!(launcher, [SelectNext, SelectPrev, Close]);
const CONTEXT: &str = "Launcher";
const DEBOUNCE: Duration = Duration::from_millis(120);

const WINDOW_RADIUS: f32 = 14.;

/// Makes the kit's client-side frame and root surface the launcher's glass panel,
/// so the frame's rounded border and the content share one radius.
pub fn style_theme(cx: &mut App) {
    let theme = gpui_kit::component::Theme::global_mut(cx);
    theme.window_radius = px(WINDOW_RADIUS);
    theme.tokens.background = glass().into();
}

fn glass() -> Hsla {
    hsla(225. / 360., 0.18, 0.08, 0.94)
}
fn hairline() -> Hsla {
    hsla(0., 0., 1., 0.08)
}
fn muted() -> Hsla {
    hsla(0., 0., 1., 0.52)
}
fn text() -> Hsla {
    hsla(0., 0., 1., 0.92)
}
fn accent(alpha: f32) -> Hsla {
    hsla(212. / 360., 0.92, 0.62, alpha)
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

struct OpenLauncher(Option<AnyWindowHandle>);
impl Global for OpenLauncher {}

/// Opens the launcher, or closes it if it is open.
pub fn toggle(core: Arc<Core>, cx: &mut App) {
    if let Some(handle) = cx.try_global::<OpenLauncher>().and_then(|o| o.0) {
        cx.set_global(OpenLauncher(None));
        if handle
            .update(cx, |_, window, _| window.remove_window())
            .is_ok()
        {
            return;
        }
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(860.), px(520.)),
            cx,
        ))),
        titlebar: None,
        // Not Blurred: KWin 6.8 offsets the blur region by the shadow inset of client-side frames.
        window_background: WindowBackgroundAppearance::Transparent,
        window_decorations: Some(WindowDecorations::Client),
        app_id: Some("where-gemma".into()),
        is_resizable: false,
        ..Default::default()
    };
    match gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| Launcher::new(core, window, cx))
    }) {
        Ok((handle, _)) => cx.set_global(OpenLauncher(Some(handle))),
        Err(e) => eprintln!("where-gemma: can't open launcher: {e:#}"),
    }
}

pub struct Launcher {
    core: Arc<Core>,
    input: Entity<InputState>,
    hits: Vec<Hit>,
    selected: usize,
    generation: u64,
    /// "Similar to X" while searching by example, or the last error.
    note: Option<String>,
    scroll: ScrollHandle,
    /// Preview image per (path, loc): absent = not asked yet, `None` = rendering or none.
    thumbs: HashMap<(PathBuf, String), Option<PathBuf>>,
    _sub: Subscription,
    _ticker: Task<()>,
}

impl Launcher {
    fn new(core: Arc<Core>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search your files by meaning…   code: for code")
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        let _sub = cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            InputEvent::Change => this.search_text(cx),
            InputEvent::PressEnter { secondary, .. } => this.open_selected(*secondary, window, cx),
            _ => {}
        });
        // Repaint the footer while indexing runs.
        let _ticker = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        Self {
            core,
            input,
            hits: Vec::new(),
            selected: 0,
            generation: 0,
            note: None,
            scroll: ScrollHandle::new(),
            thumbs: HashMap::new(),
            _sub,
            _ticker,
        }
    }

    fn search_text(&mut self, cx: &mut Context<Self>) {
        let query = self.input.read(cx).value().trim().to_string();
        self.run(cx, None, move |core| core.search(&query));
    }

    fn search_like(&mut self, path: &Path, cx: &mut Context<Self>) {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let path = path.to_path_buf();
        self.run(cx, Some(format!("Similar to {name}")), move |core| {
            core.search_like(&path)
        });
    }

    /// Debounced, latest-wins search on the background executor.
    fn run(
        &mut self,
        cx: &mut Context<Self>,
        note: Option<String>,
        search: impl FnOnce(&Core) -> anyhow::Result<Vec<Hit>> + Send + 'static,
    ) {
        self.generation += 1;
        let generation = self.generation;
        let core = self.core.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            if this
                .update(cx, |this, _| this.generation != generation)
                .unwrap_or(true)
            {
                return;
            }
            let res = cx
                .background_executor()
                .spawn(async move { search(&core) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                match res {
                    Ok(hits) => {
                        this.hits = hits;
                        this.note = note;
                    }
                    Err(e) => this.note = Some(format!("{e:#}")),
                }
                this.selected = 0;
                this.scroll.scroll_to_item(0);
                cx.notify();
            });
        })
        .detach();
    }

    fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.hits.len() {
            self.selected = ix;
            self.scroll.scroll_to_item(ix);
            cx.notify();
        }
    }

    fn open_selected(&mut self, reveal: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hit) = self.hits.get(self.selected) else {
            return;
        };
        let res = if reveal {
            crate::reveal(&hit.path)
        } else {
            crate::open(&hit.path)
        };
        match res {
            Ok(()) => close(window, cx),
            Err(e) => {
                self.note = Some(format!("{e:#}"));
                cx.notify();
            }
        }
    }

    fn footer_status(&self) -> String {
        let p = &self.core.progress;
        let (done, total) = (
            p.done.load(Ordering::Relaxed),
            p.total.load(Ordering::Relaxed),
        );
        if let Some(note) = &self.note {
            note.clone()
        } else if done < total {
            format!("Indexing {done} / {total}")
        } else {
            format!("{} passages indexed", self.core.store.chunk_count())
        }
    }
}

fn close(window: &mut Window, cx: &mut App) {
    cx.set_global(OpenLauncher(None));
    window.remove_window();
}

impl Render for Launcher {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.request_thumb(cx);
        let rows: Vec<_> = self
            .hits
            .iter()
            .enumerate()
            .map(|(ix, hit)| self.row(ix, hit, cx))
            .collect();
        let list = v_flex()
            .id("results")
            .track_scroll(&self.scroll)
            .overflow_y_scroll()
            .w(px(380.))
            .h_full()
            .py_2()
            .gap_0p5()
            .children(rows)
            .when(self.hits.is_empty(), |list| {
                list.child(empty_state(self.input.read(cx).value().is_empty()))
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
            // The kit's root surface paints the glass and its frame rounds it (see `style_theme`).
            .rounded(px(WINDOW_RADIUS))
            .text_color(text())
            .overflow_hidden()
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_3()
                    .border_b_1()
                    .border_color(hairline())
                    .child(div().text_color(muted()).child("⌕"))
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.input).appearance(false)),
                    ),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(list)
                    .child(self.preview()),
            )
            .child(
                h_flex()
                    .px_4()
                    .py_2()
                    .gap_4()
                    .border_t_1()
                    .border_color(hairline())
                    .text_xs()
                    .text_color(muted())
                    .child("↵ open")
                    .child("ctrl ↵ reveal")
                    .child("drop a file: find similar")
                    .child(div().flex_1())
                    .child(self.footer_status()),
            )
    }
}

impl Launcher {
    fn row(&self, ix: usize, hit: &Hit, cx: &mut Context<Self>) -> Stateful<Div> {
        let name = hit
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let dir = hit.path.parent().map(tilde).unwrap_or_default();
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
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .truncate()
                            .child(name),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted())
                            .truncate()
                            .child(format!("{dir}  ·  {}", hit.loc)),
                    ),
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
                this.thumbs.insert(key, img);
                cx.notify();
            });
        })
        .detach();
    }

    fn preview(&self) -> Div {
        let pane = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .p_4()
            .gap_2()
            .border_l_1()
            .border_color(hairline());
        let Some(hit) = self.hits.get(self.selected) else {
            return pane;
        };
        let name = hit
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let thumb = self
            .thumbs
            .get(&(hit.path.clone(), hit.loc.clone()))
            .cloned()
            .flatten();
        // For images and video frames the picture is the content; the text is only the name.
        let media_only = thumb.is_some()
            && crate::extract::modality(&hit.path) != Some(crate::embed::Modality::Text);
        pane.child(
            div()
                .text_lg()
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
        .child(
            h_flex()
                .gap_2()
                .text_xs()
                .child(chip(hit.loc.clone()))
                .child(chip(format!(
                    "match {:.0}%",
                    (hit.score.clamp(0., 1.) * 100.)
                ))),
        )
        .when_some(thumb, |pane, path| {
            pane.child(
                img(path)
                    .mt_2()
                    .w_full()
                    .h(px(if media_only { 300. } else { 180. }))
                    .object_fit(ObjectFit::Contain)
                    .rounded(px(8.)),
            )
        })
        .when(!media_only, |pane| {
            pane.child(
                div()
                    .mt_2()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .p_3()
                    .rounded(px(8.))
                    .bg(hsla(0., 0., 0., 0.25))
                    .text_xs()
                    .font_family("monospace")
                    .text_color(hsla(0., 0., 1., 0.78))
                    .child(hit.text.trim().to_string()),
            )
        })
    }
}

fn chip(label: String) -> impl IntoElement {
    div()
        .px_2()
        .py_0p5()
        .rounded(px(5.))
        .bg(hsla(0., 0., 1., 0.07))
        .text_color(muted())
        .child(label)
}

fn empty_state(no_query: bool) -> impl IntoElement {
    let msg = if no_query {
        "Type what you're looking for, the way you'd describe it."
    } else {
        "No matches yet."
    };
    div().px_4().py_6().text_sm().text_color(muted()).child(msg)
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
