//! Built-in web search shortcuts (`:g`, `:ddg`, `:gh`, `:yt`, `:w`, `:mdn`, `:arch`, `:s`)
//! plus an unscoped fallback row for the default search engine.

use std::collections::HashSet;

use where_gemma_plugin::{Action, Item, Preview, Provider, SecondaryAction};

/// One search engine definition (built-in or from `config.toml`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchEngineConfig {
    pub id: String,
    pub name: String,
    pub prefixes: Vec<String>,
    pub url: String,
}

/// Configuration for the built-in web search providers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebSearchEnv {
    /// Default engine id, name, or prefix. `None` uses Google; `""` / `"off"` / `"none"` disables
    /// the unscoped fallback row and `s:` / `search:` aliases.
    pub default_engine: Option<String>,
    /// Custom engines from `config.toml`; matching id or prefix overrides a built-in engine.
    pub engines: Vec<SearchEngineConfig>,
}

/// One configured web search engine exposed as a launcher `Provider`.
pub struct SearchEngine {
    id: String,
    name: String,
    prefixes: Vec<String>,
    url: String,
    unscoped: bool,
}

impl SearchEngine {
    fn host(&self) -> &str {
        self.url
            .split_once("://")
            .map_or("", |(_, rest)| rest.split('/').next().unwrap_or(""))
    }

    fn homepage(&self) -> String {
        match self.url.split_once("://") {
            Some((scheme, rest)) => {
                let host = rest.split('/').next().unwrap_or("");
                format!("{scheme}://{host}/")
            }
            None => self.url.clone(),
        }
    }

    fn search_url(&self, query: &str) -> String {
        self.url.replace("{}", &percent_encode(query))
    }
}

impl Provider for SearchEngine {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn prefixes(&self) -> Vec<&str> {
        self.prefixes.iter().map(String::as_str).collect()
    }

    fn unscoped(&self) -> bool {
        self.unscoped
    }

    fn query(&self, query: &str, scoped: bool) -> Vec<Item> {
        let query = query.trim();
        let host = self.host();
        if query.is_empty() {
            if !scoped {
                return Vec::new();
            }
            let home = self.homepage();
            return vec![Item {
                id: "home".into(),
                title: format!("Search {}", self.name),
                subtitle: format!("Type to search, or press Enter to open {host}"),
                icon: "globe".into(),
                verb: "Open".into(),
                priority: 100,
                preview: Some(Preview::Hero {
                    value: self.name.clone(),
                    detail: home.clone(),
                }),
                action: Action::Open { target: home },
                secondary: None,
                extra_actions: Vec::new(),
            }];
        }

        let url = self.search_url(query);
        vec![Item {
            id: "search".into(),
            title: format!("Search {} for \"{query}\"", self.name),
            subtitle: host.to_string(),
            icon: "globe".into(),
            verb: "Search".into(),
            priority: if scoped { 100 } else { -10 },
            preview: Some(Preview::Hero {
                value: query.to_string(),
                detail: format!("Search {} · {url}", self.name),
            }),
            action: Action::Open {
                target: url.clone(),
            },
            secondary: Some(SecondaryAction {
                verb: "Copy URL".into(),
                action: Action::Copy { text: url },
            }),
            extra_actions: Vec::new(),
        }]
    }
}

/// Builds the list of web search providers from built-in defaults plus user overrides.
pub fn providers(env: WebSearchEnv) -> Vec<Box<dyn Provider>> {
    let mut engines = builtin_engines();

    for custom in env.engines {
        let Some(custom) = normalize_engine(custom) else {
            continue;
        };
        let custom_prefixes: HashSet<String> = custom.prefixes.iter().cloned().collect();
        for existing in &mut engines {
            existing.prefixes.retain(|p| !custom_prefixes.contains(p));
        }
        engines.retain(|e| e.id != custom.id && !e.prefixes.is_empty());
        engines.push(custom);
    }

    let default_idx = resolve_default(&engines, env.default_engine.as_deref());
    let taken: HashSet<String> = engines
        .iter()
        .flat_map(|e| e.prefixes.iter().cloned())
        .collect();

    engines
        .into_iter()
        .enumerate()
        .map(|(i, mut cfg)| {
            let is_default = default_idx == Some(i);
            if is_default {
                for alias in [":s", ":search"] {
                    if !taken.contains(alias) {
                        cfg.prefixes.push(alias.into());
                    }
                }
            }
            Box::new(SearchEngine {
                id: format!("search-{}", cfg.id),
                name: cfg.name,
                prefixes: cfg.prefixes,
                url: cfg.url,
                unscoped: is_default,
            }) as Box<dyn Provider>
        })
        .collect()
}

fn builtin_engines() -> Vec<SearchEngineConfig> {
    let engine = |id: &str, name: &str, prefixes: &[&str], url: &str| SearchEngineConfig {
        id: id.into(),
        name: name.into(),
        prefixes: prefixes.iter().map(|s| (*s).into()).collect(),
        url: url.into(),
    };
    vec![
        engine(
            "google",
            "Google",
            &[":g", ":google"],
            "https://www.google.com/search?q={}",
        ),
        engine("ddg", "DuckDuckGo", &[":ddg"], "https://duckduckgo.com/?q={}"),
        engine(
            "github",
            "GitHub",
            &[":gh", ":github"],
            "https://github.com/search?q={}",
        ),
        engine(
            "youtube",
            "YouTube",
            &[":yt", ":youtube"],
            "https://www.youtube.com/results?search_query={}",
        ),
        engine(
            "wikipedia",
            "Wikipedia",
            &[":w", ":wiki"],
            "https://en.wikipedia.org/w/index.php?search={}",
        ),
        engine(
            "mdn",
            "MDN",
            &[":mdn"],
            "https://developer.mozilla.org/en-US/search?q={}",
        ),
        engine(
            "arch",
            "Arch Wiki",
            &[":arch"],
            "https://wiki.archlinux.org/index.php?search={}",
        ),
    ]
}

