//! The design system, in one place for the launcher, the tray menu and the settings window:
//! solid surfaces (the launcher's frame is frosted glass), ink for selection and actions, one yellow marker for evidence, IBM Plex,
//! and no motion.

use std::borrow::Cow;
use std::time::Duration;

use gpui_kit::assets::{IconName, icon_assets};
use gpui_kit::component::input::CursorBlink;
use gpui_kit::component::progress::ProgressCircle;
use gpui_kit::component::{Icon, Theme, ThemeMode, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::config::{self, ThemeChoice};

pub const SANS: &str = "IBM Plex Sans";
pub const MONO: &str = "IBM Plex Mono";
/// Corner radius of surfaces; boxes use `RADIUS_BOX`; rows and controls use `RADIUS_ROW`.
pub const RADIUS: f32 = 12.;
pub const RADIUS_BOX: f32 = 8.;
pub const RADIUS_ROW: f32 = 6.;

/// Every colour drawn. All opaque.
#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    pub surface: Hsla,
    /// Preview pane, status header.
    pub well: Hsla,
    /// Scope chips, hover, segmented tracks.
    pub chip: Hsla,
    /// Dividers.
    pub line: Hsla,
    /// Surface and control borders.
    pub edge: Hsla,
    pub ink: Hsla,
    pub ink2: Hsla,
    pub ink3: Hsla,
    /// The selected row: the inverse of the surface.
    pub select: Hsla,
    pub select_ink: Hsla,
    pub select_ink2: Hsla,
    /// Evidence only; text on it is `marker_ink`.
    pub marker: Hsla,
    pub marker_ink: Hsla,
    pub warn: Hsla,
    pub warn_bg: Hsla,
    pub error: Hsla,
    pub error_bg: Hsla,
    /// Model found.
    pub ok: Hsla,
}

impl Global for Palette {}

impl Palette {
    fn new(dark: bool) -> Self {
        let pick = |light: u32, night: u32| Hsla::from(rgb(if dark { night } else { light }));
        Self {
            dark,
            surface: pick(0xffffff, 0x16181c),
            well: pick(0xf1f3f5, 0x1e2127),
            chip: pick(0xe7eaee, 0x2a2e36),
            line: pick(0xd9dde2, 0x2e323a),
            edge: pick(0xaab1bb, 0x3a3f49),
            ink: pick(0x15181d, 0xf1f3f5),
            ink2: pick(0x3d444f, 0xbcc3cd),
            ink3: pick(0x5c6470, 0x949ca8),
            select: pick(0x15181d, 0xedeff2),
            select_ink: pick(0xffffff, 0x15181d),
            select_ink2: pick(0xc3c9d2, 0x4a515c),
            marker: pick(0xffe066, 0xffd43b),
            marker_ink: pick(0x15181d, 0x15181d),
            warn: pick(0x7a4100, 0xffb454),
            warn_bg: pick(0xfff1dc, 0x33260f),
            error: pick(0x8c1d18, 0xff8a80),
            error_bg: pick(0xfdecea, 0x3a1d1b),
            ok: pick(0x1e6b3a, 0x6fd394),
        }
    }
}

/// The colours in use.
pub fn palette(cx: &App) -> Palette {
    *cx.global::<Palette>()
}

/// Loads the fonts and puts the configured theme on. After `gpui_kit::init`.
pub fn init(cx: &mut App) {
    let fonts: [&[u8]; 5] = [
        include_bytes!("../../../../assets/fonts/IBMPlexSans-Regular.otf"),
        include_bytes!("../../../../assets/fonts/IBMPlexSans-Medium.otf"),
        include_bytes!("../../../../assets/fonts/IBMPlexSans-SemiBold.otf"),
        include_bytes!("../../../../assets/fonts/IBMPlexMono-Regular.otf"),
        include_bytes!("../../../../assets/fonts/IBMPlexMono-Medium.otf"),
    ];
    if let Err(e) = cx
        .text_system()
        .add_fonts(fonts.map(Cow::Borrowed).to_vec())
    {
        eprintln!("where-gemma: IBM Plex not loaded: {e:#}");
    }
    apply(cx.window_appearance(), cx);
}

/// Keeps a new window on the configured theme, following the system's light or dark if asked.
pub fn follow(window: &mut Window, cx: &mut App) {
    apply(window.appearance(), cx);
    window
        .observe_window_appearance(|window, cx| apply(window.appearance(), cx))
        .detach();
}

fn is_dark(choice: ThemeChoice, system: WindowAppearance) -> bool {
    match choice {
        ThemeChoice::Dark => true,
        ThemeChoice::Light => false,
        ThemeChoice::System => matches!(
            system,
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        ),
    }
}

