//! The evidence for a result: why it matched, where, and the right-hand pane showing it.

use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::config::schedule;
use crate::index::embed::Modality;
use crate::index::extract::{self, Facts};
use crate::index::store::Hit;
use crate::ui::theme::{self, Palette, RADIUS_ROW};

const EXCERPT_LEN: usize = 500;
const CONTEXT_BEFORE: usize = 60;
/// Lines of a passage drawn; the pane clips what doesn't fit.
const LINES: usize = 30;
/// Audio is embedded in windows this long.
const AUDIO_WINDOW_S: usize = 30;
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Code,
    /// Text indexed as it is, so its lines are the file's lines.
    Lines,
    /// Text through an extractor.
    Doc,
    Pdf,
    Image,
    Audio,
    Video,
}

pub fn kind(path: &Path) -> Kind {
    let pdf = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
    match extract::modality(path) {
        _ if extract::is_code(path) => Kind::Code,
        _ if pdf => Kind::Pdf,
        Some(Modality::Image) => Kind::Image,
        Some(Modality::Audio) => Kind::Audio,
        Some(Modality::Video) => Kind::Video,
        _ if extract::is_plain_text(path) => Kind::Lines,
        _ => Kind::Doc,
    }
}

pub fn icon(kind: Kind) -> IconName {
    match kind {
        Kind::Code => IconName::FileCode,
        Kind::Image => IconName::FileImage,
        Kind::Audio => IconName::AudioLines,
        Kind::Video => IconName::Film,
        Kind::Lines | Kind::Doc | Kind::Pdf => IconName::FileText,
    }
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

pub fn tilde(path: &Path) -> String {
    let s = path.to_string_lossy();
    match std::env::var("HOME") {
        Ok(home) if s.starts_with(&home) => format!("~{}", &s[home.len()..]),
        _ => s.into_owned(),
    }
}

/// The line `loc` names, if it is a line of the file itself.
fn line(path: &Path, loc: &str) -> Option<usize> {
    let n = loc.strip_prefix('L')?.parse().ok()?;
    extract::is_plain_text(path).then_some(n)
}

fn page(path: &Path, loc: &str) -> Option<u32> {
    let n = loc.strip_prefix('p')?.parse().ok()?;
    (kind(path) == Kind::Pdf).then_some(n)
}

/// The time `loc` names in a recording.
fn time(path: &Path, loc: &str) -> Option<usize> {
    matches!(kind(path), Kind::Audio | Kind::Video)
        .then(|| extract::parse_mmss(loc))
        .flatten()
}

/// Where in the file a row's hit is, when that helps: "p. 3", "L18", "12:30", "slide 4".
pub fn location(path: &Path, loc: &str) -> Option<String> {
    if let Some(n) = page(path, loc) {
        return Some(format!("p. {n}"));
    }
    if loc.starts_with('L') {
        // The first line of a document says nothing; of code, it is where Enter goes.
        let n = line(path, loc).filter(|n| *n > 1 || extract::is_code(path))?;
        return Some(format!("L{n}"));
    }
    (!matches!(loc, "" | "image" | "info")).then(|| loc.to_string())
}

/// Too common to be evidence of anything.
const COMMON: [&str; 12] = [
    "and", "are", "but", "for", "from", "its", "that", "the", "this", "was", "with", "you",
];

/// The words of a query worth marking.
pub fn words(query: &str) -> Vec<String> {
    query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2)
        .map(|w| w.to_ascii_lowercase())
        .filter(|w| !COMMON.contains(&w.as_str()))
        .collect()
}

/// Where words of `text` start with a query word, as byte ranges in order.
fn marks(text: &str, words: &[String]) -> Vec<Range<usize>> {
    // ASCII lowercasing keeps byte offsets aligned with the original.
    let lower = text.to_ascii_lowercase();
    let mut ranges: Vec<Range<usize>> = words
        .iter()
        .flat_map(|w| lower.match_indices(w.as_str()))
        // "art" is not evidence in "start".
        .filter(|(i, _)| !lower[..*i].ends_with(char::is_alphanumeric))
        .map(|(i, m)| i..i + m.len())
        .collect();
    ranges.sort_by_key(|r| r.start);
    ranges.dedup_by(|later, kept| later.start < kept.end);
    ranges
}

