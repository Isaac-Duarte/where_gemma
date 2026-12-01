//! The desktop around the app: tray icon, global shortcut, installed apps and their icons,
//! opening files, output geometry.

use std::path::PathBuf;

pub mod apps;
pub mod icons;
pub mod open;
pub mod outputs;
pub mod shortcut;
pub mod tray;
pub mod upower;
pub mod windows;

fn env_set(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").unwrap_or_default().into()
}

/// An XDG search path, the user's own directory first: what is found earlier wins.
fn xdg_path(own: &str, own_default: &str, rest: &str, rest_default: &str) -> Vec<PathBuf> {
    let own = env_set(own).map_or_else(|| home().join(own_default), PathBuf::from);
    let rest = env_set(rest).unwrap_or_else(|| rest_default.into());
    std::iter::once(own)
        .chain(std::env::split_paths(&rest))
        .collect()
}

pub fn data_dirs() -> Vec<PathBuf> {
    xdg_path(
        "XDG_DATA_HOME",
        ".local/share",
        "XDG_DATA_DIRS",
        "/usr/local/share:/usr/share",
    )
}

/// A setting from `kdeglobals`, the user's over the system's.
pub fn kde_setting(group: &str, key: &str) -> Option<String> {
    xdg_path("XDG_CONFIG_HOME", ".config", "XDG_CONFIG_DIRS", "/etc/xdg")
        .iter()
        .filter_map(|dir| std::fs::read_to_string(dir.join("kdeglobals")).ok())
        .find_map(|text| setting(&text, group, key))
}

fn setting(ini: &str, group: &str, key: &str) -> Option<String> {
    let head = format!("[{group}]");
    ini.lines()
        .map(str::trim)
        .skip_while(|l| *l != head)
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| k.trim_end() == key)
        .map(|(_, v)| v.trim_start().to_string())
        .filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::setting;

    #[test]
    fn a_setting_is_read_from_its_own_group() {
        let ini = "[General]\nTheme=no\n[Icons]\n# Theme=old\nTheme = breeze\n[KDE]\nSize=1\n";
        assert_eq!(setting(ini, "Icons", "Theme").as_deref(), Some("breeze"));
        assert_eq!(setting(ini, "Icons", "Size"), None);
        assert_eq!(setting(ini, "Missing", "Theme"), None);
    }
}