/// Puts the configured theme on, if it isn't already.
pub fn apply(system: WindowAppearance, cx: &mut App) {
    let dark = is_dark(config::get().theme(), system);
    if cx.try_global::<Palette>().is_some_and(|p| p.dark == dark) {
        return;
    }
    let p = Palette::new(dark);
    cx.set_global(p);
    let mode = if dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };
    Theme::change(mode, None, cx);
    Theme::update(cx, |t| style(t, p));
}

/// The kit's own components (inputs, buttons, switches, the window frame) in our colours.
fn style(t: &mut Theme, p: Palette) {
    t.font_family = SANS.into();
    t.mono_font_family = MONO.into();
    t.radius = px(RADIUS_ROW);
    t.radius_lg = px(RADIUS);
    t.window_radius = px(RADIUS);
    t.shadow = false;
    // An idle launcher draws nothing: the caret stops blinking, too.
    t.cursor_blink = CursorBlink::default().with_idle_timeout(Duration::from_secs(5));
    t.motion.duration_fast = Duration::ZERO;
    t.motion.duration_normal = Duration::ZERO;
    t.motion.duration_slow = Duration::ZERO;

    // Root's fill: translucent so the launcher's compositor blur shows; settings paints over it.
    t.background = p.surface.opacity(0.7);
    t.foreground = p.ink;
    t.border = p.line;
    t.window_border = p.edge;
    t.input = p.edge;
    t.ring = p.ink;
    t.caret = p.ink;
    t.selection = p.ink.alpha(0.2);
    t.link = p.ink;
    t.link_hover = p.ink;
    t.link_active = p.ink;
    t.muted = p.chip;
    t.muted_foreground = p.ink3;
    t.accent = p.chip;
    t.accent_foreground = p.ink;
    t.popover = p.surface;
    t.popover_foreground = p.ink;
    t.colors.list = p.surface;
    t.list_hover = p.chip;
    t.list_active = p.chip;
    t.group_box = p.well;
    t.group_box_foreground = p.ink;
    t.primary = p.ink;
    t.primary_hover = p.ink2;
    t.primary_active = p.ink2;
    t.primary_foreground = p.surface;
    t.button_primary = p.ink;
    t.button_primary_hover = p.ink2;
    t.button_primary_active = p.ink2;
    t.button_primary_foreground = p.surface;
    t.secondary = p.chip;
    t.secondary_hover = p.chip;
    t.secondary_active = p.line;
    t.secondary_foreground = p.ink;
    t.button = p.surface;
    t.button_hover = p.chip;
    t.button_active = p.line;
    t.button_foreground = p.ink;
    t.button_secondary = p.chip;
    t.button_secondary_hover = p.chip;
    t.button_secondary_active = p.line;
    t.button_secondary_foreground = p.ink;
    t.danger = p.error;
    t.warning = p.warn;
    t.progress_bar = p.ink;
    // The thumb takes the surface colour, so the off track must stand apart from it.
    t.switch = p.ink3;
    t.switch_thumb = p.surface;
    t.scrollbar_thumb = p.edge;
    t.scrollbar_thumb_hover = p.ink3;
}

/// A key the footer names.
pub fn keycap(key: impl Into<SharedString>, p: Palette) -> Div {
    div()
        .px_1p5()
        .rounded(px(4.))
        .border_1()
        .border_b_2()
        .border_color(p.line)
        // Solid, so the key still stands out on the launcher's glass.
        .bg(p.surface)
        .font_family(MONO)
        .font_weight(FontWeight::MEDIUM)
        .text_size(px(11.))
        .child(key.into())
}

/// A flat typed command prefix or filter token, distinct from a beveled `keycap`.
pub fn token_chip(text: impl Into<SharedString>, p: Palette) -> Div {
    div()
        .px_1p5()
        .rounded(px(4.))
        .bg(p.chip)
        .text_color(p.ink2)
        .font_family(MONO)
        .text_size(px(12.))
        .line_height(px(18.))
        .child(text.into())
}

/// The filled track of a segmented control; its children are `segment`s.
pub fn track(p: Palette) -> Div {
    h_flex()
        .gap_0p5()
        .p_0p5()
        .rounded(px(RADIUS_BOX))
        .bg(p.chip)
}

