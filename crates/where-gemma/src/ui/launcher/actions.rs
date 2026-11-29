//! Per-result action palette (`Ctrl+K`) and index-exclusion helpers.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use where_gemma_plugin::Action;

use super::{FOOT_H, Launcher};
use crate::app::Core;
use crate::clipboard::{ClipHit, ClipKind};
use crate::config::{self, Settings};
use crate::desktop::apps::{App as Program, Kind};
use crate::index::store::Hit;
use crate::plugins::PluginHit;
use crate::ui::preview;
use crate::ui::theme::{self, RADIUS_BOX, RADIUS_ROW, palette};

#[derive(Clone, Debug)]
pub(super) enum MenuOp {
    OpenFile {
        path: PathBuf,
        loc: String,
    },
    RevealFile(PathBuf),
    CopyImage(PathBuf),
    CopyFile(PathBuf),
    CopyText(String),
    FindSimilar(PathBuf),
    ExcludePath(PathBuf),
    LaunchApp(Arc<Program>),
    PluginAction {
        plugin_id: String,
        item_id: String,
        secondary: bool,
        action: Action,
    },
    CopyClip(ClipHit),
    TogglePinClip(i64),
    DeleteClip(i64),
    ClearClips,
    /// Pins the query, or unpins it.
    ToggleSaved(String),
}

impl MenuOp {
    /// Uses a result, as opposed to managing it: what makes its query worth recalling.
    pub(super) fn activates(&self) -> bool {
        !matches!(
            self,
            Self::FindSimilar(_)
                | Self::ExcludePath(_)
                | Self::TogglePinClip(_)
                | Self::DeleteClip(_)
                | Self::ClearClips
                | Self::ToggleSaved(_)
        )
    }
}

#[derive(Clone, Debug)]
pub(super) struct MenuItem {
    pub(super) label: String,
    pub(super) hint: &'static str,
    pub(super) icon: IconName,
    pub(super) op: MenuOp,
    pub(super) sep_before: bool,
    pub(super) muted: bool,
}

impl MenuItem {
    fn new(label: impl Into<String>, hint: &'static str, icon: IconName, op: MenuOp) -> Self {
        Self {
            label: label.into(),
            hint,
            icon,
            op,
            sep_before: false,
            muted: false,
        }
    }

    fn sep(mut self) -> Self {
        self.sep_before = true;
        self
    }

    fn muted(mut self) -> Self {
        self.muted = true;
        self
    }
}

#[derive(Clone, Debug)]
pub(super) struct ActionMenu {
    pub(super) title: String,
    pub(super) subtitle: String,
    pub(super) items: Vec<MenuItem>,
    pub(super) selected: usize,
}