/// The hit's own text, unless it only stands for a picture or recording.
pub fn passage(hit: &Hit) -> Option<&str> {
    (hit.path.file_name() != Some(hit.text.as_ref())).then_some(hit.text.as_str())
}

/// How a result came to be listed.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Name,
    Words,
    Meaning,
    /// Search by example, from the file of this name.
    Like(String),
    /// Listed by time, under `recent:`.
    Recent,
}

/// The line under the preview's title.
pub fn why(source: &Source, hit: &Hit, query: &str) -> String {
    let (path, loc) = (hit.path.as_path(), hit.loc.as_str());
    let words = words(query);
    let in_text = passage(hit).is_some_and(|t| !marks(t, &words).is_empty());
    let said: String = query.trim().chars().take(40).collect();
    let at = time(path, loc).map(extract::mmss);
    match source {
        Source::Name if in_text => format!("Name and text contain “{said}”"),
        Source::Name => format!("Name contains “{said}”"),
        Source::Words if in_text => format!("Text contains “{said}”"),
        Source::Words => format!("Name contains “{said}”"),
        Source::Recent if in_text => format!("Recent, and its text contains “{said}”"),
        Source::Recent => "Recently opened or modified".into(),
        Source::Like(example) => match (kind(path), at) {
            (Kind::Video, Some(t)) => format!("Moment at {t} is like {example}"),
            (Kind::Video | Kind::Image, _) => format!("Looks like {example}"),
            (Kind::Audio, _) => format!("Sounds like {example}"),
            _ => format!("Close in meaning to {example}"),
        },
        Source::Meaning => match (kind(path), at) {
            (Kind::Pdf, _) => match page(path, loc) {
                Some(n) => format!("Best match on page {n}"),
                None => "Matched by meaning".into(),
            },
            (Kind::Image | Kind::Audio | Kind::Video, _) if loc == "info" => {
                "Its details matched by meaning".into()
            }
            (Kind::Image, _) => "The picture matched by meaning".into(),
            (Kind::Audio, Some(t)) => format!("Sound around {t} matched by meaning"),
            // A video's hit is a frame or a stretch of its sound; the index doesn't say which.
            (Kind::Video, Some(t)) => format!("Moment at {t} matched by meaning"),
            _ if in_text => "Matched the words and the meaning".into(),
            (Kind::Code, _) => match line(path, loc) {
                Some(n) => format!("Closest passage starts at line {n}"),
                None => "Closest passage, no query word in it".into(),
            },
            _ => "Closest passage, no query word in it".into(),
        },
    }
}

/// What is read about the selected file, off the UI thread.
#[derive(Clone, Debug, Default)]
pub struct Details {
    /// What Enter will do.
    pub verb: String,
    pub size: Option<u64>,
    pub facts: Facts,
}

pub fn details(path: &Path, loc: &str) -> Details {
    Details {
        verb: crate::desktop::open::action(path, loc),
        size: std::fs::metadata(path).ok().map(|m| m.len()),
        facts: extract::facts(path),
    }
}

fn decode_upright(path: &Path) -> Option<image::DynamicImage> {
    use image::{DynamicImage, ImageDecoder as _};
    let reader = image::ImageReader::open(path).ok()?;
    let mut decoder = reader.with_guessed_format().ok()?.into_decoder().ok()?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    // The first frame only: an animation would redraw the launcher for as long as it shows.
    let mut picture = DynamicImage::from_decoder(decoder).ok()?;
    picture.apply_orientation(orientation);
    Some(picture)
}

fn to_render_image(picture: image::DynamicImage) -> Arc<RenderImage> {
    let mut pixels = picture.into_rgba8();
    // gpui's textures are BGRA.
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Arc::new(RenderImage::new(vec![image::Frame::new(pixels)]))
}

