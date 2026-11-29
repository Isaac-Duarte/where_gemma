//! Image and video results as a grid of thumbnails: where each tile sits, which thumbnails are
//! held, and how it all is drawn. Every height is fixed, so what is on screen is arithmetic on
//! the scroll offset, and only that and a screen either side is decoded or even built.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::draw::band;
use super::{BAR_H, FOOT_H, FULL_H, Key, Launcher};
use crate::index::extract;
use crate::index::store::Hit;
use crate::ui::preview::{self, file_name};
use crate::ui::theme::{self, Palette, RADIUS_ROW, palette};

const COLS: usize = 5;
const TILE_W: f32 = 164.;
const TILE_H: f32 = 128.;
/// Between tiles, and under each row.
const GAP: f32 = 8.;
/// A band's heading: its text and the padding `band` gives it.
const HEAD_H: f32 = 32.;
/// The selection's frame around the picture.
const FRAME: f32 = 3.;
/// Thumbnails decoded at once. A big image takes a core and a few hundred MB while it does.
const JOBS: usize = 3;
/// Thumbnails held before those away from the screen are let go (about 25 MB of textures).
const KEPT: usize = 100;

/// One line of the grid, top to bottom.
#[derive(Debug, PartialEq)]
enum Line {
    /// A heading: over the name matches, or over the rest.
    Head { names: bool },
    /// A row of tiles, as indexes into the hits.
    Row(Range<usize>),
}

impl Line {
    fn height(&self) -> f32 {
        match self {
            Self::Head { .. } => HEAD_H,
            Self::Row(_) => TILE_H + GAP,
        }
    }
}

/// The first `names` hits have their own heading and rows; the rest start afresh.
fn lines(names: usize, len: usize) -> Vec<Line> {
    let mut lines = Vec::new();
    for (named, band) in [(true, 0..names), (false, names..len)] {
        if band.is_empty() {
            continue;
        }
        lines.push(Line::Head { names: named });
        lines.extend(
            band.clone()
                .step_by(COLS)
                .map(|from| Line::Row(from..band.end.min(from + COLS))),
        );
    }
    lines
}

/// The tile a row up or down from `ix`, in its column or the row's last. `ix` at either end.
pub(super) fn step(names: usize, len: usize, ix: usize, down: bool) -> usize {
    let rows: Vec<Range<usize>> = lines(names, len)
        .into_iter()
        .filter_map(|line| match line {
            Line::Row(row) => Some(row),
            Line::Head { .. } => None,
        })
        .collect();
    let Some(at) = rows.iter().position(|row| row.contains(&ix)) else {
        return ix;
    };
    let to = if down {
        rows.get(at + 1)
    } else {
        at.checked_sub(1).and_then(|above| rows.get(above))
    };
    to.map_or(ix, |to| (to.start + ix - rows[at].start).min(to.end - 1))
}

/// The scroll position, from `top`, at which tile `ix` is wholly in view.
fn revealed(lines: &[Line], ix: usize, top: f32, view: f32) -> f32 {
    let (mut y, mut head) = (0., 0.);
    for line in lines {
        let end = y + line.height();
        match line {
            Line::Head { .. } => head = y,
            Line::Row(row) if row.contains(&ix) => {
                // The first row of a band brings its heading along.
                let start = if y - head <= HEAD_H { head } else { y };
                return top.min(start).max(end - view);
            }
            Line::Row(_) => {}
        }
        y = end;
    }
    top
}

/// The tiles in the rows that reach into `from..to`.
fn tiles_between(lines: &[Line], from: f32, to: f32) -> Range<usize> {
    let mut y = 0.;
    let mut found: Option<Range<usize>> = None;
    for line in lines {
        let end = y + line.height();
        if let Line::Row(row) = line
            && end > from
            && y < to
        {
            found = Some(found.map_or(row.start, |f| f.start)..row.end);
        }
        y = end;
    }
    found.unwrap_or(0..0)
}