/// One choice of a segmented control, filled while `on`. The caller makes it focusable and says
/// what a click does; a click is also what Enter and Space give a focused one.
pub fn segment(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    on: bool,
    p: Palette,
) -> Stateful<Div> {
    // The ring has to stand out from the fill under it.
    let ring = if on { p.select_ink2 } else { p.ink };
    div()
        .id(id)
        .role(Role::Button)
        .aria_toggled(if on { Toggled::True } else { Toggled::False })
        .flex()
        .justify_center()
        .items_center()
        .h(px(30.))
        .rounded(px(RADIUS_ROW))
        .border_2()
        .border_color(transparent_black())
        .text_size(px(13.))
        .when(on, |s| {
            s.bg(p.select)
                .text_color(p.select_ink)
                .font_weight(FontWeight::SEMIBOLD)
        })
        .focus_visible(move |s| s.border_color(ring))
        .child(label.into())
}

/// A ring at `percent`. A new id per value: the ring jumps to it, where under one id it would
/// animate there frame by frame.
pub fn ring(percent: u8, size: f32, p: Palette) -> ProgressCircle {
    ProgressCircle::new(("indexing", u64::from(percent)))
        .value(f32::from(percent))
        .color(p.ink)
        .accessibility_label("Indexing progress")
        .size(px(size))
}

pub fn icon(name: IconName) -> Icon {
    Icon::new(name)
}

icon_assets!(
    Extra,
    [
        AppWindow,
        AudioLines,
        Ban,
        Bookmark,
        Calculator,
        Calendar,
        ChevronLeft,
        ChevronRight,
        CircleMinus,
        Clipboard,
        Clock,
        Command,
        Copy,
        Eraser,
        ExternalLink,
        EyeOff,
        FileCode,
        FileImage,
        Film,
        Folder,
        FolderGit,
        FolderOpen,
        Gauge,
        Globe,
        Layers,
        Lock,
        LogOut,
        Mail,
        Moon,
        Pause,
        Pin,
        PinOff,
        Play,
        Plug,
        Power,
        Puzzle,
        Quote,
        RotateCw,
        Search,
        Settings,
        Sparkles,
        Square,
        SunMoon,
        Tag,
        Terminal,
        Trash
    ]
);

/// The kit's bundled icons, plus the few more the results need.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        match Extra.load(path)? {
            Some(data) => Ok(Some(data)),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        gpui_kit::assets::Assets.list(path)
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: the gpui glob would shadow `#[test]`.
    use super::{Palette, ThemeChoice, WindowAppearance, is_dark};
    use gpui_kit::{Hsla, Rgba};

    #[test]
    fn dark_unless_light_or_a_light_system_is_asked_for() {
        use WindowAppearance::{Dark, Light};
        assert!(is_dark(ThemeChoice::Dark, Light));
        assert!(!is_dark(ThemeChoice::Light, Dark));
        assert!(is_dark(ThemeChoice::System, Dark));
        assert!(!is_dark(ThemeChoice::System, Light));
    }

    /// WCAG relative contrast.
    fn contrast(a: Hsla, b: Hsla) -> f32 {
        let lum = |c: Hsla| {
            let c = Rgba::from(c);
            let lin = |v: f32| {
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b)
        };
        let (a, b) = (lum(a), lum(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn text_reads_in_both_themes() {
        for p in [Palette::new(false), Palette::new(true)] {
            for (text, on) in [
                (p.ink, p.surface),
                (p.ink2, p.well),
                (p.ink3, p.surface),
                (p.ink3, p.well),
                (p.ink, p.chip),
                (p.select_ink, p.select),
                (p.select_ink2, p.select),
                (p.marker_ink, p.marker),
                (p.warn, p.warn_bg),
                (p.error, p.error_bg),
                (p.ok, p.surface),
                (p.warn, p.surface),
            ] {
                assert!(contrast(text, on) >= 4.5, "dark {}: {text:?}", p.dark);
            }
        }
    }

    #[test]
    fn bundled_icons_load_cleanly() {
        use super::{AssetSource as _, Assets, IconName};
        for icon in [
            IconName::Ban,
            IconName::Clipboard,
            IconName::Close,
            IconName::Copy,
            IconName::Eraser,
            IconName::ExternalLink,
            IconName::EyeOff,
            IconName::Folder,
            IconName::FolderOpen,
            IconName::Layers,
            IconName::Moon,
            IconName::Pause,
            IconName::Pin,
            IconName::PinOff,
            IconName::Play,
            IconName::Power,
            IconName::Quote,
            IconName::Search,
            IconName::Settings,
            IconName::Sparkles,
            IconName::Trash,
        ] {
            assert!(
                Assets.load(icon.path().as_ref()).unwrap().is_some(),
                "missing bundled asset for {icon:?}"
            );
        }
    }
}
