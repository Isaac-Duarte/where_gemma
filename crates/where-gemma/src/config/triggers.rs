//! `triggers = { code = [":code", ":src"] }`: what each launcher command is typed as.

use std::collections::BTreeMap;

/// Every command whose triggers can be changed: its name in `triggers`, and its built-in
/// triggers, the one shown first.
pub const COMMANDS: [(&str, &[&str]); 15] = [
    ("code", &[":code", ":c"]),
    ("images", &[":images", ":image", ":i"]),
    ("audio", &[":audio", ":a"]),
    ("video", &[":video", ":videos", ":v"]),
    (
        "programs",
        &[":programs", ":program", ":apps", ":app", ":p"],
    ),
    ("clipboard", &[":cb", ":clip", ":clipboard"]),
    ("recent", &[":recent"]),
    // Not `:w`: that is Wikipedia's.
    ("windows", &[":windows", ":window", ":win"]),
    ("settings", &[":settings", ":prefs", ":config"]),
    ("pause", &[":pause"]),
    ("resume", &[":resume"]),
    ("snooze", &[":snooze"]),
    ("mode", &[":mode", ":effort"]),
    ("theme", &[":theme"]),
    ("quit", &[":quit"]),
];

pub type Triggers = BTreeMap<String, Vec<String>>;

/// `name`'s built-in triggers.
pub fn defaults(name: &str) -> Vec<String> {
    COMMANDS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, t)| t.iter().map(|s| s.to_string()).collect())
        .unwrap_or_default()
}

/// The prefixes of the built-in plugins and of the search engines `web` makes.
pub fn plugin_prefixes(web: where_gemma_builtins::WebSearchEnv) -> Vec<String> {
    let all = where_gemma_builtins::all(Default::default(), Default::default(), web);
    let prefixes = all
        .iter()
        .flat_map(|p| p.prefixes().into_iter().map(String::from));
    prefixes.collect()
}

/// The commands whose `over`ride breaks a rule, in `COMMANDS` order, and why. `taken` are the
/// plugins' and search engines' prefixes.
pub fn faults(over: &Triggers, taken: &[String]) -> Vec<(&'static str, String)> {
    let merged = |name: &str| over.get(name).cloned().unwrap_or_else(|| defaults(name));
    let mut out = Vec::new();
    for (name, _) in COMMANDS {
        let Some(list) = over.get(name) else { continue };
        let why = || {
            if list.is_empty() {
                return Some("keep at least one trigger".to_string());
            }
            for (i, t) in list.iter().enumerate() {
                if !t.starts_with(':') || t.len() < 2 || t.contains(char::is_whitespace) {
                    return Some(format!("{t:?} must start with : and have no spaces"));
                }
                if list[..i].contains(t) {
                    return Some(format!("{t} is listed twice"));
                }
                let other = COMMANDS
                    .iter()
                    .find(|(o, _)| *o != name && merged(o).contains(t));
                if let Some((other, _)) = other {
                    return Some(format!("{t} is already a trigger of {other}"));
                }
                if taken.contains(t) {
                    return Some(format!("{t} is already a plugin or search engine prefix"));
                }
            }
            None
        };
        if let Some(why) = why() {
            out.push((name, format!("{name}: {why}")));
        }
    }
    out
}

/// The overrides in a `triggers` value that keep the rules; the rest are reported and left
/// out, so those commands keep their built-in triggers.
pub fn read(raw: Option<&toml::Value>, taken: &[String]) -> Triggers {
    let Some(raw) = raw else {
        return Triggers::new();
    };
    let Some(table) = raw.as_table() else {
        eprintln!(
            "where-gemma: triggers = {raw} isn't a table like {{ code = [\":code\"] }}; ignoring it"
        );
        return Triggers::new();
    };
    let mut over = Triggers::new();
    for (name, v) in table {
        if !COMMANDS.iter().any(|(n, _)| n == name) {
            eprintln!("where-gemma: triggers: no command is called {name:?}; ignoring it");
            continue;
        }
        let list: Option<Vec<String>> = v
            .as_array()
            .and_then(|a| a.iter().map(|t| t.as_str().map(String::from)).collect());
        match list {
            Some(list) => {
                over.insert(name.clone(), list);
            }
            None => eprintln!(
                "where-gemma: triggers: {name} = {v} isn't a list of strings; using the built-in ones"
            ),
        }
    }
    // Dropping one puts its built-in triggers back, which may clash with another: again.
    loop {
        let bad = faults(&over, taken);
        if bad.is_empty() {
            return over;
        }
        for (name, why) in bad {
            eprintln!("where-gemma: triggers: {why}; using the built-in ones");
            over.remove(name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_text(text: &str) -> Triggers {
        let table: toml::Table = toml::from_str(text).unwrap();
        let taken = plugin_prefixes(Default::default());
        read(table.get("triggers"), &taken)
    }

    #[test]
    fn defaults_clash_with_nothing() {
        let taken = plugin_prefixes(Default::default());
        assert!(taken.contains(&":repo".to_string()), "{taken:?}");
        assert_eq!(faults(&Triggers::new(), &taken), []);
        let all: Vec<_> = COMMANDS.iter().flat_map(|(_, t)| t.iter()).collect();
        for t in &all {
            assert!(!taken.contains(&t.to_string()), "{t}");
            assert_eq!(all.iter().filter(|o| o == &t).count(), 1, "{t}");
        }
    }

    #[test]
    fn overrides_replace_and_bad_ones_are_dropped() {
        assert_eq!(read_text(""), Triggers::new());
        let over =
            read_text(r#"triggers = { code = [":code", ":src"], clipboard = [":cb", ":k"] }"#);
        assert_eq!(over["code"], [":code", ":src"]);
        assert_eq!(over["clipboard"], [":cb", ":k"]);

        // Unknown names, bad shapes, clashes and empty lists cost only themselves.
        let over = read_text(
            r#"triggers = { nope = [":x"], code = ":src", pause = [":p"], quit = [], theme = ["t"], images = [":pic"] }"#,
        );
        assert_eq!(over.keys().collect::<Vec<_>>(), ["images"]);
        // Two that clash with each other both go.
        let over = read_text(r#"triggers = { pause = [":z"], resume = [":z"] }"#);
        assert!(over.is_empty());
        // One dropped puts back a built-in trigger another took: that one goes too.
        let over = read_text(r#"triggers = { code = [":i"], images = [":g"] }"#);
        assert!(over.is_empty(), "{over:?}");
        assert!(read_text("triggers = 3").is_empty());
    }
}
