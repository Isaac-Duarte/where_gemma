//! Asking for results as the query changes: names first, then the model's, one search at a time.

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui_kit::*;

use super::{Launcher, Scope, Step};
use crate::app::Core;
use crate::index::embed::{self, Unavailable};
use crate::index::store::{Hit, Quick};

/// How long a search may run before the name matches replace what's listed and
/// "Searching by meaning…" shows. A warm model answers well inside it, so neither flickers.
const GRACE: Duration = Duration::from_millis(100);

/// While the GPU is busy, a shown query is tried again this often (past the embedder's cooldown).
const RETRY: Duration = Duration::from_secs(12);

/// Name matches listed above the meaning matches.
const NAMES: usize = 3;

/// A search's answer: name matches, and everything else in its own order.
#[derive(Default)]
struct Found {
    names: Vec<Hit>,
    rest: Vec<Hit>,
}

/// The two bands as one list: up to `NAMES` name matches, then the rest without them. Also
/// says how many are names.
fn bands(found: Found) -> (Vec<Hit>, usize) {
    let Found {
        mut names,
        mut rest,
    } = found;
    names.truncate(NAMES);
    rest.retain(|h| names.iter().all(|n| n.path != h.path));
    let n = names.len();
    names.append(&mut rest);
    (names, n)
}

/// What can be listed without the model: the names, then the files with the words.
fn without_model(quick: Quick) -> Found {
    let Quick { mut names, words } = quick;
    let mut rest = names.split_off(names.len().min(NAMES));
    rest.extend(words);
    Found { names, rest }
}

/// Why meaning results are missing.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Trouble {
    pub(super) headline: String,
    /// The raw error, shown on request.
    pub(super) detail: String,
    /// Resolves by itself: amber, and tried again.
    pub(super) waiting: bool,
}

impl Trouble {
    fn missing_model() -> Self {
        Self {
            headline: "The model file is missing. Showing name and word matches only.".into(),
            detail: String::new(),
            waiting: false,
        }
    }

    fn search(e: &anyhow::Error) -> Self {
        let detail = format!("{e:#}");
        let busy = e.is::<Unavailable>() && embed::device_error(&detail);
        let headline = match () {
            _ if busy => "Waiting for graphics memory. Showing name and word matches.",
            _ if e.is::<Unavailable>() => {
                "The model could not be loaded. Showing name and word matches only."
            }
            _ => "Search by meaning failed. Showing name and word matches only.",
        };
        Self {
            headline: headline.into(),
            detail,
            waiting: busy,
        }
    }
}

/// A failed search: why, and what to list instead (`None` keeps the current results).
type Failed = (Trouble, Option<Found>);

type Search = Box<dyn FnOnce(&Core) -> Result<Found, Failed> + Send>;

pub(super) struct Job {
    generation: u64,
    query: String,
    search: Search,
}

/// Where the selection lands in new results: on the picked file if it is still listed.
fn reselect(picked: Option<&Path>, hits: &[Hit]) -> Option<usize> {
    picked.and_then(|p| hits.iter().position(|h| h.path == p))
}

/// The rest of a query typed with the `code:` prefix.
fn code_prefix(typed: &str) -> Option<&str> {
    Some(typed.trim_start().strip_prefix("code:")?.trim_start())
}