/// A thumbnail's identity: the file, and in a video the moment.
fn key(hit: &Hit) -> Key {
    let at = extract::parse_mmss(&hit.loc).map(extract::mmss);
    (hit.path.clone(), at.unwrap_or_default())
}

enum Thumb {
    Loading,
    Ready(Arc<RenderImage>),
    /// Nothing here can draw it (HEIC, say): the tile shows its name.
    Failed,
}

#[derive(Default)]
pub(super) struct Grid {
    scroll: ScrollHandle,
    thumbs: HashMap<Key, Thumb>,
    /// Decodes running, whichever query asked for them.
    jobs: usize,
}

impl Grid {
    /// How far down it is scrolled, and how tall the part on screen is.
    fn view(&self, lines: &[Line]) -> (f32, f32) {
        let mut view = f32::from(self.scroll.bounds().size.height);
        if view <= 0. {
            view = FULL_H - BAR_H - FOOT_H;
        }
        let all: f32 = lines.iter().map(Line::height).sum();
        // The offset can be from a longer list than this.
        let top = -f32::from(self.scroll.offset().y);
        (top.min(all - view).max(0.), view)
    }

    /// Scrolls to tile `ix`. Set here rather than asked of gpui, which would move only after
    /// the render that decides what to decode.
    pub(super) fn reveal(&self, names: usize, len: usize, ix: usize) {
        let lines = lines(names, len);
        let (top, view) = self.view(&lines);
        let to = revealed(&lines, ix, top, view);
        self.scroll.set_offset(point(px(0.), px(-to)));
    }
}

impl Launcher {
    /// Starts decoding the thumbnails on screen, then those near it, `JOBS` at a time; what
    /// isn't asked for by then never starts. Lets far ones go. Called at every render.
    pub(super) fn request_tiles(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.grid_shown() {
            return;
        }
        let lines = lines(self.names, self.hits.len());
        let (top, view) = self.grid.view(&lines);
        let seen = tiles_between(&lines, top, top + view);
        let near = tiles_between(&lines, top - view, top + 2. * view);
        let wanted: Vec<Key> = seen
            .clone()
            .chain(seen.end..near.end)
            .chain(near.start..seen.start)
            .map(|ix| key(&self.hits[ix]))
            .collect();
        let tile_w = ((TILE_W - 2. * FRAME) * window.scale_factor()).ceil() as u32;
        let tile_h = ((TILE_H - 2. * FRAME) * window.scale_factor()).ceil() as u32;
        for key in &wanted {
            if self.grid.jobs >= JOBS {
                break;
            }
            if self.grid.thumbs.contains_key(key) {
                continue;
            }
            self.grid.jobs += 1;
            self.grid.thumbs.insert(key.clone(), Thumb::Loading);
            let (path, loc) = key.clone();
            let image = cx.background_executor().spawn(async move {
                let file = extract::preview_image(&path, &loc)?;
                preview::thumbnail_cover(&file, tile_w, tile_h)
            });
            let key = key.clone();
            cx.spawn(async move |this, cx| {
                let image = image.await;
                let _ = this.update(cx, |this, cx| {
                    this.grid.jobs -= 1;
                    let thumb = image.map_or(Thumb::Failed, Thumb::Ready);
                    this.grid.thumbs.insert(key, thumb);
                    cx.notify();
                });
            })
            .detach();
        }
        if self.grid.thumbs.len() > KEPT {
            let wanted: HashSet<&Key> = wanted.iter().collect();
            let far = |key: &Key, thumb: &mut Thumb| {
                !wanted.contains(key) && !matches!(thumb, Thumb::Loading)
            };
            for (_, thumb) in self.grid.thumbs.extract_if(far) {
                // Dropping the image alone would leave its texture in the window's atlas.
                if let Thumb::Ready(image) = thumb {
                    let _ = window.drop_image(image);
                }
            }
        }
    }

