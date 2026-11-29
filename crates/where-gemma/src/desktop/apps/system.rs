//! The entries that aren't applications: what KDE's settings modules say of themselves beyond
//! their desktop entry, and the session actions.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use super::{App, Kind};

/// The prompts are KDE's own: it confirms before anything happens.
const PROMPT: &str = "org.kde.LogoutPrompt /LogoutPrompt org.kde.LogoutPrompt";

/// Lock and sleep act at once; restart, shut down and log out only ever open KDE's prompt.
// shortcut: no hibernate (logind says "na" on Apple Silicon); add it, asking CanHibernate, if
// where-gemma runs where that says "yes".
pub(super) fn session_actions() -> Vec<App> {
    let action = |name: &str, other: &[&str], icon: &str, bus: &str, call: String| App {
        kind: Kind::Session,
        id: format!("where-gemma-{icon}"),
        // No file: only what tells the rows apart.
        file: PathBuf::from(format!("where-gemma:{icon}")),
        name: name.into(),
        comment: match call.starts_with(PROMPT) {
            true => "Asks you to confirm first".into(),
            false => "Happens at once".into(),
        },
        keywords: other.iter().map(|o| o.to_string()).collect(),
        exec: format!("busctl {bus} --quiet --timeout=10 call {call}"),
        // Not a theme name: the launcher draws its own glyph for these.
        icon: icon.into(),
        ..App::default()
    };
    vec![
        action(
            "Lock",
            &["lock screen"],
            "lock",
            "--user",
            "org.freedesktop.ScreenSaver /ScreenSaver org.freedesktop.ScreenSaver Lock".into(),
        ),
        action(
            "Sleep",
            &["suspend"],
            "sleep",
            "--system",
            "org.freedesktop.login1 /org/freedesktop/login1 org.freedesktop.login1.Manager \
             Suspend b true"
                .into(),
        ),
        action(
            "Restart",
            &["reboot"],
            "restart",
            "--user",
            format!("{PROMPT} promptReboot"),
        ),
        action(
            "Shut Down",
            &["shutdown", "power off", "poweroff"],
            "shut-down",
            "--user",
            format!("{PROMPT} promptShutDown"),
        ),
        action(
            "Log Out",
            &["logout", "sign out"],
            "log-out",
            "--user",
            format!("{PROMPT} promptLogout"),
        ),
    ]
}

pub(super) fn asks_first(action: &App) -> bool {
    action.exec.contains(PROMPT)
}

/// Gives each settings page the keywords and description its plugin carries, and drops the
/// pages made only for phones and tablets.
pub(super) fn describe(apps: &mut Vec<App>, locales: &[String]) {
    let set = std::env::var_os("QT_PLUGIN_PATH").unwrap_or_default();
    let roots: Vec<PathBuf> = std::env::split_paths(&set)
        .chain([
            "/usr/lib64/qt6/plugins".into(),
            "/usr/lib/qt6/plugins".into(),
        ])
        .collect();
    apps.retain_mut(|app| {
        if app.kind != Kind::Settings {
            return true;
        }
        let file = format!("{}.so", app.id.trim_end_matches(".desktop"));
        let found = roots.iter().find_map(|root| {
            [
                "systemsettings",
                "systemsettings_qwidgets",
                "kinfocenter",
                "desktop",
                "",
            ]
            .iter()
            .find_map(|sub| metadata(&root.join("plasma/kcms").join(sub).join(&file)))
        });
        // Without its plugin a page is still found by name.
        found.is_none_or(|data| fill(app, &data, locales))
    });
}

/// False for a page that isn't made for desktops.
fn fill(app: &mut App, data: &[u8], locales: &[String]) -> bool {
    let localized = |key: &str| {
        locales
            .iter()
            .map(|l| format!("{key}[{l}]"))
            .chain([key.to_string()])
            .find_map(|key| Some(text(value(data, &key)?)?.0))
    };
    let keywords = localized("X-KDE-Keywords").unwrap_or_default();
    app.keywords = keywords
        .split(',')
        .map(|k| k.trim().to_lowercase())
        .filter(|k| !k.is_empty())
        .collect();
    app.comment = localized("Description").unwrap_or_default().to_string();
    let forms = strings(value(data, "FormFactors").unwrap_or_default());
    forms.is_empty() || forms.contains(&"desktop")
}

/// The metadata note Qt puts at the start of a plugin: CBOR in an ELF note named
/// `qt-project!`. Read alone, as the plugins are large.
fn metadata(plugin: &Path) -> Option<Vec<u8>> {
    const NAME: &[u8] = b"qt-project!\0";
    let mut file = std::fs::File::open(plugin).ok()?;
    let mut data = Vec::new();
    (&mut file).take(4096).read_to_end(&mut data).ok()?;
    let name = data.windows(NAME.len()).position(|w| w == NAME)?;
    // The note's header: name size, then the size of what follows the name.
    let size = data.get(name.checked_sub(8)?..name - 4)?;
    let end = name + NAME.len() + u32::from_le_bytes(size.try_into().ok()?) as usize;
    let more = end.saturating_sub(data.len()) as u64;
    file.take(more).read_to_end(&mut data).ok()?;
    data.truncate(end);
    Some(data)
}