impl Launcher {
    /// The field changed.
    pub(super) fn typed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_error = None;
        if let Some(rest) = code_prefix(&self.value(cx)).map(str::to_string) {
            (self.scope, self.back) = (Some(Scope::Code), Vec::new());
            self.set_query(rest, window, cx);
        }
        // Typing replaces a search by example with a search by words.
        if matches!(self.scope, Some(Scope::Similar(_))) {
            if self.value(cx).trim().is_empty() {
                return;
            }
            (self.scope, self.back) = (None, Vec::new());
            self.clear(cx);
        }
        self.search(cx);
    }

    /// Searches for what the field and chip say now.
    pub(super) fn search(&mut self, cx: &mut Context<Self>) {
        if let Some(Scope::Similar(path)) = self.scope.clone() {
            return self.search_like(path, cx);
        }
        let query = self.value(cx).trim().to_string();
        if query.is_empty() {
            return self.clear(cx);
        }
        let full = match self.scope {
            Some(Scope::Code) => format!("code:{query}"),
            _ => query.clone(),
        };
        let q = full.clone();
        let search = Box::new(move |core: &Core| {
            if core.model_missing {
                let quick = core.quick(&q).unwrap_or_default();
                return Err((Trouble::missing_model(), Some(without_model(quick))));
            }
            // Side by side: reading every file name mustn't delay the model's answer.
            let (quick, found) = std::thread::scope(|s| {
                let found = s.spawn(|| core.search(&q));
                (core.quick(&q).unwrap_or_default(), found.join())
            });
            match found.unwrap_or_else(|_| Err(anyhow::anyhow!("the search stopped"))) {
                Ok(rest) => Ok(Found {
                    names: quick.names,
                    rest,
                }),
                Err(e) => Err((Trouble::search(&e), Some(without_model(quick)))),
            }
        });
        self.run(cx, query, Some(full), search);
    }

    /// Shows files like `path`, as a step that Backspace undoes if there was something to
    /// return to.
    pub(super) fn example(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.value(cx);
        if self.scope.is_some() || !query.trim().is_empty() {
            self.back.push(Step {
                scope: self.scope.take(),
                query,
                selected: self.hits.get(self.selected).map(|h| h.path.clone()),
            });
        }
        self.set_query(String::new(), window, cx);
        self.open_error = None;
        self.scope = Some(Scope::Similar(path.clone()));
        self.clear(cx);
        self.search_like(path, cx);
    }

    fn search_like(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.picked = false;
        let search = Box::new(move |core: &Core| {
            let found = match core.model_missing {
                true => Err(anyhow::anyhow!(
                    "Finding similar files needs the model file."
                )),
                false => core.search_like(&path),
            };
            match found {
                Ok(rest) => Ok(Found {
                    names: Vec::new(),
                    rest,
                }),
                Err(e) => {
                    let mut trouble = Trouble::search(&e);
                    // Nothing else to show, so the error is the headline.
                    trouble.headline = format!("{e:#}");
                    trouble.detail.clear();
                    Err((trouble, Some(Found::default())))
                }
            }
        });
        self.run(cx, String::new(), None, search);
    }

    pub(super) fn step_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.back.pop() {
            Some(step) => {
                self.scope = step.scope;
                self.set_query(step.query, window, cx);
                self.clear(cx);
                self.wanted = step.selected;
            }
            // Nothing to return to: the chip goes, the words stay.
            None => {
                if matches!(self.scope.take(), Some(Scope::Similar(_))) {
                    self.clear(cx);
                }
            }
        }
        self.search(cx);
        cx.notify();
    }

    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        (self.answered, self.listed) = (self.generation, self.generation);
        self.next = None;
        self.hits.clear();
        self.names = 0;
        self.query.clear();
        self.trouble = None;
        self.picked = false;
        self.wanted = None;
        self.slow = false;
        cx.notify();
    }

    pub(super) fn searching(&self) -> bool {
        self.answered < self.generation
    }

    /// Queues the model's search, and lists the name matches (`typed` names them) if it takes a
    /// while.
    fn run(
        &mut self,
        cx: &mut Context<Self>,
        query: String,
        typed: Option<String>,
        search: Search,
    ) {
        self.generation += 1;
        let generation = self.generation;
        self.next = Some(Job {
            generation,
            query: query.clone(),
            search,
        });
        let core = self.core.clone();
        cx.spawn(async move |this, cx| {
            // With nothing to replace, or a model known to be slow, match names at once. Else
            // give the model `GRACE` first: when warm it answers, and this costs nothing.
            let Ok(at_once) = this.update(cx, |this, _| this.hits.is_empty() || this.slow) else {
                return;
            };
            if !at_once {
                cx.background_executor().timer(GRACE).await;
            }
            if this
                .update(cx, |this, _| this.answered >= generation)
                .unwrap_or(true)
            {
                return;
            }
            let names = match typed {
                Some(typed) => {
                    cx.background_executor()
                        .spawn(async move { core.quick(&typed).unwrap_or_default().names })
                        .await
                }
                None => Vec::new(),
            };
            let _ = this.update(cx, |this, cx| {
                // Only if newer than what's listed and the model hasn't got there first.
                let new = generation > this.listed && generation > this.answered;
                if new && !(names.is_empty() && this.hits.is_empty()) {
                    let rest = Vec::new();
                    this.apply(generation, Found { names, rest }, query);
                    this.by_words = false;
                    cx.notify();
                }
            });
            if at_once {
                cx.background_executor().timer(GRACE).await;
            }
            let _ = this.update(cx, |this, cx| {
                if generation > this.answered {
                    this.slow = true;
                    cx.notify();
                }
            });
        })
        .detach();
        self.pump(cx);
        cx.notify();
    }

    /// Starts the waiting model search, if none is running.
    fn pump(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(job) = self.next.take() else {
            return;
        };
        self.busy = true;
        let core = self.core.clone();
        cx.spawn(async move |this, cx| {
            let search = job.search;
            let res = cx
                .background_executor()
                .spawn(async move { search(&core) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                // Results for an older query still beat a still older list.
                if job.generation >= this.listed {
                    this.answered = job.generation;
                    this.slow &= this.searching();
                    match res {
                        Ok(found) => {
                            this.apply(job.generation, found, job.query);
                            this.by_words = false;
                            this.trouble = None;
                        }
                        Err((trouble, instead)) => {
                            if let Some(found) = instead {
                                this.apply(job.generation, found, job.query);
                                this.by_words = true;
                            }
                            if trouble.waiting {
                                this.retry_later(job.generation, cx);
                            }
                            this.trouble = Some(trouble);
                        }
                    }
                    if !this.searching() {
                        this.wanted = None;
                    }
                    cx.notify();
                }
                this.pump(cx);
            });
        })
        .detach();
    }

    /// Searches again in a while, if the same query is still waiting for the GPU.
    fn retry_later(&self, generation: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RETRY).await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation && this.trouble.as_ref().is_some_and(|t| t.waiting)
                {
                    this.search(cx);
                }
            });
        })
        .detach();
    }

    fn apply(&mut self, generation: u64, mut found: Found, query: String) {
        // Names already on screen for this search don't move.
        if self.listed == generation {
            found.names = self.hits[..self.names].to_vec();
        }
        let (hits, names) = bands(found);
        let was = self.hits.get(self.selected).map(|h| h.path.clone());
        let keep = self
            .wanted
            .as_deref()
            .or(was.as_deref().filter(|_| self.picked));
        let found = reselect(keep, &hits);
        let ix = found.unwrap_or(0);
        let moved = ix != self.selected || was.as_ref() != hits.get(ix).map(|h| &h.path);
        self.picked = found.is_some();
        self.selected = ix;
        self.hits = hits;
        self.names = names;
        self.query = query;
        self.listed = generation;
        // Scroll only when the selection moves, so a wheel-scrolled list stays put.
        if moved {
            self.reveal_selected();
        }
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: the gpui glob would shadow `#[test]`.
    use super::{Found, Quick, bands, code_prefix, reselect, without_model};
    use crate::index::store::Hit;
    use std::path::Path;

    fn hit(path: &str) -> Hit {
        Hit {
            path: path.into(),
            loc: String::new(),
            text: String::new(),
            score: 0.,
            mtime: 0,
            similar: Vec::new(),
        }
    }

    fn hits(paths: &[&str]) -> Vec<Hit> {
        paths.iter().map(|p| hit(p)).collect()
    }

    fn paths(hits: &[Hit]) -> Vec<&str> {
        hits.iter().map(|h| h.path.to_str().unwrap()).collect()
    }

    #[test]
    fn the_picked_file_stays_selected() {
        let hits = hits(&["/a", "/b"]);
        assert_eq!(reselect(Some(Path::new("/b")), &hits), Some(1));
        assert_eq!(reselect(Some(Path::new("/gone")), &hits), None);
        assert_eq!(reselect(None, &hits), None);
    }

    #[test]
    fn names_lead_and_are_not_repeated() {
        let (all, names) = bands(Found {
            names: hits(&["/n1", "/n2"]),
            rest: hits(&["/m1", "/n2", "/m2"]),
        });
        assert_eq!((paths(&all), names), (vec!["/n1", "/n2", "/m1", "/m2"], 2));
        // At most three names; a fourth stays wherever meaning ranked it.
        let (all, names) = bands(Found {
            names: hits(&["/1", "/2", "/3", "/4"]),
            rest: hits(&["/m", "/4"]),
        });
        assert_eq!(
            (paths(&all), names),
            (vec!["/1", "/2", "/3", "/m", "/4"], 3)
        );
        // Without the model, the names past three lead the word matches.
        let (all, names) = bands(without_model(Quick {
            names: hits(&["/1", "/2", "/3", "/4"]),
            words: hits(&["/w"]),
        }));
        assert_eq!(
            (paths(&all), names),
            (vec!["/1", "/2", "/3", "/4", "/w"], 3)
        );
        assert_eq!(bands(Found::default()).1, 0);
    }

    #[test]
    fn the_code_prefix_becomes_a_chip() {
        assert_eq!(code_prefix("code:"), Some(""));
        assert_eq!(code_prefix(" code: retry loop"), Some("retry loop"));
        assert_eq!(code_prefix("code"), None);
        assert_eq!(code_prefix("the code: of law"), None);
    }
}