    pub(super) fn tiles(&self, cx: &mut Context<Self>) -> Div {
        let p = palette(cx);
        let lines = lines(self.names, self.hits.len());
        let (top, view) = self.grid.view(&lines);
        let mut y = 0.;
        // Lines away from the screen are a blank of their height: one blank per run.
        let mut blank = 0.;
        let mut drawn: Vec<AnyElement> = Vec::new();
        let space = |h: f32| div().flex_none().h(px(h)).into_any_element();
        for line in &lines {
            let h = line.height();
            let near = y + h > top - view && y < top + 2. * view;
            y += h;
            if !near {
                blank += h;
                continue;
            }
            if blank > 0. {
                drawn.push(space(std::mem::take(&mut blank)));
            }
            drawn.push(match line {
                Line::Head { names } => {
                    let (title, count) = match names {
                        true => ("Names", self.names),
                        false => (
                            self.rest_title(),
                            self.hits.len().saturating_sub(self.names),
                        ),
                    };
                    band(title, count.to_string(), p)
                        .h(px(HEAD_H))
                        .px_1()
                        .into_any_element()
                }
                Line::Row(row) => h_flex()
                    .flex_none()
                    .h(px(h))
                    .items_start()
                    .gap(px(GAP))
                    .children(row.clone().map(|ix| self.tile(ix, p, cx)))
                    .into_any_element(),
            });
        }
        if blank > 0. {
            drawn.push(space(blank));
        }
        if self.meaning_pending() {
            drawn.push(
                band(self.rest_title(), "searching", p)
                    .px_1()
                    .into_any_element(),
            );
            drawn.push(
                h_flex()
                    .flex_none()
                    .px_1()
                    .gap(px(GAP))
                    .children((0..COLS).map(|_| {
                        div()
                            .flex_none()
                            .w(px(TILE_W))
                            .h(px(TILE_H))
                            .p(px(FRAME))
                            .child(div().size_full().rounded(px(4.)).bg(p.well))
                    }))
                    .into_any_element(),
            );
        }
        // A column holding the scroller, so the row of panes gives it a height to scroll in.
        v_flex().flex_1().min_h_0().child(
            v_flex()
                .id("grid")
                .track_scroll(&self.grid.scroll)
                .overflow_y_scroll()
                .flex_1()
                .min_h_0()
                .px_3()
                .children(drawn),
        )
    }

