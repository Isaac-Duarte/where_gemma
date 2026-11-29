//! The file of an icon in the theme the desktop uses (Icon Theme Specification): the theme,
//! what it inherits, `hicolor`, then loose files.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::desktop::{data_dirs, home, kde_setting};

pub struct Theme {
    pub name: String,
    /// Every directory to look in, best first.
    dirs: Vec<PathBuf>,
}

/// `group → key → value` of an `index.theme`.
fn groups(ini: &str) -> HashMap<&str, HashMap<&str, &str>> {
    let mut groups: HashMap<&str, HashMap<&str, &str>> = HashMap::new();
    let mut group = "";
    for line in ini.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            group = name;
        } else if !line.starts_with('#')
            && let Some((key, value)) = line.split_once('=')
        {
            let keys = groups.entry(group).or_default();
            keys.insert(key.trim_end(), value.trim_start());
        }
    }
    groups
}

/// How far a theme directory's icons are from `want` pixels: (not a match, distance).
fn distance(keys: &HashMap<&str, &str>, want: i32) -> (bool, i32) {
    let number = |key| keys.get(key).and_then(|v| v.parse::<i32>().ok());
    let size = number("Size").unwrap_or(0);
    let scale = number("Scale").unwrap_or(1);
    let (low, high) = match keys.get("Type") {
        Some(&"Fixed") => (size, size),
        Some(&"Scalable") => (
            number("MinSize").unwrap_or(size),
            number("MaxSize").unwrap_or(size),
        ),
        _ => {
            let threshold = number("Threshold").unwrap_or(2);
            (size - threshold, size + threshold)
        }
    };
    let off = (low * scale - want).max(want - high * scale).max(0);
    (scale != 1 || off != 0, off)
}

/// Name of the active desktop icon theme.
pub fn current_name() -> String {
    kde_setting("Icons", "Theme").unwrap_or_else(|| "breeze".into())
}

impl Theme {
    /// The user's theme, for icons `size` pixels across. Reads the theme indexes.
    pub fn current(size: i32) -> Self {
        let name = current_name();
        let mut bases = vec![home().join(".icons")];
        bases.extend(data_dirs().into_iter().map(|d| d.join("icons")));
        Self::load(name, &bases, Path::new("/usr/share/pixmaps"), size)
    }

    fn load(name: String, bases: &[PathBuf], loose: &Path, size: i32) -> Self {
        let mut dirs = Vec::new();
        // Depth first through the inherited themes, `hicolor` always last.
        let mut queue = vec!["hicolor".to_string(), name.clone()];
        let mut seen = Vec::new();
        while let Some(theme) = queue.pop() {
            if seen.contains(&theme) || (theme == "hicolor" && !queue.is_empty()) {
                continue;
            }
            let index = bases
                .iter()
                .find_map(|b| std::fs::read_to_string(b.join(&theme).join("index.theme")).ok())
                .unwrap_or_default();
            let groups = groups(&index);
            let head = |key: &str| {
                let value = groups.get("Icon Theme").and_then(|g| g.get(key));
                value
                    .copied()
                    .unwrap_or_default()
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            };
            let parents: Vec<&str> = head("Inherits").collect();
            queue.extend(parents.into_iter().rev().map(str::to_string));
            let mut found = Vec::new();
            for sub in head("Directories").chain(head("ScaledDirectories")) {
                let Some(keys) = groups.get(sub) else {
                    continue;
                };
                let rank = distance(keys, size);
                let at = bases.iter().map(|b| b.join(&theme).join(sub));
                found.extend(at.filter(|d| d.is_dir()).map(|d| (rank, d)));
            }
            // Stable: equals keep the theme's own order.
            found.sort_by_key(|(rank, _)| *rank);
            dirs.extend(found.into_iter().map(|(_, d)| d));
            seen.push(theme);
        }
        dirs.extend(bases.iter().cloned());
        dirs.push(loose.to_path_buf());
        Self { name, dirs }
    }

    /// The file for an `Icon=` value: a path, or a name looked up in the theme.
    pub fn find(&self, icon: &str) -> Option<PathBuf> {
        if icon.starts_with('/') {
            return Some(PathBuf::from(icon)).filter(|p| p.is_file());
        }
        // Some entries name a file, though the spec wants the bare name.
        let name = [".png", ".svg", ".xpm"]
            .iter()
            .find_map(|ext| icon.strip_suffix(ext))
            .unwrap_or(icon);
        // XPM, the spec's third format, isn't decoded.
        self.dirs
            .iter()
            .flat_map(|d| ["png", "svg"].map(|ext| d.join(format!("{name}.{ext}"))))
            .find(|p| p.is_file())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_theme_then_its_parents_then_hicolor_then_loose_files() {
        let dir = std::env::temp_dir().join(format!("wg-icons-{}", std::process::id()));
        let put = |at: &str, text: &str| {
            let path = dir.join(at);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let index = |inherits: &str| {
            format!(
                "[Icon Theme]\nInherits={inherits}\nDirectories=16,64,scalable\n\
                 [16]\nSize=16\nType=Fixed\n[64]\nSize=64\nType=Fixed\n\
                 [scalable]\nSize=48\nType=Scalable\nMinSize=16\nMaxSize=256\n"
            )
        };
        put("icons/mine/index.theme", &index("parent,hicolor"));
        put("icons/parent/index.theme", &index("hicolor"));
        put("icons/hicolor/index.theme", &index(""));
        for file in [
            "icons/mine/16/small.png",
            "icons/mine/16/sized.png",
            "icons/mine/64/sized.png",
            "icons/parent/64/inherited.png",
            "icons/hicolor/64/inherited.png",
            "icons/hicolor/scalable/base.svg",
            "pixmaps/loose.png",
        ] {
            put(file, "");
        }
        let theme = Theme::load(
            "mine".into(),
            &[dir.join("icons")],
            &dir.join("pixmaps"),
            64,
        );
        let found = |name: &str| {
            let path = theme.find(name)?;
            Some(
                path.strip_prefix(&dir)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string(),
            )
        };
        let is = |name: &str, at: &str| assert_eq!(found(name).as_deref(), Some(at), "{name}");
        is("sized", "icons/mine/64/sized.png");
        // Only a small one: the theme's own beats looking elsewhere.
        is("small", "icons/mine/16/small.png");
        is("inherited", "icons/parent/64/inherited.png");
        is("base.png", "icons/hicolor/scalable/base.svg");
        is("loose", "pixmaps/loose.png");
        assert_eq!(found("absent"), None);
        let absolute = dir.join("pixmaps/loose.png");
        assert_eq!(theme.find(absolute.to_str().unwrap()), Some(absolute));
        assert_eq!(theme.find("/nonexistent.png"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
