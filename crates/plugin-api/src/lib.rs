//! Wire protocol and trait shared by `where-gemma` built-in and external NDJSON stdio plugins.

use std::io::{self, BufRead, Write};

use serde::{Deserialize, Serialize};

/// A message sent from `where-gemma` to an external plugin worker over stdin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Query {
        id: u64,
        query: String,
        scoped: bool,
    },
    Activate {
        id: String,
        secondary: bool,
    },
}

/// A message returned from an external plugin worker over stdout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Results {
        id: u64,
        items: Vec<Item>,
    },
    Activated {
        ok: bool,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        action: Option<Action>,
    },
}

/// One launcher row returned by a plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// Stable per-plugin identifier, used to preserve selection and trigger callbacks.
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    /// Bundled icon hint (`"calculator"`, `"puzzle"`, `"terminal"`, `"command"`) or desktop icon name.
    #[serde(default)]
    pub icon: String,
    /// Footer Enter verb; falls back to `action.default_verb()` when empty.
    #[serde(default)]
    pub verb: String,
    /// Scores `>= 80` claim default Enter selection over files and apps when unscoped;
    /// scores `< 0` render below files and apps as fallback actions.
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub preview: Option<Preview>,
    pub action: Action,
    #[serde(default)]
    pub secondary: Option<SecondaryAction>,
    #[serde(default)]
    pub extra_actions: Vec<SecondaryAction>,
}

/// Content rendered in the launcher's right-hand preview pane.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Preview {
    Hero {
        value: String,
        #[serde(default)]
        detail: String,
    },
    Text {
        text: String,
        #[serde(default)]
        mono: bool,
    },
}

/// What happens when the user presses `Enter` (or `Ctrl+Enter` for a secondary action).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    Copy {
        text: String,
    },
    Open {
        target: String,
    },
    Launch {
        argv: Vec<String>,
        #[serde(default)]
        cwd: Option<String>,
    },
    Callback,
}

impl Action {
    /// Default footer label shown when `Item::verb` is empty.
    pub fn default_verb(&self) -> &'static str {
        match self {
            Self::Copy { .. } => "Copy",
            Self::Open { .. } => "Open",
            Self::Launch { .. } => "Launch",
            Self::Callback => "Run",
        }
    }
}

/// Optional `Ctrl+Enter` action on a plugin item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecondaryAction {
    pub verb: String,
    pub action: Action,
}

/// Implemented by built-in providers and by external Rust workers driving `run_worker`.
pub trait Provider: Send + Sync {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn prefixes(&self) -> Vec<&str>;
    fn unscoped(&self) -> bool {
        true
    }
    fn query(&self, query: &str, scoped: bool) -> Vec<Item>;
    fn activate(&self, _id: &str, _secondary: bool) -> Result<Option<Action>, String> {
        Ok(None)
    }
    /// Called before displaying or reloading providers (e.g. when the launcher opens).
    fn refresh(&self) {}
    /// Too costly or private to load unasked: `refresh` waits until its prefix is used.
    fn on_demand(&self) -> bool {
        false
    }
}

/// Runs a persistent NDJSON stdio worker loop over stdin/stdout for `provider`.
pub fn run_worker(provider: &impl Provider) -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    run_io(provider, stdin.lock(), stdout.lock())
}