/// The picture at `path`, upright and fitted within `edge` device pixels a side. Blocks.
/// Never hand gpui the original: it uploads the texture on the UI thread, for hundreds of
/// milliseconds where the GPU backend converts pixels on the CPU, and again in every window.
pub fn thumbnail(path: &Path, edge: u32) -> Option<Arc<RenderImage>> {
    let mut picture = decode_upright(path)?;
    if picture.width().max(picture.height()) > edge {
        picture = picture.thumbnail(edge, edge);
    }
    Some(to_render_image(picture))
}

/// The picture at `path`, upright and center-cropped to fill `width × height` device pixels.
/// Used by grid tiles where `overflow_hidden` cannot be set on gpui containers. Blocks.
pub fn thumbnail_cover(path: &Path, width: u32, height: u32) -> Option<Arc<RenderImage>> {
    let picture = decode_upright(path)?;
    let cropped = picture.resize_to_fill(
        width.max(1),
        height.max(1),
        image::imageops::FilterType::Triangle,
    );
    Some(to_render_image(cropped))
}

/// Date, place in the file, size and what kind of thing it is.
fn meta(hit: &Hit, details: Option<&Details>, now: i64) -> String {
    let (path, loc) = (hit.path.as_path(), hit.loc.as_str());
    let facts = details.map(|d| d.facts).unwrap_or_default();
    let mut parts = vec![short_date(hit.mtime, now)];
    if let Some(n) = page(path, loc) {
        parts.push(match facts.pages {
            Some(of) => format!("page {n} of {of}"),
            None => format!("page {n}"),
        });
    } else if let Some(of) = facts.pages {
        parts.push(format!("{of} pages"));
    } else if let Some(n) = line(path, loc) {
        parts.push(format!("line {n}"));
    } else if let Some(loc) = location(path, loc).filter(|_| time(path, loc).is_none()) {
        parts.push(loc);
    }
    parts.extend(details.and_then(|d| d.size).map(human_size));
    parts.extend(facts.pixels.map(|(w, h)| format!("{w} × {h}")));
    parts.extend(facts.secs.map(extract::mmss));
    parts.join(" · ")
}

/// "Mar 3", with the year when it isn't this one. Local time.
pub fn short_date(mtime: i64, now: i64) -> String {
    let local = |secs: i64| schedule::local(UNIX_EPOCH + Duration::from_secs(secs.max(0) as u64));
    let (then, now) = (local(mtime), local(now));
    let month = MONTHS[then.tm_mon as usize % 12];
    if then.tm_year == now.tm_year {
        format!("{month} {}", then.tm_mday)
    } else {
        format!("{month} {}, {}", then.tm_mday, 1900 + then.tm_year)
    }
}

pub fn human_size(bytes: u64) -> String {
    let kb = bytes as f64 / 1024.;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if kb < 1024. {
        format!("{kb:.0} KB")
    } else if kb < 1024. * 1024. {
        format!("{:.1} MB", kb / 1024.)
    } else {
        format!("{:.1} GB", kb / 1024. / 1024.)
    }
}

/// The part of `text` around the first query word, whitespace collapsed.
fn excerpt(text: &str, words: &[String]) -> String {
    let body = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let first = marks(&body, words).first().map_or(0, |r| r.start);
    let mut start = floor_char(&body, first.saturating_sub(CONTEXT_BEFORE));
    if start > 0 {
        start = body[start..].find(' ').map_or(start, |i| start + i + 1);
    }
    let end = floor_char(&body, (start + EXCERPT_LEN).min(body.len()));
    format!(
        "{}{}{}",
        if start > 0 { "… " } else { "" },
        &body[start..end],
        if end < body.len() { " …" } else { "" }
    )
}

