//! Discoverable command and filter palette triggered by a leading `/` or mid-query `/`.

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use std::time::Duration;

use super::{Chip, LIST_W, Launcher, ROW_H};
use crate::config::{self, Config, Effort, ThemeChoice};
use crate::index::filter;
use crate::index::store::{FilterFacets, Scope};
use crate::plugins::PluginInfo;
use crate::ui::launcher::draw::band;
use crate::ui::menu::effort_label;
use crate::ui::settings_window;
use crate::ui::theme::{self, Palette, RADIUS_ROW, palette};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CommandGroup {
    Saved,
    Scope,
    Filter,
    Plugin,
    Action,
    Suggestion,
}

impl CommandGroup {
    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Saved => "Saved searches",
            Self::Scope => "Scopes",
            Self::Filter => "Filters",
            Self::Plugin => "Plugins",
            Self::Action => "Actions",
            Self::Suggestion => "Suggestions",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CommandAction {
    Scope(Scope),
    Plugin {
        id: String,
        name: String,
        prefix: String,
    },
    Filter(String),
    /// A pinned query, put back in the field.
    Saved(String),
    /// Does something: the command's name in `config::triggers::COMMANDS`.
    Act(&'static str),
}

/// What an action does, its argument read.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Act {
    /// At a place in `settings_window::TABS`, or where it was.
    Settings(Option<usize>),
    Pause,
    Resume,
    Snooze(Duration),
    Mode(Effort),
    Theme(ThemeChoice),
    Quit,
}

/// How each command of `config::triggers::COMMANDS` looks: icon, title and a line on what it
/// does.
pub(crate) const LOOKS: [(&str, IconName, &str, &str); 15] = [
    (
        "code",
        IconName::FileCode,
        "Code",
        "Search source files & git repos",
    ),
    (
        "images",
        IconName::FileImage,
        "Images",
        "Search photos & screenshots in a grid",
    ),
    (
        "audio",
        IconName::AudioLines,
        "Audio",
        "Search music & voice recordings",
    ),
    (
        "video",
        IconName::Film,
        "Video",
        "Search video clips & keyframes",
    ),
    (
        "programs",
        IconName::AppWindow,
        "Programs",
        "Browse & launch installed apps",
    ),
    (
        "clipboard",
        IconName::Clipboard,
        "Clipboard",
        "Search copied text & screenshots",
    ),
    (
        "recent",
        IconName::Clock,
        "Recent files",
        "Lately opened or modified files",
    ),
    (
        "windows",
        IconName::AppWindow,
        "Windows",
        "Switch to an open window",
    ),
    (
        "settings",
        IconName::Settings,
        "Settings",
        "Open the settings window",
    ),
    (
        "pause",
        IconName::Pause,
        "Pause indexing",
        "Stop indexing until you resume",
    ),
    (
        "resume",
        IconName::Play,
        "Resume indexing",
        "End a pause or snooze",
    ),
    (
        "snooze",
        IconName::Moon,
        "Snooze indexing",
        "Pause indexing for a while",
    ),
    (
        "mode",
        IconName::Gauge,
        "Indexing effort",
        "How hard indexing works the machine",
    ),
    (
        "theme",
        IconName::SunMoon,
        "Theme",
        "Dark, light or the desktop's",
    ),
    ("quit", IconName::Power, "Quit", "Quit where-gemma"),
];

/// `arg` as action `name`'s argument, forgiving case and spaces; `None` for one it doesn't take.
pub(super) fn parse_act(name: &str, arg: &str) -> Option<Act> {
    let arg: String = arg.split_whitespace().collect::<String>().to_lowercase();
    let named = |n: &str| !arg.is_empty() && n.to_lowercase().starts_with(&arg);
    match name {
        "settings" if arg.is_empty() => Some(Act::Settings(None)),
        "settings" => settings_window::TABS
            .iter()
            .position(|t| named(t))
            .map(|t| Act::Settings(Some(t))),
        "pause" if arg.is_empty() => Some(Act::Pause),
        "resume" if arg.is_empty() => Some(Act::Resume),
        "snooze" => snooze(&arg).map(Act::Snooze),
        "mode" => Effort::ALL
            .into_iter()
            .find(|e| named(e.name()))
            .map(Act::Mode),
        "theme" => ThemeChoice::ALL
            .into_iter()
            .find(|t| named(t.name()))
            .map(Act::Theme),
        "quit" if arg.is_empty() => Some(Act::Quit),
        _ => None,
    }
}

/// "30m", "2h", "90min": up to a day. Nothing is an hour.
fn snooze(arg: &str) -> Option<Duration> {
    if arg.is_empty() {
        return Some(Duration::from_secs(60 * 60));
    }
    let digits = arg.find(|c: char| !c.is_ascii_digit()).unwrap_or(arg.len());
    let n: u64 = arg[..digits].parse().ok()?;
    let minutes = match &arg[digits..] {
        "m" | "min" | "mins" | "minute" | "minutes" => n,
        "h" | "hr" | "hrs" | "hour" | "hours" => n.checked_mul(60)?,
        _ => return None,
    };
    (1..=24 * 60)
        .contains(&minutes)
        .then(|| Duration::from_secs(minutes * 60))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Command {
    pub(super) id: String,
    pub(super) group: CommandGroup,
    pub(super) title: String,
    pub(super) prefix: String,
    pub(super) aliases: Vec<String>,
    pub(super) summary: String,
    pub(super) detail: String,
    pub(super) examples: Vec<(String, String)>,
    pub(super) icon: IconName,
    pub(super) action: CommandAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PaletteMode {
    Leading,
    Trailing { prefix_end: usize },
    FilterValue { token_start: usize },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PaletteState {
    pub(super) mode: PaletteMode,
    pub(super) filter_text: String,
    pub(super) commands: Vec<Command>,
}

const LAST_PRESETS: [(&str, &str); 8] = [
    ("1h", "Modified in the last hour"),
    ("24h", "Modified in the last 24 hours"),
    ("3d", "Modified in the last 3 days"),
    ("7d", "Modified in the last 7 days"),
    ("14d", "Modified in the last 2 weeks"),
    ("30d", "Modified in the last 30 days"),
    ("90d", "Modified in the last 3 months"),
    ("1y", "Modified in the last year"),
];

/// Returns `Some(PaletteState)` when the launcher input is in command/autofill mode:
/// - Leading `:` (before whitespace) shows scopes, filters, and plugins (even with 0 matches, so `:zzz` won't search).
/// - Trailing `:` after whitespace suggests filters (`:la` -> `last:`), falling through when none match.
/// - Trailing active filter (`ext:`, `in:`, `-ext:`, `-in:`, `last:`) suggests matching values.
pub(super) fn match_palette(
    input: &str,
    scope: Option<&Chip>,
    plugins: &[PluginInfo],
    facets: &FilterFacets,
    was_value_palette: bool,
    effort: Option<Effort>,
) -> Option<PaletteState> {
    let trimmed = input.trim_start();
    // An action's trigger and its argument: the action alone, so Enter never searches.
    if trimmed.starts_with(':')
        && let Some((token, arg)) = trimmed.split_once(char::is_whitespace)
        && let Some(mut cmd) = catalog(plugins, false, effort).into_iter().find(|c| {
            c.group == CommandGroup::Action
                && (c.prefix == token || c.aliases.iter().any(|a| a == token))
        })
        && let CommandAction::Act(name) = cmd.action
    {
        let arg = arg.trim();
        if !arg.is_empty() && parse_act(name, arg).is_none() {
            cmd.summary = format!("No “{arg}”: pick an example");
        }
        return Some(PaletteState {
            mode: PaletteMode::Leading,
            filter_text: trimmed.to_lowercase(),
            commands: vec![cmd],
        });
    }
    if let Some(rest) = trimmed.strip_prefix(':')
        && !rest.contains(char::is_whitespace)
    {
        let q = rest.to_lowercase();
        let filters_first =
            matches!(scope, Some(Chip::Only(s)) if !matches!(s, Scope::Programs | Scope::Windows));
        let all = catalog(plugins, filters_first, effort);
        let commands = filter_commands(all, &q, false, filters_first);
        return Some(PaletteState {
            mode: PaletteMode::Leading,
            filter_text: q,
            commands,
        });
    }

    let allow_trailing = match scope {
        None => true,
        Some(Chip::Only(s)) => !matches!(s, Scope::Programs | Scope::Windows),
        Some(Chip::Plugin { .. } | Chip::Similar(_) | Chip::SimilarImage { .. }) => false,
    };
    if !allow_trailing {
        return None;
    }

    let (token_start, tail) = trailing_token(input);
    if let Some(after) = tail.strip_prefix(':') {
        let q = after.to_lowercase();
        let all = catalog(plugins, true, effort);
        let commands = filter_commands(all, &q, true, true);
        if commands.is_empty() {
            return None;
        }
        return Some(PaletteState {
            mode: PaletteMode::Trailing {
                prefix_end: token_start,
            },
            filter_text: q,
            commands,
        });
    }

    let clipboard = matches!(scope, Some(Chip::Only(Scope::Clipboard)));
    match_filter_value(token_start, tail, facets, clipboard, was_value_palette)
}

/// Returns `(token_start, tail)` for the trailing token under the caret (assuming end of input).
/// Returns `(input.len(), "")` if the input ends with whitespace outside quotes.
fn trailing_token(input: &str) -> (usize, &str) {
    let mut start = 0;
    let mut in_token = false;
    let mut quoted = false;
    for (idx, ch) in input.char_indices() {
        if ch == '"' {
            if !in_token {
                start = idx;
                in_token = true;
            }
            quoted = !quoted;
        } else if ch.is_whitespace() && !quoted {
            in_token = false;
            start = idx + ch.len_utf8();
        } else if !in_token {
            start = idx;
            in_token = true;
        }
    }
    if in_token {
        (start, &input[start..])
    } else {
        (input.len(), "")
    }
}

fn match_filter_value(
    token_start: usize,
    tail: &str,
    facets: &FilterFacets,
    clipboard: bool,
    was_value_palette: bool,
) -> Option<PaletteState> {
    let (raw_key, rest) = tail.split_once(':')?;
    let neg = raw_key.starts_with('-');
    let bare = raw_key.strip_prefix('-').unwrap_or(raw_key);
    let key_lower = bare.to_ascii_lowercase();

    if matches!(key_lower.as_str(), "ext" | "type") {
        let (prev_list, raw_partial) = match rest.rsplit_once(',') {
            Some((prev, part)) => (format!("{prev},"), part),
            None => (String::new(), rest),
        };
        let partial = raw_partial.trim_start_matches('.').to_lowercase();
        if !partial.is_empty() && !was_value_palette {
            return None;
        }
        let already: Vec<String> = prev_list
            .split(',')
            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|e| !e.is_empty())
            .collect();
        let clip_types = [
            ("image", "Copied screenshots & images"),
            ("text", "Copied text"),
        ];
        let mut ranked: Vec<(u8, usize, &str, String)> = if clipboard {
            clip_types
                .iter()
                .enumerate()
                .filter(|(_, (ext, _))| !already.iter().any(|a| a == ext))
                .filter_map(|(i, (ext, desc))| {
                    let tier = if partial.is_empty() || ext.starts_with(&partial) {
                        0
                    } else if ext.contains(&partial) {
                        1
                    } else {
                        return None;
                    };
                    Some((tier, i, *ext, (*desc).to_string()))
                })
                .collect()
        } else {
            facets
                .exts
                .iter()
                .enumerate()
                .filter(|(_, (ext, _))| !already.contains(ext))
                .filter_map(|(i, (ext, count))| {
                    let tier = if partial.is_empty() || ext.starts_with(&partial) {
                        0
                    } else if ext.contains(&partial) {
                        1
                    } else {
                        return None;
                    };
                    Some((tier, i, ext.as_str(), format!("{count} indexed files")))
                })
                .collect()
        };
        ranked.sort_by_key(|(tier, i, _, _)| (*tier, *i));
        let exact_sole = ranked.len() == 1 && !partial.is_empty() && ranked[0].2 == partial;
        if ranked.is_empty() || exact_sole {
            return None;
        }
        let commands = ranked
            .into_iter()
            .take(15)
            .map(|(_, _, ext, summary)| {
                let token = format!("{raw_key}:{prev_list}{ext}");
                let icon = if clipboard && ext == "image" {
                    IconName::FileImage
                } else if clipboard {
                    IconName::FileText
                } else {
                    IconName::Tag
                };
                Command {
                    id: format!("val:{token}"),
                    group: CommandGroup::Suggestion,
                    title: if clipboard {
                        ext.to_string()
                    } else {
                        format!(".{ext}")
                    },
                    prefix: token.clone(),
                    aliases: Vec::new(),
                    summary,
                    detail: if clipboard {
                        format!("Prefill {token} to filter clipboard history.")
                    } else {
                        format!(
                            "Prefill {token} (comma-separate values like ext:pdf,md to match multiple types)."
                        )
                    },
                    examples: Vec::new(),
                    icon,
                    action: CommandAction::Filter(format!("{token} ")),
                }
            })
            .collect();
        return Some(PaletteState {
            mode: PaletteMode::FilterValue { token_start },
            filter_text: partial,
            commands,
        });
    }

    if !clipboard && key_lower == "in" {
        if rest.starts_with('"') && rest.len() > 1 && rest.ends_with('"') {
            return None;
        }
        let partial = rest.strip_prefix('"').unwrap_or(rest).to_lowercase();
        if !partial.is_empty() && !was_value_palette {
            return None;
        }
        let mut ranked: Vec<(u8, usize, &str, usize)> = facets
            .folders
            .iter()
            .enumerate()
            .filter_map(|(i, (folder, count))| {
                let lower = folder.to_lowercase();
                let leaf = lower.rsplit('/').next().unwrap_or(&lower);
                let tier = if partial.is_empty()
                    || lower.starts_with(&partial)
                    || leaf.starts_with(&partial)
                {
                    0
                } else if lower.contains(&partial) {
                    1
                } else {
                    return None;
                };
                Some((tier, i, folder.as_str(), *count))
            })
            .collect();
        ranked.sort_by_key(|(tier, i, _, _)| (*tier, *i));
        let exact_sole =
            ranked.len() == 1 && !partial.is_empty() && ranked[0].2.to_lowercase() == partial;
        if ranked.is_empty() || exact_sole {
            return None;
        }
        let commands = ranked
            .into_iter()
            .take(15)
            .map(|(_, _, folder, count)| {
                let formatted = if folder.contains(char::is_whitespace) {
                    format!("\"{folder}\"")
                } else {
                    folder.to_string()
                };
                let token = format!("{raw_key}:{formatted}");
                Command {
                    id: format!("val:{token}"),
                    group: CommandGroup::Suggestion,
                    title: folder.to_string(),
                    prefix: String::new(),
                    aliases: Vec::new(),
                    summary: format!("{count} indexed files"),
                    detail: format!(
                        "{} files inside {folder}.",
                        if neg { "Exclude" } else { "Limit to" }
                    ),
                    examples: Vec::new(),
                    icon: if neg { IconName::Ban } else { IconName::Folder },
                    action: CommandAction::Filter(format!("{token} ")),
                }
            })
            .collect();
        return Some(PaletteState {
            mode: PaletteMode::FilterValue { token_start },
            filter_text: partial,
            commands,
        });
    }

    if !neg && key_lower == "last" {
        let partial = rest.to_lowercase();
        if !partial.is_empty() && (!was_value_palette || filter::is_valid_last(&partial)) {
            return None;
        }
        let commands: Vec<Command> = LAST_PRESETS
            .iter()
            .filter(|(preset, desc)| {
                partial.is_empty()
                    || preset.starts_with(&partial)
                    || desc.to_lowercase().contains(&partial)
            })
            .map(|(preset, desc)| {
                let token = format!("last:{preset}");
                Command {
                    id: format!("val:{token}"),
                    group: CommandGroup::Suggestion,
                    title: token.clone(),
                    prefix: String::new(),
                    aliases: Vec::new(),
                    summary: (*desc).to_string(),
                    detail: format!("{desc} (units: h, d, w, m, y)."),
                    examples: Vec::new(),
                    icon: IconName::Clock,
                    action: CommandAction::Filter(format!("{token} ")),
                }
            })
            .collect();
        if commands.is_empty() {
            return None;
        }
        return Some(PaletteState {
            mode: PaletteMode::FilterValue { token_start },
            filter_text: partial,
            commands,
        });
    }

    None
}

/// Adds the pinned queries to the leading palette: first while nothing narrows it, so they are
/// a keystroke away; after the commands once it does, so `/ext` still means the filter.
pub(super) fn add_saved(pal: &mut PaletteState, saved: &[String]) {
    if pal.mode != PaletteMode::Leading {
        return;
    }
    let found = saved
        .iter()
        .filter(|q| q.to_lowercase().contains(&pal.filter_text))
        .map(|query| Command {
            id: format!("saved:{query}"),
            group: CommandGroup::Saved,
            title: query.clone(),
            prefix: String::new(),
            aliases: Vec::new(),
            summary: "Saved search".into(),
            detail: "Enter puts this search back in the field. Ctrl+K unpins it.".into(),
            examples: Vec::new(),
            icon: IconName::Pin,
            action: CommandAction::Saved(query.clone()),
        });
    let at = match pal.filter_text.is_empty() {
        true => 0,
        false => pal.commands.len(),
    };
    let found: Vec<Command> = found.collect();
    pal.commands.splice(at..at, found);
}

fn filter_commands(
    all: Vec<Command>,
    q: &str,
    filters_only: bool,
    filters_first: bool,
) -> Vec<Command> {
    let mut ranked: Vec<(u8, usize, Command)> = Vec::new();
    for (idx, cmd) in all.into_iter().enumerate() {
        if filters_only && cmd.group != CommandGroup::Filter {
            continue;
        }
        if q.is_empty() {
            ranked.push((0, idx, cmd));
        } else if let Some(tier) = match_tier(&cmd, q) {
            ranked.push((tier, idx, cmd));
        }
    }
    let mut min_tier = [u8::MAX; 5];
    for &(tier, _, ref cmd) in &ranked {
        let b = usize::from(group_bucket(cmd.group, filters_first));
        min_tier[b] = min_tier[b].min(tier);
    }
    ranked.sort_by_key(|(tier, idx, cmd)| {
        let bucket = group_bucket(cmd.group, filters_first);
        (min_tier[usize::from(bucket)], bucket, *tier, *idx)
    });
    ranked.into_iter().map(|(_, _, cmd)| cmd).collect()
}

fn group_bucket(group: CommandGroup, filters_first: bool) -> u8 {
    match (group, filters_first) {
        (CommandGroup::Filter, true) => 0,
        (CommandGroup::Scope, true) => 1,
        (CommandGroup::Scope, false) => 0,
        (CommandGroup::Filter, false) => 1,
        (CommandGroup::Plugin, _) => 2,
        (CommandGroup::Action, _) => 3,
        // Neither is in the catalog this ranks.
        (CommandGroup::Suggestion | CommandGroup::Saved, _) => 4,
    }
}

fn match_tier(cmd: &Command, q: &str) -> Option<u8> {
    let title = cmd.title.to_lowercase();
    let pfx = cmd.prefix.to_lowercase();
    let pfx_bare = pfx.trim_matches([':', '=']);
    let alias_exact = cmd.aliases.iter().any(|a| {
        let a = a.to_lowercase();
        a == q || a.trim_matches([':', '=']) == q
    });
    if pfx_bare == q || pfx == q || title == q || alias_exact {
        return Some(0);
    }
    let alias_starts = cmd.aliases.iter().any(|a| {
        let a = a.to_lowercase();
        a.starts_with(q) || a.trim_matches([':', '=']).starts_with(q)
    });
    // What it is typed as beats what it is called: `:mo` is `:mode`, not "Modified after".
    if pfx_bare.starts_with(q) || pfx.starts_with(q) || alias_starts {
        return Some(1);
    }
    if title.starts_with(q) {
        return Some(2);
    }
    let alias_contains = cmd.aliases.iter().any(|a| a.to_lowercase().contains(q));
    if pfx.contains(q) || title.contains(q) || alias_contains {
        return Some(3);
    }
    if cmd.summary.to_lowercase().contains(q) || cmd.group.title().to_lowercase().contains(q) {
        return Some(4);
    }
    None
}

/// A command of `config::triggers::COMMANDS`, typed as its triggers; each example is its
/// first trigger and the words given.
fn named(
    config: &Config,
    name: &'static str,
    detail: &str,
    examples: &[(&str, &str)],
    action: CommandAction,
) -> Command {
    let (_, icon, title, summary) =
        LOOKS
            .into_iter()
            .find(|look| look.0 == name)
            .unwrap_or(("", IconName::Command, name, ""));
    let mut triggers = config.triggers(name).into_iter();
    let prefix = triggers.next().unwrap_or_default();
    let (id, group) = match action {
        CommandAction::Act(_) => (format!("act:{name}"), CommandGroup::Action),
        _ => (format!("scope:{name}"), CommandGroup::Scope),
    };
    Command {
        id,
        group,
        title: title.into(),
        aliases: triggers.collect(),
        summary: summary.into(),
        detail: detail.into(),
        examples: examples
            .iter()
            .map(|(words, what)| {
                (
                    format!("{prefix} {words}").trim_end().into(),
                    (*what).into(),
                )
            })
            .collect(),
        icon,
        prefix,
        action,
    }
}

fn catalog(plugins: &[PluginInfo], filters_first: bool, effort: Option<Effort>) -> Vec<Command> {
    let config = config::get();
    let scope = |scope: Scope, detail: &str, examples: &[(&str, &str)]| {
        named(
            &config,
            scope.name(),
            detail,
            examples,
            CommandAction::Scope(scope),
        )
    };
    let scopes = vec![
        scope(
            Scope::Code,
            "Searches indexed code files and everything inside git repositories using code-tuned retrieval prompts.",
            &[
                ("retry with backoff", "Semantic code search"),
                ("main ext:rs", "Rust files named main"),
            ],
        ),
        scope(
            Scope::Images,
            "Searches images by visual content and EXIF metadata, displayed as a thumbnail grid.",
            &[
                ("sunset over water", "Visual image search"),
                ("ext:png last:7d", "PNGs from the last 7 days"),
            ],
        ),
        scope(
            Scope::Audio,
            "Searches audio files by acoustic content and embedded tags.",
            &[("acoustic guitar", "Find matching audio")],
        ),
        scope(
            Scope::Video,
            "Searches videos by keyframes, audio track, tags, and subtitles, jumping to the matched timestamp on Enter.",
            &[("birthday cake", "Search video moments")],
        ),
        scope(
            Scope::Programs,
            "Lists desktop applications matching by name, generic name, keywords, or comment. Without a prefix, System Settings pages and lock, sleep, restart, shut down and log out are found too.",
            &[
                ("", "List all installed programs"),
                ("browser", "Filter apps by keyword"),
            ],
        ),
        scope(
            Scope::Clipboard,
            "Browse and semantically search Wayland clipboard history stored locally with private permissions.",
            &[
                ("", "Browse recent copies"),
                ("last:24h", "Copies from the last 24 hours"),
                ("type:image", "Copied screenshots & images"),
            ],
        ),
        scope(
            Scope::Recent,
            "Files by when you last opened them from here or changed them, newest first. Words narrow by name and text; filters work too.",
            &[
                ("", "Everything, newest first"),
                ("ext:pdf", "Recent PDFs"),
                ("invoice", "Recent files saying invoice"),
            ],
        ),
        scope(
            Scope::Windows,
            "Lists open windows by title, from KWin, and switches to the one you pick.",
            &[
                ("", "Every open window"),
                ("firefox", "Windows titled firefox"),
            ],
        ),
    ];

    let act = |name, detail: &str, examples: &[(&str, &str)]| {
        named(&config, name, detail, examples, CommandAction::Act(name))
    };
    let mut settings = act(
        "settings",
        "Opens the settings window, or one of its tabs.",
        &[],
    );
    let prefix = settings.prefix.clone();
    settings.examples = settings_window::TABS
        .iter()
        .map(|tab| {
            (
                format!("{prefix} {}", tab.to_lowercase()),
                format!("The {tab} tab"),
            )
        })
        .collect();
    let mut mode = act(
        "mode",
        "Sets how hard indexing works the machine, as the tray menu does. Searches are never slowed.",
        &[
            ("low", "Rest longest between batches"),
            ("medium", "The default"),
            ("high", "Flat out"),
        ],
    );
    if let Some(effort) = effort {
        mode.summary = format!("{} · now {}", mode.summary, effort_label(effort));
    }
    let mut theme = act(
        "theme",
        "Switches the colours, saved as Settings does.",
        &[
            ("dark", "Dark"),
            ("light", "Light"),
            ("system", "Follow the desktop"),
        ],
    );
    theme.summary = format!(
        "{} · now {}",
        theme.summary,
        crate::ui::notice::capitalized(config.theme().name().into())
    );
    let actions = vec![
        settings,
        act(
            "pause",
            "Stops indexing until you resume it. Searching still works.",
            &[],
        ),
        act(
            "resume",
            "Starts indexing again, ending a pause or a snooze.",
            &[],
        ),
        act(
            "snooze",
            "Pauses indexing, then resumes by itself. Without a time, for an hour.",
            &[
                ("30m", "For 30 minutes"),
                ("1h", "For an hour"),
                ("3h", "For 3 hours"),
            ],
        ),
        mode,
        theme,
        act(
            "quit",
            "Quits where-gemma: no indexing or clipboard history until it starts again.",
            &[],
        ),
    ];

    let filters = vec![
        Command {
            id: "filter:ext".into(),
            group: CommandGroup::Filter,
            title: "File type".into(),
            prefix: "ext:".into(),
            aliases: vec!["type:".into()],
            summary: "Filter by file extension".into(),
            detail: "Keep files matching one or more extensions (comma-separated). Works alone or alongside a semantic query.".into(),
            examples: vec![
                ("ext:pdf".into(), "Newest PDF files".into()),
                ("ext:md,txt notes".into(), "Markdown or text notes".into()),
            ],
            icon: IconName::Tag,
            action: CommandAction::Filter("ext:".into()),
        },
        Command {
            id: "filter:not_ext".into(),
            group: CommandGroup::Filter,
            title: "Exclude type".into(),
            prefix: "-ext:".into(),
            aliases: vec!["-type:".into()],
            summary: "Exclude file extensions".into(),
            detail: "Drop files matching any listed extension (comma-separated).".into(),
            examples: vec![("invoice -ext:csv".into(), "Invoices excluding CSVs".into())],
            icon: IconName::Tag,
            action: CommandAction::Filter("-ext:".into()),
        },
        Command {
            id: "filter:in".into(),
            group: CommandGroup::Filter,
            title: "Folder / path".into(),
            prefix: "in:".into(),
            aliases: Vec::new(),
            summary: "Filter by path substring".into(),
            detail: "Keep files whose full path contains the text. Wrap paths with spaces in quotes like in:\"My Notes\".".into(),
            examples: vec![
                ("in:downloads last:7d".into(), "Recent files in Downloads".into()),
                ("invoice in:taxes".into(), "Semantic search inside taxes".into()),
            ],
            icon: IconName::Folder,
            action: CommandAction::Filter("in:".into()),
        },
        Command {
            id: "filter:not_in".into(),
            group: CommandGroup::Filter,
            title: "Exclude folder".into(),
            prefix: "-in:".into(),
            aliases: Vec::new(),
            summary: "Exclude matching path".into(),
            detail: "Skip files whose path contains the substring. Wrap paths with spaces in quotes.".into(),
            examples: vec![("invoice -in:archive".into(), "Invoices outside archive folders".into())],
            icon: IconName::Ban,
            action: CommandAction::Filter("-in:".into()),
        },
        Command {
            id: "filter:last".into(),
            group: CommandGroup::Filter,
            title: "Modified recently".into(),
            prefix: "last:".into(),
            aliases: Vec::new(),
            summary: "Relative modification window".into(),
            detail: "Keep files modified within the last hours (h), days (d), weeks (w), months (m), or years (y).".into(),
            examples: vec![
                ("last:7d".into(), "Modified in the last 7 days".into()),
                ("last:24h ext:rs".into(), "Rust files edited today".into()),
            ],
            icon: IconName::Clock,
            action: CommandAction::Filter("last:".into()),
        },
        Command {
            id: "filter:after".into(),
            group: CommandGroup::Filter,
            title: "Modified after".into(),
            prefix: "after:".into(),
            aliases: Vec::new(),
            summary: "Modified on or after date".into(),
            detail: "Keep files modified on or after YYYY, YYYY-MM, or YYYY-MM-DD (UTC midnight).".into(),
            examples: vec![
                ("after:2025-01-01".into(), "Files from 2025 onward".into()),
                ("tax after:2024 before:2025".into(), "Tax files from 2024".into()),
            ],
            icon: IconName::Calendar,
            action: CommandAction::Filter("after:".into()),
        },
        Command {
            id: "filter:before".into(),
            group: CommandGroup::Filter,
            title: "Modified before".into(),
            prefix: "before:".into(),
            aliases: Vec::new(),
            summary: "Modified strictly before date".into(),
            detail: "Keep files modified before YYYY, YYYY-MM, or YYYY-MM-DD (UTC midnight).".into(),
            examples: vec![("before:2024-01-01 ext:pdf".into(), "Older PDFs before 2024".into())],
            icon: IconName::Calendar,
            action: CommandAction::Filter("before:".into()),
        },
    ];

    let plugin_cmds: Vec<Command> = plugins
        .iter()
        .map(|p| {
            let prefix = p.prefixes.first().cloned().unwrap_or_default();
            let aliases = p.prefixes.iter().skip(1).cloned().collect();
            if p.id == "calc" {
                Command {
                    id: format!("plugin:{}", p.id),
                    group: CommandGroup::Plugin,
                    title: p.name.clone(),
                    prefix: prefix.clone(),
                    aliases,
                    summary: "Math, unit & base conversions".into(),
                    detail: "Evaluate arithmetic, percentages, unit conversions, and hex/binary/octal literals. Also runs automatically when unscoped.".into(),
                    examples: vec![
                        ("= 1280 * 1.75".into(), "Arithmetic".into()),
                        ("= 42 lb to kg".into(), "Unit conversion".into()),
                        ("= 72 F to C".into(), "Temperature conversion".into()),
                        ("= 255 to hex".into(), "Base conversion".into()),
                    ],
                    icon: IconName::Calculator,
                    action: CommandAction::Plugin {
                        id: p.id.clone(),
                        name: p.name.clone(),
                        prefix,
                    },
                }
            } else if p.id == "web" {
                Command {
                    id: format!("plugin:{}", p.id),
                    group: CommandGroup::Plugin,
                    title: p.name.clone(),
                    prefix: prefix.clone(),
                    aliases,
                    summary: "Search browser bookmarks & history".into(),
                    detail: "Reads local Firefox, Zen and Chromium-family profiles without changing them, bookmarks first. Enter opens the page; Ctrl+Enter copies its URL.".into(),
                    examples: vec![
                        (":web".into(), "List bookmarks".into()),
                        (":web docs".into(), "Search titles and URLs".into()),
                    ],
                    icon: IconName::Bookmark,
                    action: CommandAction::Plugin {
                        id: p.id.clone(),
                        name: p.name.clone(),
                        prefix,
                    },
                }
            } else if p.id == "repo" {
                Command {
                    id: format!("plugin:{}", p.id),
                    group: CommandGroup::Plugin,
                    title: p.name.clone(),
                    prefix: prefix.clone(),
                    aliases,
                    summary: "Switch to a git repository".into(),
                    detail: "Browse git repositories under your indexed folders. Enter opens the repo in your editor; Ctrl+Enter opens a terminal there.".into(),
                    examples: vec![
                        (":r".into(), "List recent git repositories".into()),
                        (":repo where".into(), "Filter repositories by name".into()),
                    ],
                    icon: IconName::FolderGit,
                    action: CommandAction::Plugin {
                        id: p.id.clone(),
                        name: p.name.clone(),
                        prefix,
                    },
                }
            } else if p.id.starts_with("search-") {
                let examples = p
                    .prefixes
                    .first()
                    .map(|pfx| vec![(format!("{pfx} rust"), format!("Search {} for rust", p.name))])
                    .unwrap_or_default();
                Command {
                    id: format!("plugin:{}", p.id),
                    group: CommandGroup::Plugin,
                    title: p.name.clone(),
                    prefix: prefix.clone(),
                    aliases,
                    summary: format!("Search {} in your browser", p.name),
                    detail: format!(
                        "Open a {} search in your browser. Enter opens the search; Ctrl+Enter copies the URL.",
                        p.name
                    ),
                    examples,
                    icon: IconName::Globe,
                    action: CommandAction::Plugin {
                        id: p.id.clone(),
                        name: p.name.clone(),
                        prefix,
                    },
                }
            } else {
                let examples = p
                    .prefixes
                    .first()
                    .map(|pfx| vec![(format!("{pfx} "), format!("Query {}", p.name))])
                    .unwrap_or_default();
                Command {
                    id: format!("plugin:{}", p.id),
                    group: CommandGroup::Plugin,
                    title: p.name.clone(),
                    prefix: prefix.clone(),
                    aliases,
                    summary: if p.builtin {
                        "Built-in plugin".into()
                    } else if p.unscoped {
                        "External plugin (also unscoped)".into()
                    } else {
                        "External plugin".into()
                    },
                    detail: format!("Query the {} plugin directly using its prefix.", p.name),
                    examples,
                    icon: IconName::Puzzle,
                    action: CommandAction::Plugin {
                        id: p.id.clone(),
                        name: p.name.clone(),
                        prefix,
                    },
                }
            }
        })
        .collect();

    let mut out = Vec::new();
    if filters_first {
        out.extend(filters);
        out.extend(scopes);
    } else {
        out.extend(scopes);
        out.extend(filters);
    }
    out.extend(plugin_cmds);
    out.extend(actions);
    out
}

/// Maps row index `ix` to its element index inside `palette_list`, accounting for group headers.
pub(super) fn palette_child_index(groups: &[CommandGroup], ix: usize) -> usize {
    if ix == 0 {
        return 0;
    }
    let end = ix.min(groups.len().saturating_sub(1));
    let headers = (0..=end)
        .filter(|&k| k == 0 || groups[k] != groups[k - 1])
        .count();
    ix + headers
}

impl Launcher {
    pub(super) fn palette_list(&self, pal: &PaletteState, cx: &mut Context<Self>) -> Stateful<Div> {
        let p = palette(cx);
        let mut rows = Vec::new();
        let mut prev: Option<CommandGroup> = None;
        for (ix, cmd) in pal.commands.iter().enumerate() {
            if prev != Some(cmd.group) {
                rows.push(band(cmd.group.title(), "", p).into_any_element());
                prev = Some(cmd.group);
            }
            rows.push(self.palette_row(ix, cmd, cx).into_any_element());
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
            .when(pal.commands.is_empty(), |col| {
                col.child(
                    div()
                        .px_2p5()
                        .py_2()
                        .text_size(px(13.))
                        .text_color(p.ink3)
                        .child("No matching command"),
                )
            })
            .children(rows)
    }

    fn palette_row(&self, ix: usize, cmd: &Command, cx: &mut Context<Self>) -> Stateful<Div> {
        let p = palette(cx);
        let selected = ix == self.selected;
        let meta = if selected { p.select_ink2 } else { p.ink3 };
        let glyph = if selected { p.select_ink } else { p.ink2 };
        h_flex()
            .id(("cmd", ix))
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
                this.pick(ix, cx);
                this.apply_command(ix, window, cx);
            }))
            .child(
                theme::icon(cmd.icon)
                    .size(px(18.))
                    .flex_none()
                    .text_color(glyph),
            )
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_0p5()
                    .line_height(px(17.))
                    .child(
                        h_flex()
                            .justify_between()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_weight(FontWeight::MEDIUM)
                                    .truncate()
                                    .child(cmd.title.clone()),
                            )
                            .when(!cmd.prefix.is_empty(), |row| {
                                row.child(
                                    div()
                                        .flex_none()
                                        .font_family(theme::MONO)
                                        .text_size(px(12.))
                                        .text_color(meta)
                                        .child(cmd.prefix.clone()),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(meta)
                            .truncate()
                            .child(cmd.summary.clone()),
                    ),
            )
    }

    pub(super) fn palette_pane(
        &self,
        pal: &PaletteState,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let base = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(p.well)
            .p_5()
            .gap_4();

        let shortcuts = v_flex()
            .gap_1p5()
            .pt_2()
            .border_t_1()
            .border_color(p.line)
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.ink3)
                    .child("Shortcuts"),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_x_4()
                    .gap_y_1p5()
                    .text_size(px(12.))
                    .text_color(p.ink2)
                    .children(
                        [
                            ("↑", "Recent searches"),
                            ("Tab", "Autofill"),
                            ("Ctrl K", "Actions & pin"),
                            ("Ctrl ↵", "Secondary action"),
                        ]
                        .into_iter()
                        .map(|(keys, desc)| {
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .child(theme::keycap(keys, p))
                                .child(desc)
                        }),
                    ),
            );

        let Some(cmd) = pal.commands.get(self.selected) else {
            return base
                .child(
                    v_flex()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(16.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("No matching command"),
                        )
                        .child(div().text_size(px(13.)).text_color(p.ink3).child(format!(
                            "Try :ext, :in, :last, {}, or =",
                            Scope::Code.prefix()
                        ))),
                )
                .child(shortcuts);
        };

        let mut tags = Vec::new();
        if !cmd.prefix.is_empty() {
            tags.push(cmd.prefix.clone());
        }
        tags.extend(cmd.aliases.iter().cloned());

        base.child(
            h_flex()
                .gap_3()
                .items_center()
                .child(
                    theme::icon(cmd.icon)
                        .size(px(28.))
                        .flex_none()
                        .text_color(p.ink2),
                )
                .child(
                    v_flex()
                        .min_w_0()
                        .flex_1()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(18.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(cmd.title.clone()),
                        )
                        .when(!tags.is_empty(), |col| {
                            col.child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .children(tags.into_iter().map(|t| theme::token_chip(t, p))),
                            )
                        }),
                ),
        )
        .child(
            div()
                .text_size(px(13.))
                .line_height(px(19.))
                .text_color(p.ink2)
                .child(cmd.detail.clone()),
        )
        .when(!cmd.examples.is_empty(), |pane| {
            pane.child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_1p5()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.ink3)
                            .child("Examples · click to try"),
                    )
                    .children(cmd.examples.iter().enumerate().map(|(i, (ex, desc))| {
                        let prefill = ex.clone();
                        h_flex()
                            .id(("example", i))
                            .role(Role::Button)
                            .px_3()
                            .py_2()
                            .gap_3()
                            .items_center()
                            .justify_between()
                            .rounded(px(RADIUS_ROW))
                            .bg(p.surface)
                            .border_1()
                            .border_color(p.line)
                            .hover(move |row| row.bg(p.chip))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.prefill_example(prefill.clone(), window, cx);
                            }))
                            .child(
                                div()
                                    .font_family(theme::MONO)
                                    .text_size(px(13.))
                                    .text_color(p.ink)
                                    .truncate()
                                    .child(ex.clone()),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(12.))
                                    .text_color(p.ink3)
                                    .child(desc.clone()),
                            )
                    })),
            )
        })
        .when(cmd.examples.is_empty(), |pane| pane.child(div().flex_1()))
        .child(shortcuts)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        Act, CommandAction, CommandGroup, PaletteMode, PaletteState, match_palette,
        palette_child_index, parse_act,
    };
    use crate::config::{Effort, ThemeChoice};
    use crate::index::store::{FilterFacets, Scope};
    use crate::plugins::PluginInfo;
    use crate::ui::launcher::Chip;

    fn plugins() -> Vec<PluginInfo> {
        vec![
            PluginInfo {
                id: "calc".into(),
                name: "Calculator".into(),
                prefixes: vec!["=".into(), ":calc".into()],
                unscoped: true,
                builtin: true,
            },
            PluginInfo {
                id: "repo".into(),
                name: "Repositories".into(),
                prefixes: vec![":repo".into(), ":repos".into(), ":r".into()],
                unscoped: false,
                builtin: true,
            },
            PluginInfo {
                id: "quick-uuid".into(),
                name: "Quick UUID".into(),
                prefixes: vec![":uuid".into()],
                unscoped: false,
                builtin: false,
            },
        ]
    }

    fn facets() -> FilterFacets {
        FilterFacets {
            folders: vec![
                ("Documents".into(), 20),
                ("My Notes".into(), 12),
                ("code/personal/where_gemma".into(), 8),
            ],
            exts: vec![("pdf".into(), 15), ("png".into(), 9), ("md".into(), 6)],
        }
    }

    #[test]
    fn leading_colon_lists_scopes_filters_and_plugins_and_handles_misses() {
        let f = FilterFacets::default();
        let pal = match_palette(":", None, &plugins(), &f, false, None).unwrap();
        assert_eq!(pal.mode, PaletteMode::Leading);
        assert!(pal.commands.iter().any(|c| c.id == "scope:code"));
        assert!(pal.commands.iter().any(|c| c.id == "scope:clipboard"));
        assert!(pal.commands.iter().any(|c| c.id == "filter:ext"));
        assert!(pal.commands.iter().any(|c| c.id == "filter:not_ext"));
        assert!(pal.commands.iter().any(|c| c.id == "filter:not_in"));
        assert!(pal.commands.iter().any(|c| c.id == "plugin:calc"));
        assert!(pal.commands.iter().any(|c| c.id == "plugin:repo"));
        assert!(pal.commands.iter().any(|c| c.id == "plugin:quick-uuid"));

        // `:repo` looks up the Repositories command whose inserted prefix stays `:repo`.
        let repo = match_palette(":repo", None, &plugins(), &f, false, None).unwrap();
        assert_eq!(repo.commands[0].id, "plugin:repo");
        assert_eq!(repo.commands[0].prefix, ":repo");
        assert_eq!(
            repo.commands[0].action,
            CommandAction::Plugin {
                id: "repo".into(),
                name: "Repositories".into(),
                prefix: ":repo".into(),
            }
        );

        // Once whitespace follows `:repo `, palette yields so prefix splitting can commit the chip.
        assert_eq!(
            match_palette(":repo ", None, &plugins(), &f, false, None),
            None
        );

        // Non-matching `:zzz` stays in Leading mode with 0 commands instead of searching files.
        let miss = match_palette(":zzz", None, &plugins(), &f, false, None).unwrap();
        assert_eq!(miss.mode, PaletteMode::Leading);
        assert!(miss.commands.is_empty());
    }

    #[test]
    fn leading_colon_ranks_prefixes_and_puts_filters_first_when_scoped() {
        let f = FilterFacets::default();
        let unscoped = match_palette(":", None, &plugins(), &f, false, None).unwrap();
        assert_eq!(unscoped.commands[0].group, CommandGroup::Scope);

        let scoped = match_palette(
            ":",
            Some(&Chip::Only(Scope::Code)),
            &plugins(),
            &f,
            false,
            None,
        )
        .unwrap();
        assert_eq!(scoped.commands[0].group, CommandGroup::Filter);

        let ext = match_palette(":ex", None, &plugins(), &f, false, None).unwrap();
        assert_eq!(ext.commands[0].prefix, "ext:");
        assert_eq!(ext.commands[0].action, CommandAction::Filter("ext:".into()));

        let neg = match_palette(":-in", None, &plugins(), &f, false, None).unwrap();
        assert_eq!(neg.commands[0].prefix, "-in:");
        assert_eq!(neg.commands[0].action, CommandAction::Filter("-in:".into()));
    }

    #[test]
    fn trailing_colon_autofills_filters_only_and_falls_through_on_non_filters() {
        let f = FilterFacets::default();
        let pal = match_palette("invoice :la", None, &plugins(), &f, false, None).unwrap();
        assert_eq!(
            pal.mode,
            PaletteMode::Trailing {
                prefix_end: "invoice ".len()
            }
        );
        assert_eq!(pal.commands.len(), 1);
        assert_eq!(pal.commands[0].prefix, "last:");

        let bare = match_palette(
            "invoice :",
            Some(&Chip::Only(Scope::Code)),
            &plugins(),
            &f,
            false,
            None,
        )
        .unwrap();
        assert!(
            bare.commands
                .iter()
                .all(|c| c.group == CommandGroup::Filter)
        );
        assert_eq!(bare.commands.len(), 7);

        // Leading or mid-query `/hover` is no longer captured by the command palette.
        assert_eq!(
            match_palette(
                "/hover",
                Some(&Chip::Only(Scope::Code)),
                &plugins(),
                &f,
                false,
                None
            ),
            None
        );
        assert_eq!(
            match_palette(
                "css /hover",
                Some(&Chip::Only(Scope::Code)),
                &plugins(),
                &f,
                false,
                None
            ),
            None
        );

        // Leading `:hover` stays in command mode (0 commands); mid-query `:hover` falls through.
        assert_eq!(
            match_palette(
                ":hover",
                Some(&Chip::Only(Scope::Code)),
                &plugins(),
                &f,
                false,
                None
            ),
            Some(PaletteState {
                mode: PaletteMode::Leading,
                filter_text: "hover".into(),
                commands: Vec::new(),
            })
        );
        assert_eq!(
            match_palette(
                "css :hover",
                Some(&Chip::Only(Scope::Code)),
                &plugins(),
                &f,
                false,
                None
            ),
            None
        );
        // Programs/plugin scopes don't offer file filters on trailing `:`.
        assert_eq!(
            match_palette(
                "term :ex",
                Some(&Chip::Only(Scope::Programs)),
                &plugins(),
                &f,
                false,
                None
            ),
            None
        );
    }

    #[test]
    fn filter_value_autofill_handles_ext_in_negations_quotes_and_last() {
        let f = facets();
        // Opening `ext:` suggests extensions sorted by count.
        let pal = match_palette("invoice ext:", None, &plugins(), &f, false, None).unwrap();
        assert_eq!(
            pal.mode,
            PaletteMode::FilterValue {
                token_start: "invoice ".len()
            }
        );
        assert_eq!(pal.commands[0].group, CommandGroup::Suggestion);
        assert_eq!(
            pal.commands[0].action,
            CommandAction::Filter("ext:pdf ".into())
        );

        // While already in value palette, typing `p` filters to pdf/png; finishing `pdf` closes.
        let narrowed = match_palette("invoice ext:p", None, &plugins(), &f, true, None).unwrap();
        assert_eq!(narrowed.commands.len(), 2);
        assert_eq!(
            match_palette("invoice ext:pdf", None, &plugins(), &f, true, None),
            None
        );
        // Pre-filled example or `find` does not re-open on partial values.
        assert_eq!(
            match_palette("invoice ext:p", None, &plugins(), &f, false, None),
            None
        );

        // Comma chaining opens fresh suggestions excluding already picked types.
        let chained = match_palette("ext:pdf,", None, &plugins(), &f, false, None).unwrap();
        assert_eq!(chained.commands.len(), 2);
        assert_eq!(
            chained.commands[0].action,
            CommandAction::Filter("ext:pdf,png ".into())
        );

        // `-in:` quotes folders containing spaces and supports mid-quote typing.
        let neg_in = match_palette("invoice -in:\"My ", None, &plugins(), &f, true, None).unwrap();
        assert_eq!(
            neg_in.mode,
            PaletteMode::FilterValue {
                token_start: "invoice ".len()
            }
        );
        assert_eq!(
            neg_in.commands[0].action,
            CommandAction::Filter("-in:\"My Notes\" ".into())
        );
        // Closing quote dismisses the suggestions.
        assert_eq!(
            match_palette("invoice -in:\"My Notes\"", None, &plugins(), &f, true, None),
            None
        );

        // `last:` offers presets while incomplete and closes once a valid duration is typed.
        let last_open = match_palette("last:", None, &plugins(), &f, false, None).unwrap();
        assert_eq!(last_open.commands[0].title, "last:1h");
        let last_sub = match_palette("last:7", None, &plugins(), &f, true, None).unwrap();
        assert_eq!(
            last_sub.commands[0].action,
            CommandAction::Filter("last:7d ".into())
        );
        assert_eq!(
            match_palette("last:7d", None, &plugins(), &f, true, None),
            None
        );

        // Inside `Scope::Clipboard`, `type:` suggests `image` and `text` even when file facets are empty.
        let cb_type = match_palette(
            "type:",
            Some(&Chip::Only(Scope::Clipboard)),
            &plugins(),
            &FilterFacets::default(),
            false,
            None,
        )
        .unwrap();
        assert_eq!(cb_type.commands[0].title, "image");
        assert_eq!(cb_type.commands[1].title, "text");
    }

    #[test]
    fn action_arguments_are_read_forgivingly() {
        let mins = |m: u64| Some(Act::Snooze(Duration::from_secs(m * 60)));
        for (arg, want) in [
            ("", mins(60)),
            ("30m", mins(30)),
            ("45m", mins(45)),
            ("1 h", mins(60)),
            ("2h", mins(120)),
            ("3H", mins(180)),
            ("90 min", mins(90)),
            ("0m", None),
            ("25h", None),
            ("30", None),
            ("soon", None),
            ("99999999999999999999h", None),
        ] {
            assert_eq!(parse_act("snooze", arg), want, "{arg:?}");
        }
        assert_eq!(parse_act("mode", "Hi"), Some(Act::Mode(Effort::High)));
        assert_eq!(parse_act("mode", " low "), Some(Act::Mode(Effort::Low)));
        assert_eq!(parse_act("mode", ""), None);
        assert_eq!(parse_act("mode", "turbo"), None);
        assert_eq!(
            parse_act("theme", "LIGHT"),
            Some(Act::Theme(ThemeChoice::Light))
        );
        assert_eq!(
            parse_act("theme", "sys"),
            Some(Act::Theme(ThemeChoice::System))
        );
        assert_eq!(parse_act("theme", ""), None);
        assert_eq!(parse_act("settings", ""), Some(Act::Settings(None)));
        assert_eq!(
            parse_act("settings", "Folders"),
            Some(Act::Settings(Some(0)))
        );
        assert_eq!(parse_act("settings", "index"), Some(Act::Settings(Some(1))));
        assert_eq!(
            parse_act("settings", "general"),
            Some(Act::Settings(Some(2)))
        );
        assert_eq!(parse_act("settings", "wifi"), None);
        assert_eq!(parse_act("pause", ""), Some(Act::Pause));
        assert_eq!(parse_act("pause", "now"), None);
        assert_eq!(parse_act("quit", ""), Some(Act::Quit));
    }

    #[test]
    fn an_action_trigger_with_words_keeps_the_palette_on_that_action() {
        let f = FilterFacets::default();
        let pal = |input| match_palette(input, None, &plugins(), &f, false, Some(Effort::Medium));
        let mode = pal(":mode low").unwrap();
        assert_eq!(mode.commands.len(), 1);
        assert_eq!(mode.commands[0].action, CommandAction::Act("mode"));
        assert_eq!(
            mode.commands[0].summary,
            "How hard indexing works the machine · now Medium"
        );
        assert_eq!(mode.commands[0].examples[0].0, ":mode low");
        // An alias, and an argument it doesn't take: still the action, saying so.
        let bad = pal(":effort turbo").unwrap();
        assert_eq!(bad.commands[0].action, CommandAction::Act("mode"));
        assert!(bad.commands[0].summary.contains("turbo"));
        // Never a web search: bare, the action ranks first.
        for typed in [
            ":settings",
            ":prefs",
            ":settings folders",
            ":settings ",
            ":quit",
        ] {
            let first = &pal(typed).unwrap().commands[0];
            assert_eq!(first.group, CommandGroup::Action, "{typed}");
        }
        let mo = pal(":mo").unwrap();
        assert_eq!(mo.commands[0].action, CommandAction::Act("mode"));
        // A scope's trigger and words still commit the scope.
        assert_eq!(pal(":code retry"), None);
    }

    #[test]
    fn every_command_with_triggers_has_its_looks_in_the_same_place() {
        let looks: Vec<&str> = super::LOOKS.iter().map(|l| l.0).collect();
        let commands: Vec<&str> = crate::config::triggers::COMMANDS
            .iter()
            .map(|c| c.0)
            .collect();
        assert_eq!(looks, commands);
    }

    #[test]
    fn palette_child_index_tracks_group_headers() {
        let groups = [
            CommandGroup::Scope,
            CommandGroup::Scope,
            CommandGroup::Filter,
            CommandGroup::Plugin,
        ];
        assert_eq!(palette_child_index(&groups, 0), 0);
        assert_eq!(palette_child_index(&groups, 1), 2);
        assert_eq!(palette_child_index(&groups, 2), 4);
        assert_eq!(palette_child_index(&groups, 3), 6);
    }
}