pub(super) fn build_file_actions(
    hit: &Hit,
    open_verb: String,
    model_missing: bool,
    roots: &[PathBuf],
) -> Vec<MenuItem> {
    let is_image = preview::kind(&hit.path) == preview::Kind::Image;
    let mut items = vec![
        MenuItem::new(
            open_verb,
            "↵",
            IconName::ExternalLink,
            MenuOp::OpenFile {
                path: hit.path.clone(),
                loc: hit.loc.clone(),
            },
        ),
        MenuItem::new(
            "Show in folder",
            "Ctrl ↵",
            IconName::FolderOpen,
            MenuOp::RevealFile(hit.path.clone()),
        ),
    ];
    if is_image {
        items.push(
            MenuItem::new(
                "Copy image",
                "Ctrl C",
                IconName::Copy,
                MenuOp::CopyImage(hit.path.clone()),
            )
            .sep(),
        );
    }
    let copy_file = MenuItem::new(
        "Copy file",
        if is_image { "" } else { "Ctrl C" },
        IconName::Copy,
        MenuOp::CopyFile(hit.path.clone()),
    );
    items.push(if is_image { copy_file } else { copy_file.sep() });
    if let Some(passage) = preview::passage(hit).filter(|t| !t.trim().is_empty()) {
        items.push(MenuItem::new(
            "Copy matched passage",
            "",
            IconName::Quote,
            MenuOp::CopyText(passage.to_string()),
        ));
    }
    items.push(MenuItem::new(
        "Copy path",
        "Ctrl Shift C",
        IconName::Clipboard,
        MenuOp::CopyText(hit.path.to_string_lossy().into_owned()),
    ));
    if !model_missing {
        items.push(
            MenuItem::new(
                "Find similar files",
                "Tab",
                IconName::Sparkles,
                MenuOp::FindSimilar(hit.path.clone()),
            )
            .sep(),
        );
    }
    items.push(
        MenuItem::new(
            "Exclude file from index",
            "",
            IconName::EyeOff,
            MenuOp::ExcludePath(hit.path.clone()),
        )
        .sep()
        .muted(),
    );
    if let Some(parent) = hit.path.parent()
        && can_exclude_folder(parent, roots)
    {
        let name = preview::file_name(parent);
        items.push(
            MenuItem::new(
                format!("Exclude “{name}” from index"),
                "",
                IconName::Ban,
                MenuOp::ExcludePath(parent.to_path_buf()),
            )
            .muted(),
        );
    }
    items
}

pub(super) fn build_plugin_actions(hit: &PluginHit) -> Vec<MenuItem> {
    let primary_verb = if hit.item.verb.is_empty() {
        hit.item.action.default_verb().to_string()
    } else {
        hit.item.verb.clone()
    };
    let mut has_copy = matches!(hit.item.action, Action::Copy { .. });
    let mut items = vec![MenuItem::new(
        primary_verb,
        "↵",
        action_icon(&hit.item.action),
        MenuOp::PluginAction {
            plugin_id: hit.plugin_id.clone(),
            item_id: hit.item.id.clone(),
            secondary: false,
            action: hit.item.action.clone(),
        },
    )];
    if let Some(sec) = &hit.item.secondary {
        has_copy |= matches!(sec.action, Action::Copy { .. });
        items.push(MenuItem::new(
            sec.verb.clone(),
            "Ctrl ↵",
            action_icon(&sec.action),
            MenuOp::PluginAction {
                plugin_id: hit.plugin_id.clone(),
                item_id: hit.item.id.clone(),
                secondary: true,
                action: sec.action.clone(),
            },
        ));
    }
    for ex in &hit.item.extra_actions {
        has_copy |= matches!(ex.action, Action::Copy { .. });
        items.push(MenuItem::new(
            ex.verb.clone(),
            "",
            action_icon(&ex.action),
            MenuOp::PluginAction {
                plugin_id: hit.plugin_id.clone(),
                item_id: hit.item.id.clone(),
                secondary: false,
                action: ex.action.clone(),
            },
        ));
    }
    if !has_copy {
        let text = match &hit.item.action {
            Action::Copy { text } => text.clone(),
            Action::Open { target } => target.clone(),
            Action::Launch { cwd: Some(dir), .. } => dir.clone(),
            Action::Launch { argv, .. } => argv.join(" "),
            Action::Callback => hit.item.title.clone(),
        };
        items.push(
            MenuItem::new(
                "Copy result",
                "Ctrl C",
                IconName::Clipboard,
                MenuOp::CopyText(text),
            )
            .sep(),
        );
    }
    items
}

pub(super) fn build_app_actions(app: &Arc<Program>) -> Vec<MenuItem> {
    let mut items = vec![MenuItem::new(
        app.verb(),
        "↵",
        IconName::ExternalLink,
        MenuOp::LaunchApp(app.clone()),
    )];
    // A session action has no file.
    if app.kind != Kind::Session {
        items.push(
            MenuItem::new(
                "Copy desktop file path",
                "Ctrl C",
                IconName::Clipboard,
                MenuOp::CopyText(app.file.to_string_lossy().into_owned()),
            )
            .sep(),
        );
    }
    items
}