fn floor_char(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// A document's passage as paragraphs: the one with the first query word, marked as the match,
/// with the one before it and what follows.
fn paragraphs(text: &str, words: &[String]) -> Vec<(String, bool)> {
    let all: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let hit = all.iter().position(|l| !marks(l, words).is_empty());
    let from = hit.map_or(0, |i| i.saturating_sub(1));
    let mut shown = 0;
    all.iter()
        .enumerate()
        .skip(from)
        .map(|(i, p)| (excerpt(p, words), hit.is_none_or(|h| h == i)))
        .take_while(|(p, _)| {
            let room = shown < 2 * EXCERPT_LEN;
            shown += p.len();
            room
        })
        .collect()
}

/// The passage's lines with their numbers, from its start, or from just above the first query
/// word when that is far down.
fn numbered(text: &str, first: usize, words: &[String]) -> Vec<(usize, String)> {
    let lines: Vec<String> = text.lines().map(|l| l.replace('\t', "    ")).collect();
    let hit = lines.iter().position(|l| !marks(l, words).is_empty());
    let from = hit.filter(|i| *i > 10).map_or(0, |i| i - 4);
    lines
        .into_iter()
        .enumerate()
        .skip(from)
        .take(LINES)
        .map(|(i, l)| (first + i, l))
        .collect()
}

/// `text` with the query words on the yellow marker.
pub fn marked(text: String, words: &[String], p: Palette) -> StyledText {
    let style = HighlightStyle {
        color: Some(p.marker_ink),
        background_color: Some(p.marker),
        ..Default::default()
    };
    let ranges = marks(&text, words);
    StyledText::new(text).with_highlights(ranges.into_iter().map(|r| (r, style)))
}

/// What the pane draws.
pub struct Shown<'a> {
    pub hit: &'a Hit,
    /// The picture, page or frame, once rendered.
    pub image: Option<Arc<RenderImage>>,
    pub details: Option<&'a Details>,
    pub source: Source,
    pub query: &'a str,
    pub now: i64,
    pub stepper: Option<AnyElement>,
    /// How to hear a recording, under it.
    pub audition: Option<AnyElement>,
}

pub fn pane(s: Shown, p: Palette) -> Div {
    let words = words(s.query);
    let kind = kind(&s.hit.path);
    let folder = s.hit.path.parent().map(tilde).unwrap_or_default();
    let near: Vec<String> = s.hit.similar.iter().map(|p| file_name(p)).collect();
    let header = v_flex()
        .flex_none()
        .px_5()
        .pt_3p5()
        .pb_2p5()
        .gap_1()
        .child(
            div()
                .text_size(px(16.))
                .font_weight(FontWeight::SEMIBOLD)
                .truncate()
                .child(file_name(&s.hit.path)),
        )
        .child(
            h_flex()
                .gap_1()
                .text_size(px(12.))
                .text_color(p.ink3)
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis_middle()
                        .child(folder),
                )
                .child(div().flex_none().child("·"))
                .child(div().flex_none().child(meta(s.hit, s.details, s.now))),
        )
        .when(!near.is_empty(), |h| {
            h.child(
                div()
                    .text_size(px(12.))
                    .text_color(p.ink3)
                    .truncate()
                    .child(format!("Near-copies: {}", near.join(", "))),
            )
        })
        .child(
            h_flex()
                .mt_1()
                .gap_2()
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .min_w_0()
                        .flex_1()
                        .gap_1p5()
                        .items_center()
                        .text_size(px(12.))
                        .text_color(p.ink2)
                        .child(div().flex_none().size(px(8.)).rounded(px(2.)).bg(p.marker))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .child(why(&s.source, s.hit, s.query)),
                        ),
                )
                .children(s.stepper),
        );
    let body = v_flex()
        .flex_1()
        .min_h_0()
        .overflow_hidden()
        .px_5()
        .pb_4()
        .gap_3();
    let body = match kind {
        Kind::Code | Kind::Lines => body.child(lines(s.hit, &words, kind == Kind::Code, p)),
        Kind::Doc => body.child(column(s.hit, &words, p)),
        Kind::Pdf => match s.image {
            Some(image) => body.child(picture(image)).children(
                passage(s.hit).filter(|t| !t.trim().is_empty()).map(|text| {
                    div()
                        .flex_none()
                        .text_size(px(13.))
                        .line_height(px(20.))
                        .text_color(p.ink2)
                        .line_clamp(3)
                        .child(marked(excerpt(text, &words), &words, p))
                }),
            ),
            None => body.child(column(s.hit, &words, p)),
        },
        Kind::Image => body.child(match s.image {
            Some(image) => picture(image),
            None => placard(kind, None, p),
        }),
        Kind::Audio | Kind::Video => {
            let at = time(&s.hit.path, &s.hit.loc);
            let len = s.details.and_then(|d| d.facts.secs);
            body.child(match s.image {
                Some(frame) => picture(frame),
                None => placard(kind, at.map(extract::mmss), p),
            })
            .children(len.map(|len| position(kind, at, len, p)))
            .children(s.audition)
        }
    };
    v_flex()
        .flex_1()
        .min_w_0()
        .h_full()
        .bg(p.well)
        .child(header)
        .child(body)
}