fn normalize_engine(cfg: SearchEngineConfig) -> Option<SearchEngineConfig> {
    let name = cfg.name.trim().to_string();
    let url = cfg.url.trim().to_string();
    if name.is_empty()
        || !(url.starts_with("https://") || url.starts_with("http://"))
        || !url.contains("{}")
    {
        return None;
    }
    let mut seen = HashSet::new();
    let prefixes: Vec<String> = cfg
        .prefixes
        .into_iter()
        .filter_map(|p| {
            let bare = p.trim().trim_matches(':').to_lowercase();
            if bare.is_empty() {
                return None;
            }
            let p = format!(":{bare}");
            seen.insert(p.clone()).then_some(p)
        })
        .collect();
    if prefixes.is_empty() {
        return None;
    }
    let id = slug(&cfg.id)
        .or_else(|| slug(&name))
        .or_else(|| slug(prefixes[0].trim_matches(':')))?;
    Some(SearchEngineConfig {
        id,
        name,
        prefixes,
        url,
    })
}

fn slug(s: &str) -> Option<String> {
    let out: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    (!out.is_empty()).then_some(out)
}

fn resolve_default(engines: &[SearchEngineConfig], wanted: Option<&str>) -> Option<usize> {
    if engines.is_empty() {
        return None;
    }
    let target = match wanted {
        Some(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("off")
                || trimmed.eq_ignore_ascii_case("none")
            {
                return None;
            }
            trimmed
        }
        None => "google",
    };
    let bare = target.trim_matches(':');
    engines
        .iter()
        .position(|e| {
            e.id.eq_ignore_ascii_case(bare)
                || e.name.eq_ignore_ascii_case(bare)
                || e.prefixes
                    .iter()
                    .any(|p| p.trim_matches(':').eq_ignore_ascii_case(bare))
        })
        .or(Some(0))
}

/// RFC 3986 percent-encoding for URL query values (and path segments).
pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_encodes_spaces_punctuation_and_utf8() {
        assert_eq!(percent_encode("rust lang"), "rust%20lang");
        assert_eq!(percent_encode("a&b=c+d#e"), "a%26b%3Dc%2Bd%23e");
        assert_eq!(percent_encode("café"), "caf%C3%A9");
        assert_eq!(percent_encode("Az09-_.~"), "Az09-_.~");
    }

    #[test]
    fn default_engine_gets_unscoped_fallback_and_generic_aliases() {
        let list = providers(WebSearchEnv::default());
        let google = list.iter().find(|p| p.id() == "search-google").unwrap();
        assert!(google.unscoped());
        assert!(google.prefixes().contains(&":g"));
        assert!(google.prefixes().contains(&":s"));
        assert!(google.prefixes().contains(&":search"));

        let ddg = list.iter().find(|p| p.id() == "search-ddg").unwrap();
        assert!(!ddg.unscoped());
        assert!(!ddg.prefixes().contains(&":s"));

        let unscoped = google.query("rust async", false);
        assert_eq!(unscoped.len(), 1);
        assert!(unscoped[0].priority < 0);
        assert_eq!(
            unscoped[0].action,
            Action::Open {
                target: "https://www.google.com/search?q=rust%20async".into()
            }
        );

        let scoped = google.query("rust async", true);
        assert_eq!(scoped.len(), 1);
        assert!(scoped[0].priority >= 80);
    }

    #[test]
    fn custom_engine_can_override_prefix_and_become_default() {
        let env = WebSearchEnv {
            default_engine: Some("kagi".into()),
            engines: vec![SearchEngineConfig {
                id: String::new(),
                name: "Kagi".into(),
                prefixes: vec!["k".into(), ":g".into()],
                url: "https://kagi.com/search?q={}".into(),
            }],
        };
        let list = providers(env);
        let kagi = list.iter().find(|p| p.id() == "search-kagi").unwrap();
        assert!(kagi.unscoped());
        assert!(kagi.prefixes().contains(&":k"));
        assert!(kagi.prefixes().contains(&":g"));
        assert!(kagi.prefixes().contains(&":s"));

        let google = list.iter().find(|p| p.id() == "search-google").unwrap();
        assert!(!google.unscoped());
        assert!(!google.prefixes().contains(&":g"));
        assert!(google.prefixes().contains(&":google"));
    }

    #[test]
    fn off_disables_unscoped_fallback_but_keeps_prefixes() {
        let env = WebSearchEnv {
            default_engine: Some("off".into()),
            engines: Vec::new(),
        };
        let list = providers(env);
        assert!(list.iter().all(|p| !p.unscoped()));
        assert!(list.iter().all(|p| !p.prefixes().contains(&":s")));
        assert!(list.iter().any(|p| p.prefixes().contains(&":g")));
    }

    #[test]
    fn rejects_invalid_scheme_or_missing_placeholder() {
        let env = WebSearchEnv {
            default_engine: None,
            engines: vec![
                SearchEngineConfig {
                    id: "bad1".into(),
                    name: "Bad1".into(),
                    prefixes: vec!["b1:".into()],
                    url: "file:///etc/passwd?{}".into(),
                },
                SearchEngineConfig {
                    id: "bad2".into(),
                    name: "Bad2".into(),
                    prefixes: vec!["b2:".into()],
                    url: "https://example.com/search".into(),
                },
            ],
        };
        let list = providers(env);
        assert!(!list.iter().any(|p| p.id() == "search-bad1"));
        assert!(!list.iter().any(|p| p.id() == "search-bad2"));
    }
}