    fn tile(&self, ix: usize, p: Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        let hit = &self.hits[ix];
        let selected = ix == self.selected;
        let kind = preview::kind(&hit.path);
        let icon = || {
            theme::icon(preview::icon(kind))
                .size(px(28.))
                .text_color(p.ink3)
        };
        let inside = v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .px_2()
            .gap_1p5();
        let inside = match self.grid.thumbs.get(&key(hit)) {
            Some(Thumb::Ready(image)) => img(image.clone())
                .absolute()
                .size_full()
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            Some(Thumb::Failed) => inside
                .child(icon())
                .child(
                    div()
                        .w_full()
                        .text_center()
                        .text_size(px(12.))
                        .line_height(px(16.))
                        .text_color(p.ink2)
                        .line_clamp(3)
                        .child(file_name(&hit.path)),
                )
                .into_any_element(),
            Some(Thumb::Loading) | None => inside.child(icon()).into_any_element(),
        };
        let badge = |text: String| {
            div()
                .absolute()
                .px_1()
                .rounded(px(4.))
                .bg(p.surface)
                .font_family(theme::MONO)
                .font_weight(FontWeight::MEDIUM)
                .text_size(px(11.))
                .line_height(px(16.))
                .text_color(p.ink)
                .child(text)
        };
        div()
            .id(ix)
            .role(Role::ListBoxOption)
            .aria_selected(selected)
            .aria_label(file_name(&hit.path))
            .flex_none()
            .w(px(TILE_W))
            .h(px(TILE_H))
            .p(px(FRAME))
            .rounded(px(RADIUS_ROW))
            .when(selected, |tile| tile.bg(p.select))
            .when(!selected, |tile| tile.hover(|tile| tile.bg(p.edge)))
            .on_click(cx.listener(move |this, click: &ClickEvent, window, cx| {
                this.pick(ix, cx);
                if click.click_count() == 2 {
                    this.open_selected(false, window, cx);
                }
            }))
            .child(
                div()
                    // No `overflow_hidden`: off screen, its mask is zero tall and gpui lets a
                    // row of the picture through it, onto the footer.
                    .relative()
                    .size_full()
                    .rounded(px(4.))
                    .bg(p.well)
                    .child(inside)
                    .children(
                        preview::location(&hit.path, &hit.loc)
                            .map(|at| badge(at).right(px(4.)).bottom(px(4.))),
                    )
                    .when(!hit.similar.is_empty(), |tile| {
                        let count = hit.similar.len();
                        let label = if count == 1 {
                            "1 near-copy".to_string()
                        } else {
                            format!("{count} near-copies")
                        };
                        tile.child(
                            h_flex()
                                .id(("stack", ix))
                                .aria_label(label)
                                .absolute()
                                .right(px(4.))
                                .top(px(4.))
                                .px_1()
                                .gap_0p5()
                                .items_center()
                                .rounded(px(4.))
                                .bg(p.surface)
                                .font_family(theme::MONO)
                                .font_weight(FontWeight::MEDIUM)
                                .text_size(px(11.))
                                .line_height(px(16.))
                                .text_color(p.ink)
                                .child(theme::icon(IconName::Layers).size(px(11.)))
                                .child(format!("+{count}")),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: the gpui glob would shadow `#[test]`.
    use super::{GAP, HEAD_H, Line, TILE_H, lines, revealed, step, tiles_between};

    const ROW: f32 = TILE_H + GAP;

    #[test]
    fn names_get_their_own_rows() {
        assert_eq!(
            lines(2, 9),
            [
                Line::Head { names: true },
                Line::Row(0..2),
                Line::Head { names: false },
                Line::Row(2..7),
                Line::Row(7..9),
            ]
        );
        assert_eq!(lines(0, 3)[0], Line::Head { names: false });
        assert_eq!(lines(1, 1).len(), 2);
        assert!(lines(0, 0).is_empty());
    }

    #[test]
    fn up_and_down_keep_the_column_where_there_is_one() {
        // Rows: 0..2 | 2..7 | 7..9.
        let down = |ix| step(2, 9, ix, true);
        let up = |ix| step(2, 9, ix, false);
        assert_eq!([down(0), down(1)], [2, 3]);
        assert_eq!([down(2), down(4), down(6)], [7, 8, 8]);
        assert_eq!([up(2), up(6), up(8)], [0, 1, 3]);
        assert_eq!([up(1), down(8)], [1, 8], "the ends stay put");
        assert_eq!(step(0, 0, 0, true), 0);
    }

    #[test]
    fn the_selection_is_scrolled_into_view_and_only_then() {
        let lines = lines(0, 40);
        let view = 3. * ROW;
        assert_eq!(revealed(&lines, 0, 500., view), 0., "with its heading");
        // Already in view: stays.
        assert_eq!(revealed(&lines, 5, 0., view), 0.);
        // Below: its bottom meets the view's.
        assert_eq!(revealed(&lines, 20, 0., view), HEAD_H + 5. * ROW - view);
        // Above: its top meets the view's.
        assert_eq!(revealed(&lines, 7, 900., view), HEAD_H + ROW);
    }

    #[test]
    fn only_tiles_near_the_screen_are_wanted() {
        let lines = lines(0, 200);
        assert_eq!(tiles_between(&lines, 0., 3. * ROW), 0..15);
        let from = HEAD_H + 10. * ROW;
        assert_eq!(tiles_between(&lines, from, from + 2. * ROW), 50..60);
        assert_eq!(tiles_between(&lines, -500., 1.), 0..0);
        assert_eq!(tiles_between(&lines, 1e6, 2e6), 0..0);
    }
}