pub(super) fn build_clipboard_actions(clip: &ClipHit, model_missing: bool) -> Vec<MenuItem> {
    let mut items = vec![
        MenuItem::new(
            "Copy to clipboard",
            "↵",
            IconName::Copy,
            MenuOp::CopyClip(clip.clone()),
        ),
        MenuItem::new(
            if clip.pinned { "Unpin" } else { "Pin" },
            "Ctrl ↵",
            if clip.pinned {
                IconName::PinOff
            } else {
                IconName::Pin
            },
            MenuOp::TogglePinClip(clip.id),
        ),
    ];
    if clip.kind == ClipKind::Image
        && !model_missing
        && let Some(path) = &clip.image_path
    {
        items.push(
            MenuItem::new(
                "Find similar files",
                "Tab",
                IconName::Sparkles,
                MenuOp::FindSimilar(path.clone()),
            )
            .sep(),
        );
    }
    items.push(
        MenuItem::new(
            "Delete entry",
            "",
            IconName::Trash,
            MenuOp::DeleteClip(clip.id),
        )
        .sep()
        .muted(),
    );
    items.push(
        MenuItem::new(
            "Clear unpinned history",
            "",
            IconName::Eraser,
            MenuOp::ClearClips,
        )
        .muted(),
    );
    items
}

pub(super) fn pin_search(query: String, pinned: bool) -> MenuItem {
    MenuItem::new(
        if pinned { "Unpin search" } else { "Pin search" },
        "",
        if pinned {
            IconName::PinOff
        } else {
            IconName::Pin
        },
        MenuOp::ToggleSaved(query),
    )
}

fn action_icon(action: &Action) -> IconName {
    match action {
        Action::Copy { .. } => IconName::Copy,
        Action::Open { .. } => IconName::FolderOpen,
        Action::Launch { .. } => IconName::ExternalLink,
        Action::Callback => IconName::Command,
    }
}

pub(super) fn can_exclude_folder(parent: &Path, roots: &[PathBuf]) -> bool {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty());
    if parent.parent().is_none() || home.as_deref() == Some(parent) {
        return false;
    }
    roots.iter().any(|r| parent != r && parent.starts_with(r))
}

/// Escapes gitignore glob metacharacters in an absolute path so `ignore` matches it literally.
pub(super) fn exclude_pattern(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '\\' | '*' | '?' | '[' | ']') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub(super) fn exclude_from_index(core: &Core, path: &Path) -> anyhow::Result<()> {
    let pattern = exclude_pattern(path);
    let old = config::read()?;
    if !old.exclude.contains(&pattern) {
        let mut exclude = old.exclude.clone();
        exclude.push(pattern);
        let new = Settings {
            exclude,
            ..old.clone()
        };
        config::check(&old, &new).map_err(|(_, e)| e)?;
        config::write(&old, &new)?;
        config::reload();
    }
    let conn = core.store.conn()?;
    core.store.remove(&conn, path)?;
    core.control.reload();
    Ok(())
}