/// What follows `key` in CBOR. Looking for the key's own bytes does instead of a decoder.
fn value<'a>(data: &'a [u8], key: &str) -> Option<&'a [u8]> {
    let len = u8::try_from(key.len()).ok()?;
    let mut encoded = match len {
        0..24 => vec![0x60 + len],
        _ => vec![0x78, len],
    };
    encoded.extend(key.bytes());
    let at = data.windows(encoded.len()).position(|w| w == encoded)?;
    data.get(at + encoded.len()..)
}

/// One CBOR text string, and what comes after it.
fn text(data: &[u8]) -> Option<(&str, &[u8])> {
    let (&head, rest) = data.split_first()?;
    let wide = match head {
        0x60..=0x77 => 0,
        0x78 => 1,
        0x79 => 2,
        0x7a => 4,
        _ => return None,
    };
    let (size, rest) = rest.split_at_checked(wide)?;
    let len = match wide {
        0 => usize::from(head - 0x60),
        _ => size.iter().fold(0, |n, b| n << 8 | usize::from(*b)),
    };
    let (text, rest) = rest.split_at_checked(len)?;
    Some((std::str::from_utf8(text).ok()?, rest))
}

/// The text strings of a short CBOR array, of either length form.
fn strings(data: &[u8]) -> Vec<&str> {
    let Some((&head, mut rest)) = data.split_first() else {
        return Vec::new();
    };
    let most = match head {
        0x80..=0x97 => usize::from(head - 0x80),
        0x9f => usize::MAX,
        _ => return Vec::new(),
    };
    let mut found = Vec::new();
    while found.len() < most
        && let Some((one, after)) = text(rest)
    {
        found.push(one);
        rest = after;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::super::command;
    use super::*;

    #[test]
    fn power_actions_call_only_the_prompt_or_lock_and_suspend() {
        let actions = session_actions();
        let said: Vec<(String, String)> = actions
            .iter()
            .map(|a| (a.verb(), command(a).join(" ")))
            .collect();
        let call = |bus: &str, rest: &str| format!("busctl {bus} --quiet --timeout=10 call {rest}");
        let prompt = |method: &str| {
            call(
                "--user",
                &format!("org.kde.LogoutPrompt /LogoutPrompt org.kde.LogoutPrompt {method}"),
            )
        };
        assert_eq!(
            said,
            [
                (
                    "Lock".to_string(),
                    call(
                        "--user",
                        "org.freedesktop.ScreenSaver /ScreenSaver org.freedesktop.ScreenSaver Lock"
                    )
                ),
                (
                    "Sleep".to_string(),
                    call(
                        "--system",
                        "org.freedesktop.login1 /org/freedesktop/login1 \
                         org.freedesktop.login1.Manager Suspend b true"
                    )
                ),
                ("Restart…".to_string(), prompt("promptReboot")),
                ("Shut Down…".to_string(), prompt("promptShutDown")),
                ("Log Out…".to_string(), prompt("promptLogout")),
            ]
        );
    }

    /// A CBOR text string.
    fn cbor(text: &str) -> Vec<u8> {
        let mut out = match text.len() {
            n @ 0..24 => vec![0x60 + n as u8],
            n @ 0..256 => vec![0x78, n as u8],
            n => vec![0x79, (n >> 8) as u8, n as u8],
        };
        out.extend(text.bytes());
        out
    }

    #[test]
    fn a_plugins_metadata_gives_localized_keywords() {
        let long = format!("Monitor, Refresh Rate,{}", "x".repeat(300));
        let mut body = vec![0x01, 0x06, 0x0b, 0x00, 0xbf];
        for part in ["X-KDE-Keywords", &long, "X-KDE-Keywords[de]", "Bildschirm"] {
            body.extend(cbor(part));
        }
        for part in ["Description", "Screens", "FormFactors"] {
            body.extend(cbor(part));
        }
        body.push(0x82);
        body.extend(cbor("tablet"));
        body.extend(cbor("desktop"));
        let mut so = b"\x7fELF....".to_vec();
        so.extend(12u32.to_le_bytes());
        so.extend((body.len() as u32).to_le_bytes());
        so.extend(b"\x01\0\x51\x74qt-project!\0");
        so.extend(&body);
        so.extend([0; 5000]);
        let path = std::env::temp_dir().join(format!("wg-kcm-{}.so", std::process::id()));
        std::fs::write(&path, so).unwrap();
        let data = metadata(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(data.ends_with(&cbor("desktop")), "the note and no more");

        let mut app = App::default();
        assert!(fill(&mut app, &data, &[]));
        assert_eq!(app.keywords[..2], ["monitor", "refresh rate"]);
        assert_eq!(app.comment, "Screens");
        assert!(fill(&mut app, &data, &["de".to_string()]));
        assert_eq!(app.keywords, ["bildschirm"]);

        let mut phone = cbor("FormFactors");
        phone.push(0x9f);
        phone.extend(cbor("handset"));
        phone.push(0xff);
        assert!(!fill(&mut app, &phone, &[]));
        // Cut short anywhere, it is read as far as it goes and no further.
        for end in 0..data.len() {
            fill(&mut app, &data[..end], &[]);
        }
    }
}