/// A white (or near-black) sheet the evidence sits on.
pub fn sheet(p: Palette) -> Div {
    v_flex()
        .flex_1()
        .min_h_0()
        .overflow_hidden()
        .bg(p.surface)
        .border_1()
        .border_color(p.line)
        .rounded(px(RADIUS_ROW))
}

/// Source and plain text, line by line with a gutter. Only the passage's first line is known to
/// match, so only it is marked whole.
fn lines(hit: &Hit, words: &[String], code: bool, p: Palette) -> Div {
    let first = line(&hit.path, &hit.loc);
    let text = passage(hit).unwrap_or_default();
    let rows = numbered(text, first.unwrap_or(1), words);
    sheet(p)
        .py_3()
        .font_family(theme::MONO)
        .text_size(px(12.))
        .line_height(px(21.))
        .children(rows.into_iter().map(|(n, text)| {
            // The first line of the whole file is where any passage would start.
            let start = first == Some(n) && n > 1;
            h_flex()
                .flex_none()
                .items_start()
                .when(start, |row| row.bg(p.marker).text_color(p.marker_ink))
                .child(
                    div()
                        .w(px(44.))
                        .flex_none()
                        .pr_3()
                        .text_right()
                        .when(!start, |n| n.text_color(p.ink3))
                        .child(n.to_string()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .min_h(px(21.))
                        .pr_3()
                        .when(code, |d| d.overflow_hidden().whitespace_nowrap())
                        .child(marked(text, words, p)),
                )
        }))
}

/// A document's best passage as a reading column.
fn column(hit: &Hit, words: &[String], p: Palette) -> Div {
    let paragraphs = paragraphs(passage(hit).unwrap_or_default(), words);
    sheet(p)
        .px_6()
        .py_5()
        .gap_3()
        .text_size(px(15.))
        .line_height(px(25.))
        .children(paragraphs.into_iter().map(|(text, matched)| {
            div()
                .flex_none()
                .when(!matched, |d| d.text_color(p.ink3))
                .child(marked(text, words, p))
        }))
}

/// The image, page or frame, whole. An image gpui can't decode shows its type instead.
pub fn picture(image: Arc<RenderImage>) -> Div {
    // Absolute, so a tall picture's own size can't stretch the pane.
    div().relative().flex_1().min_h_0().child(
        img(image)
            .absolute()
            .size_full()
            .object_fit(ObjectFit::Contain)
            .rounded(px(RADIUS_ROW)),
    )
}

/// What stands in for a picture: the type's icon, and the moment of the match in a recording.
fn placard(kind: Kind, at: Option<String>, p: Palette) -> Div {
    sheet(p)
        .items_center()
        .justify_center()
        .gap_3()
        .child(theme::icon(icon(kind)).size(px(48.)).text_color(p.ink3))
        .children(at.map(|t| {
            div()
                .font_family(theme::MONO)
                .font_weight(FontWeight::MEDIUM)
                .text_size(px(28.))
                .child(t)
        }))
}

/// Where in a recording the match is. Not a waveform: none is computed.
fn position(kind: Kind, at: Option<usize>, len: usize, p: Palette) -> Div {
    let matched = at.map(|at| match kind {
        Kind::Audio if at + AUDIO_WINDOW_S < len => {
            format!(
                "match {} – {}",
                extract::mmss(at),
                extract::mmss(at + AUDIO_WINDOW_S)
            )
        }
        _ => format!("match {}", extract::mmss(at)),
    });
    v_flex()
        .flex_none()
        .gap_1p5()
        .child(
            div()
                .relative()
                .h(px(8.))
                .rounded(px(4.))
                .bg(p.line)
                .children(at.map(|at| {
                    let along = (at as f32 / len.max(1) as f32).min(1.);
                    div()
                        .absolute()
                        .left(relative(along * 0.98))
                        .top(px(-3.))
                        .w(px(8.))
                        .h(px(14.))
                        .rounded(px(2.))
                        .bg(p.marker)
                        .border_1()
                        .border_color(p.ink)
                })),
        )
        .child(
            h_flex()
                .justify_between()
                .font_family(theme::MONO)
                .text_size(px(12.))
                .text_color(p.ink3)
                .child("0:00")
                .children(matched)
                .child(extract::mmss(len)),
        )
}

#[cfg(test)]
mod tests {
    // Not `super::*`: the gpui glob would shadow `#[test]`.
    use super::{
        Facts, Hit, Source, excerpt, human_size, location, marks, numbered, paragraphs, short_date,
        thumbnail, why, words,
    };

    #[test]
    fn previews_are_fitted_never_enlarged_and_bgra() {
        let dir = std::env::temp_dir().join(format!("wg-thumb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("red.png");
        image::RgbImage::from_pixel(200, 100, image::Rgb([255, 0, 0]))
            .save(&file)
            .unwrap();
        for (edge, fitted) in [(50, [50, 25]), (500, [200, 100])] {
            let picture = thumbnail(&file, edge).unwrap();
            let size = picture.size(0);
            assert_eq!([size.width.0, size.height.0], fitted);
            assert_eq!(picture.as_bytes(0).unwrap()[..4], [0, 0, 255, 255]);
        }
        let cover = super::thumbnail_cover(&file, 80, 60).unwrap();
        let cover_size = cover.size(0);
        assert_eq!([cover_size.width.0, cover_size.height.0], [80, 60]);
        assert_eq!(cover.as_bytes(0).unwrap()[..4], [0, 0, 255, 255]);
        assert!(thumbnail(&dir.join("gone.png"), 50).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
    use std::path::Path;

    fn hit(path: &str, loc: &str, text: &str) -> Hit {
        Hit {
            path: path.into(),
            loc: loc.into(),
            text: text.into(),
            score: 0.,
            mtime: 0,
            similar: Vec::new(),
            matches: Vec::new(),
        }
    }

    #[test]
    fn excerpt_centers_on_the_match_and_marks_words() {
        let text = format!(
            "{} The dentist invoice is due.  Pay the Dentist soon.",
            "filler ".repeat(100)
        );
        let q = words("dentist bill a");
        assert_eq!(q, ["dentist", "bill"]);
        let out = excerpt(&text, &q);
        assert!(out.starts_with("… "));
        let marked: Vec<&str> = marks(&out, &q).into_iter().map(|r| &out[r]).collect();
        assert_eq!(marked, ["dentist", "Dentist"]);
        assert!(!out.contains("  "), "prose whitespace is collapsed");
        assert_eq!(excerpt("héllo wörld", &words("xyz")), "héllo wörld");
        // Filler words and the middles of words are not evidence.
        let q = words("the art of it");
        assert_eq!(q, ["art"]);
        assert_eq!(marks("the start of an artful_art", &q), [16..19, 23..26]);
    }

    #[test]
    fn paragraphs_and_lines_center_on_the_first_query_word() {
        let text = "one\ntwo\n\nthree has the word\nfour";
        assert_eq!(
            paragraphs(text, &words("word")),
            [
                ("two".to_string(), false),
                ("three has the word".to_string(), true),
                ("four".to_string(), false)
            ]
        );
        assert!(paragraphs(text, &words("zzz")).iter().all(|(_, m)| *m));
        // Lines keep their numbers, from the passage's start unless the word is far down.
        let text = (0..40)
            .map(|i| if i == 20 { "needle" } else { "x" })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(numbered("a\nb", 18, &[])[0], (18, "a".to_string()));
        assert_eq!(numbered(&text, 100, &words("needle"))[0].0, 116);
    }

    #[test]
    fn why_says_what_matched() {
        let because = |source, path, loc, text, q| why(&source, &hit(path, loc, text), q);
        let meaning = Source::Meaning;
        assert_eq!(
            because(Source::Name, "/a/lamp.jpg", "", "lamp.jpg", "lamp"),
            "Name contains “lamp”"
        );
        assert_eq!(
            because(Source::Name, "/a/lamp.md", "L3", "a lamp", "lamp"),
            "Name and text contain “lamp”"
        );
        for (path, loc, text, said) in [
            (
                "/a.md",
                "L18",
                "the lamp",
                "Matched the words and the meaning",
            ),
            (
                "/a.md",
                "L18",
                "a beam",
                "Closest passage, no query word in it",
            ),
            (
                "/a.rs",
                "L18",
                "fn beam()",
                "Closest passage starts at line 18",
            ),
            ("/a.pdf", "p3", "the lamp", "Best match on page 3"),
            (
                "/lamp.jpg",
                "image",
                "lamp.jpg",
                "The picture matched by meaning",
            ),
            (
                "/a.jpg",
                "info",
                "Camera X",
                "Its details matched by meaning",
            ),
            (
                "/a.flac",
                "12:30",
                "a.flac",
                "Sound around 12:30 matched by meaning",
            ),
            (
                "/a.mp4",
                "00:40",
                "a.mp4",
                "Moment at 00:40 matched by meaning",
            ),
        ] {
            assert_eq!(
                because(meaning.clone(), path, loc, text, "lamp"),
                said,
                "{path} {loc}"
            );
        }
        let like = Source::Like("dusk.jpg".into());
        assert_eq!(
            because(like, "/b.jpg", "image", "b.jpg", ""),
            "Looks like dusk.jpg"
        );
    }

    #[test]
    fn locations_only_when_useful() {
        let at = |p: &str, loc: &str| location(Path::new(p), loc);
        assert_eq!(at("a.md", "L1"), None);
        assert_eq!(at("a.md", "L199").as_deref(), Some("L199"));
        assert_eq!(at("a.rs", "L1").as_deref(), Some("L1"));
        // Lines of extracted text aren't lines of the file.
        assert_eq!(at("a.html", "L12"), None);
        assert_eq!(at("a.pdf", "p3").as_deref(), Some("p. 3"));
        assert_eq!(at("a.mp4", "01:30").as_deref(), Some("01:30"));
        assert_eq!(at("a.pptx", "slide 4").as_deref(), Some("slide 4"));
        assert_eq!(at("a.jpg", "image"), None);
        assert_eq!(at("a.mp3", "info"), None);
    }

    #[test]
    fn dates_sizes_and_the_meta_line() {
        // Midday UTC, so the date is the same in any time zone.
        let now = 1_794_916_800; // 2026-11-17
        assert_eq!(short_date(1_772_539_200, now), "Mar 3");
        assert_eq!(short_date(1_741_003_200, now), "Mar 3, 2025");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(12_800), "12 KB");
        assert_eq!(human_size(2_200_000), "2.1 MB");
        let mut h = hit("/d/a.pdf", "p3", "");
        h.mtime = 1_772_539_200;
        let details = super::Details {
            size: Some(12_800),
            facts: Facts {
                pages: Some(12),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            super::meta(&h, Some(&details), now),
            "Mar 3 · page 3 of 12 · 12 KB"
        );
    }
}