impl Launcher {
    pub(super) fn actions_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.actions_menu.as_ref()?;
        let p = palette(cx);
        let backdrop = div()
            .id("actions-backdrop")
            .absolute()
            .inset_0()
            .on_click(cx.listener(|this, _, _, cx| {
                this.actions_menu = None;
                cx.notify();
            }))
            .child(
                v_flex()
                    .id("actions-menu")
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .absolute()
                    .right_3()
                    .bottom(px(FOOT_H + 8.))
                    .w(px(296.))
                    .p_1p5()
                    .gap_0p5()
                    .rounded(px(RADIUS_BOX))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.edge)
                    .when(!menu.title.is_empty(), |box_el| {
                        box_el.child(
                            v_flex()
                                .px_2p5()
                                .py_1p5()
                                .mb_1()
                                .border_b_1()
                                .border_color(p.line)
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.ink)
                                        .child(menu.title.clone()),
                                )
                                .when(!menu.subtitle.is_empty(), |hdr| {
                                    hdr.child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(p.ink3)
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis_middle()
                                            .child(menu.subtitle.clone()),
                                    )
                                }),
                        )
                    })
                    .children(menu.items.iter().enumerate().flat_map(|(ix, item)| {
                        let selected = ix == menu.selected;
                        let meta = if selected { p.select_ink2 } else { p.ink3 };
                        let glyph = match (selected, item.muted) {
                            (true, _) => p.select_ink,
                            (false, true) => p.ink3,
                            (false, false) => p.ink2,
                        };
                        let sep = (item.sep_before && ix > 0)
                            .then(|| div().h(px(1.)).mx_2().my_1().bg(p.line).into_any_element());
                        let row = h_flex()
                            .id(("menu-item", ix))
                            .role(Role::ListBoxOption)
                            .aria_selected(selected)
                            .h(px(34.))
                            .px_2p5()
                            .gap_2p5()
                            .items_center()
                            .rounded(px(RADIUS_ROW - 1.))
                            .when(selected, |row| row.bg(p.select).text_color(p.select_ink))
                            .when(!selected, |row| row.hover(|row| row.bg(p.chip)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.run_action_menu(Some(ix), window, cx);
                            }))
                            .child(
                                theme::icon(item.icon)
                                    .size(px(15.))
                                    .flex_none()
                                    .text_color(glyph),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(13.))
                                    .when(!selected && item.muted, |d| d.text_color(p.ink2))
                                    .child(item.label.clone()),
                            )
                            .when(!item.hint.is_empty(), |row| {
                                row.child(
                                    div()
                                        .flex_none()
                                        .text_color(meta)
                                        .child(theme::keycap(item.hint, p)),
                                )
                            });
                        sep.into_iter()
                            .chain(std::iter::once(row.into_any_element()))
                    })),
            );
        Some(backdrop.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use ignore::gitignore::GitignoreBuilder;
    use where_gemma_plugin::{Action, Item, SecondaryAction};

    use super::{
        MenuOp, build_file_actions, build_plugin_actions, can_exclude_folder, exclude_pattern,
    };
    use crate::desktop::apps::App as Program;
    use crate::index::store::Hit;
    use crate::plugins::PluginHit;

    fn sample_hit(path: &str, text: &str) -> Hit {
        Hit {
            path: path.into(),
            loc: "p2".into(),
            text: text.into(),
            score: 0.9,
            mtime: 100,
            similar: Vec::new(),
            matches: Vec::new(),
        }
    }

    #[test]
    fn file_actions_include_passage_and_safe_folder_exclusions() {
        let roots = [PathBuf::from("/home/u/Documents")];
        let hit = sample_hit("/home/u/Documents/Taxes/2025.pdf", "Tax balance due");
        let items = build_file_actions(&hit, "Open at page 2".into(), false, &roots);
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Open at page 2",
                "Show in folder",
                "Copy file",
                "Copy matched passage",
                "Copy path",
                "Find similar files",
                "Exclude file from index",
                "Exclude “Taxes” from index",
            ]
        );

        // Files sitting directly under an indexed root do not offer excluding the root itself.
        let top = sample_hit("/home/u/Documents/note.md", "hello");
        let top_items = build_file_actions(&top, "Open".into(), true, &roots);
        assert!(!top_items.iter().any(|i| i.label.contains("Documents")));
        assert!(!top_items.iter().any(|i| i.label == "Find similar files"));

        // Images expose Copy image in addition to Copy file.
        let img = sample_hit("/home/u/Documents/Taxes/pic.png", "pic.png");
        let img_items = build_file_actions(&img, "Open".into(), false, &roots);
        assert!(img_items.iter().any(|i| i.label == "Copy image"));
        assert!(img_items.iter().any(|i| i.label == "Copy file"));
        assert!(!img_items.iter().any(|i| i.label == "Copy matched passage"));
    }

    #[test]
    fn plugin_actions_include_primary_secondary_and_extra_actions() {
        let ph = PluginHit {
            plugin_id: "repo".into(),
            plugin_name: "Repositories".into(),
            key: "plugin://repo/x".into(),
            item: Item {
                id: "/home/u/code/app".into(),
                title: "app".into(),
                subtitle: "main".into(),
                icon: "folder-git".into(),
                verb: "Open in Zed".into(),
                priority: 100,
                preview: None,
                action: Action::Launch {
                    argv: vec!["zed".into(), "/home/u/code/app".into()],
                    cwd: Some("/home/u/code/app".into()),
                },
                secondary: Some(SecondaryAction {
                    verb: "Open in terminal".into(),
                    action: Action::Launch {
                        argv: vec!["konsole".into()],
                        cwd: Some("/home/u/code/app".into()),
                    },
                }),
                extra_actions: vec![SecondaryAction {
                    verb: "Copy path".into(),
                    action: Action::Copy {
                        text: "/home/u/code/app".into(),
                    },
                }],
            },
        };
        let items = build_plugin_actions(&ph);
        assert_eq!(
            items.iter().map(|i| i.label.as_str()).collect::<Vec<_>>(),
            ["Open in Zed", "Open in terminal", "Copy path"]
        );

        let app = Arc::new({
            let mut app = Program::default();
            app.file = "/usr/share/applications/zed.desktop".into();
            app
        });
        assert_eq!(super::build_app_actions(&app).len(), 2);
        assert!(matches!(items[0].op, MenuOp::PluginAction { .. }));
    }

    #[test]
    fn exclude_pattern_escapes_globs_for_exact_matching() {
        let special = Path::new("/home/u/Docs/Draft [1]*?.pdf");
        let sibling = Path::new("/home/u/Docs/Draft 1abc.pdf");
        let pat = exclude_pattern(special);
        let mut builder = GitignoreBuilder::new("/");
        builder.add_line(None, &pat).unwrap();
        let gi = builder.build().unwrap();
        assert!(gi.matched_path_or_any_parents(special, false).is_ignore());
        assert!(!gi.matched_path_or_any_parents(sibling, false).is_ignore());
        assert!(!can_exclude_folder(
            Path::new("/home/u/Docs"),
            &[PathBuf::from("/home/u/Docs")]
        ));
        assert!(can_exclude_folder(
            Path::new("/home/u/Docs/Sub"),
            &[PathBuf::from("/home/u/Docs")]
        ));
    }

    #[test]
    fn clipboard_actions_cover_copy_pin_similar_delete_and_clear() {
        let text_clip = super::ClipHit {
            id: 1,
            key: "clip://1".into(),
            kind: super::ClipKind::Text,
            text: "hello".into(),
            image_path: None,
            dims: None,
            byte_len: 5,
            copied_at: 10,
            pinned: false,
            score: 0.0,
        };
        let labels: Vec<String> = super::build_clipboard_actions(&text_clip, false)
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert_eq!(
            labels,
            [
                "Copy to clipboard",
                "Pin",
                "Delete entry",
                "Clear unpinned history"
            ]
        );

        let img_clip = super::ClipHit {
            id: 2,
            key: "clip://2".into(),
            kind: super::ClipKind::Image,
            text: String::new(),
            image_path: Some("/tmp/x.png".into()),
            dims: Some((10, 10)),
            byte_len: 50,
            copied_at: 20,
            pinned: true,
            score: 0.0,
        };
        let img_labels: Vec<String> = super::build_clipboard_actions(&img_clip, false)
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert_eq!(
            img_labels,
            [
                "Copy to clipboard",
                "Unpin",
                "Find similar files",
                "Delete entry",
                "Clear unpinned history"
            ]
        );
    }
}