/// Testable worker loop reading one JSON request per line and writing one JSON response per line.
pub fn run_io(
    provider: &impl Provider,
    input: impl BufRead,
    mut output: impl Write,
) -> io::Result<()> {
    for line in input.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(trimmed) {
            Ok(req) => req,
            Err(e) => {
                eprintln!("where-gemma-plugin: invalid request: {e}");
                continue;
            }
        };
        let resp = match req {
            Request::Query { id, query, scoped } => Response::Results {
                id,
                items: provider.query(&query, scoped),
            },
            Request::Activate { id, secondary } => match provider.activate(&id, secondary) {
                Ok(action) => Response::Activated {
                    ok: true,
                    error: None,
                    action,
                },
                Err(error) => Response::Activated {
                    ok: false,
                    error: Some(error),
                    action: None,
                },
            },
        };
        serde_json::to_writer(&mut output, &resp).map_err(io::Error::other)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    struct EchoProvider;

    impl Provider for EchoProvider {
        fn id(&self) -> &str {
            "echo"
        }
        fn name(&self) -> &str {
            "Echo"
        }
        fn prefixes(&self) -> Vec<&str> {
            vec!["echo:"]
        }
        fn query(&self, query: &str, scoped: bool) -> Vec<Item> {
            if !scoped && query.is_empty() {
                return Vec::new();
            }
            vec![Item {
                id: "first".into(),
                title: query.to_string(),
                subtitle: "Copy text".into(),
                icon: "terminal".into(),
                verb: String::new(),
                priority: 90,
                preview: Some(Preview::Text {
                    text: query.to_string(),
                    mono: true,
                }),
                action: Action::Copy {
                    text: query.to_string(),
                },
                secondary: Some(SecondaryAction {
                    verb: "Run callback".into(),
                    action: Action::Callback,
                }),
                extra_actions: Vec::new(),
            }]
        }
        fn activate(&self, id: &str, secondary: bool) -> Result<Option<Action>, String> {
            match (id, secondary) {
                ("first", true) => Ok(Some(Action::Copy {
                    text: "activated".into(),
                })),
                ("bad", _) => Err("unknown item".into()),
                _ => Ok(None),
            }
        }
    }

    #[test]
    fn protocol_messages_round_trip() {
        let reqs = [
            Request::Query {
                id: 7,
                query: "1 + 2".into(),
                scoped: false,
            },
            Request::Activate {
                id: "item-1".into(),
                secondary: true,
            },
        ];
        for req in reqs {
            let line = serde_json::to_string(&req).unwrap();
            assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), req);
        }

        let resp = Response::Results {
            id: 7,
            items: vec![Item {
                id: "res".into(),
                title: "3".into(),
                subtitle: "1 + 2".into(),
                icon: "calculator".into(),
                verb: "Copy".into(),
                priority: 100,
                preview: Some(Preview::Hero {
                    value: "3".into(),
                    detail: "1 + 2".into(),
                }),
                action: Action::Copy { text: "3".into() },
                secondary: Some(SecondaryAction {
                    verb: "Copy equation".into(),
                    action: Action::Copy {
                        text: "1 + 2 = 3".into(),
                    },
                }),
                extra_actions: Vec::new(),
            }],
        };
        let line = serde_json::to_string(&resp).unwrap();
        assert_eq!(serde_json::from_str::<Response>(&line).unwrap(), resp);
        assert_eq!(Action::Callback.default_verb(), "Run");
        assert_eq!(Action::Open { target: "x".into() }.default_verb(), "Open");
        assert_eq!(
            Action::Launch {
                argv: vec![],
                cwd: None,
            }
            .default_verb(),
            "Launch"
        );

        // External JSON plugins written before `extra_actions` / `cwd` still deserialize cleanly.
        let legacy = r#"{"type":"results","id":9,"items":[{"id":"x","title":"X","action":{"kind":"launch","argv":["zed","."]}}]}"#;
        let parsed: Response = serde_json::from_str(legacy).unwrap();
        let Response::Results { id, items } = parsed else {
            panic!("expected results");
        };
        assert_eq!(id, 9);
        assert!(items[0].extra_actions.is_empty());
        assert_eq!(
            items[0].action,
            Action::Launch {
                argv: vec!["zed".into(), ".".into()],
                cwd: None,
            }
        );
    }

    #[test]
    fn worker_loop_handles_queries_and_activations() {
        let input = [
            serde_json::to_string(&Request::Query {
                id: 1,
                query: "hello".into(),
                scoped: true,
            })
            .unwrap(),
            serde_json::to_string(&Request::Activate {
                id: "first".into(),
                secondary: true,
            })
            .unwrap(),
            serde_json::to_string(&Request::Activate {
                id: "bad".into(),
                secondary: false,
            })
            .unwrap(),
        ]
        .join("\n");
        let mut out = Vec::new();
        run_io(&EchoProvider, Cursor::new(input), &mut out).unwrap();
        let lines: Vec<Response> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert!(matches!(&lines[0], Response::Results { id: 1, items } if items.len() == 1));
        assert_eq!(
            lines[1],
            Response::Activated {
                ok: true,
                error: None,
                action: Some(Action::Copy {
                    text: "activated".into()
                }),
            }
        );
        assert_eq!(
            lines[2],
            Response::Activated {
                ok: false,
                error: Some("unknown item".into()),
                action: None,
            }
        );
    }
}
