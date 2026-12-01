//! Asking for results as the query changes: names first, then the model's, one search at a time.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::*;

use super::catalog::Catalog;
use super::{Chip, Launcher, Step, commands};
use crate::app::Core;
use crate::clipboard::ClipHit;
use crate::desktop::windows;
use crate::index::embed::{self, Unavailable};
use crate::index::store::{Hit, Quick, Scope};

/// How long a search may run before the name matches replace what's listed and
/// "Searching by meaning…" shows. A warm model answers well inside it, so neither flickers.
const GRACE: Duration = Duration::from_millis(100);

/// Wait this long after the last keystroke before waking the model for semantic queries.
const MODEL_DEBOUNCE: Duration = Duration::from_millis(180);

/// While the GPU is busy, a shown query is tried again this often (past the embedder's cooldown).
const RETRY: Duration = Duration::from_secs(12);

/// Name matches listed above the meaning matches.
const NAMES: usize = 3;

/// A search's answer: name matches, and everything else in its own order.
#[derive(Default)]
struct Found {
    names: Vec<Hit>,
    rest: Vec<Hit>,
    clips: Vec<ClipHit>,
}

/// The two bands as one list: up to `NAMES` name matches, then the rest without them. Also
/// says how many are names.
fn bands(found: Found) -> (Vec<Hit>, usize) {
    let Found {
        mut names,
        mut rest,
        ..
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
    Found {
        names,
        rest,
        ..Found::default()
    }
}

/// The name and word matches, names in use first among near-equals.
fn quick(core: &Core, query: &str) -> Quick {
    let mut quick = core.quick(query).unwrap_or_default();
    crate::history::load().favor_names(&mut quick.names);
    quick
}

/// Name matches alone (without FTS5), using an already-loaded search history.
fn quick_names_with(core: &Core, query: &str, history: &crate::history::Searches) -> Vec<Hit> {
    let mut names = core.quick_names(query).unwrap_or_default();
    history.favor_names(&mut names);
    names
}

/// Name matches alone (without FTS5), names in use first among near-equals.
fn quick_names(core: &Core, query: &str) -> Vec<Hit> {
    quick_names_with(core, query, &crate::history::load())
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

    /// Nothing else to show, so the error is the headline.
    fn plain(e: &anyhow::Error) -> Self {
        Self {
            headline: format!("{e:#}"),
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
type Failed = Box<(Trouble, Option<Found>)>;

type Search = Box<dyn FnOnce(&Core) -> Result<Found, Failed> + Send>;

pub(super) struct Job {
    generation: u64,
    query: String,
    search: Search,
}

/// Where the selection lands in new results: on the picked row if it is still listed.
pub(super) fn reselect<'a>(
    picked: Option<&Path>,
    mut rows: impl Iterator<Item = &'a Path>,
) -> Option<usize> {
    picked.and_then(|p| rows.position(|row| row == p))
}

impl Launcher {
    /// The field changed.
    pub(super) fn typed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_error = None;
        self.actions_menu = None;
        self.stepped = false;
        // Sound stops with the query it was found by.
        self.audition = None;
        let value = self.value(cx);
        let was_value_palette = matches!(
            self.palette.as_ref().map(|p| p.mode),
            Some(commands::PaletteMode::FilterValue { .. })
        );
        self.palette = commands::match_palette(
            &value,
            self.scope.as_ref(),
            &self.core.plugins.list(),
            &self.facets,
            was_value_palette,
            self.core.control.shown_effort(),
        );
        if let Some(pal) = &mut self.palette {
            commands::add_saved(pal, &crate::history::load().saved);
            self.clear(cx);
            self.selected = 0;
            return;
        }
        if let Some((only, rest)) = Scope::split(&value) {
            // What another scope found must not show as this one's.
            if self.scope != Some(Chip::Only(only)) {
                self.clear(cx);
            }
            (self.scope, self.back) = (Some(Chip::Only(only)), Vec::new());
            self.set_query(rest.to_string(), window, cx);
        } else if let Some((ps, rest)) = self.core.plugins.split_prefix(&value) {
            let chip = Chip::Plugin {
                id: ps.id,
                name: ps.name,
                prefix: ps.prefix,
            };
            if self.scope.as_ref() != Some(&chip) {
                self.clear(cx);
                if let Chip::Plugin { id, .. } = &chip {
                    self.load_plugin(id.clone(), cx);
                }
            }
            (self.scope, self.back) = (Some(chip), Vec::new());
            self.set_query(rest.to_string(), window, cx);
        }
        // Typing replaces a search by example with a search by words.
        if matches!(
            self.scope,
            Some(Chip::Similar(_) | Chip::SimilarImage { .. })
        ) {
            if self.value(cx).trim().is_empty() {
                return;
            }
            (self.scope, self.back) = (None, Vec::new());
            self.clear(cx);
        }
        self.search(cx);
    }

    fn list_plugins_sync(&mut self, query: &str) {
        let hits = match &self.scope {
            Some(Chip::Plugin { id, .. }) => self.core.plugins.query_builtins(Some(id), query),
            Some(Chip::Only(_) | Chip::Similar(_) | Chip::SimilarImage { .. }) => Vec::new(),
            None => self.core.plugins.query_builtins(None, query),
        };
        if hits != self.builtin_hits {
            self.builtin_hits = hits;
            self.sync_plugins();
        }
    }

    /// Searches for what the field and chip say now.
    pub(super) fn search(&mut self, cx: &mut Context<Self>) {
        if let Some(Chip::Similar(path)) = self.scope.clone() {
            return self.search_like(path, cx);
        }
        if let Some(Chip::SimilarImage { bytes, scope, .. }) = self.scope.clone() {
            return self.search_like_image(bytes, scope, cx);
        }
        let query = self.value(cx).trim().to_string();
        let plugin_scope = match &self.scope {
            Some(Chip::Plugin { id, .. }) => Some(id.clone()),
            _ => None,
        };
        // With nothing typed, only the programs, clipboard, recent, windows and plugin scopes have
        // something to list.
        if query.is_empty()
            && !self.programs()
            && !self.clipboard()
            && !self.recent()
            && !self.windows()
            && plugin_scope.is_none()
        {
            return self.clear(cx);
        }
        if self.windows() {
            return self.list_windows(query, cx);
        }
        self.list_plugins_sync(&query);
        if (self.scope.is_none() || plugin_scope.is_some()) && self.core.plugins.has_external() {
            self.plugin_gen += 1;
            let pgen = self.plugin_gen;
            let debounce = plugin_scope
                .as_deref()
                .is_some_and(|id| self.core.plugins.is_oneshot(id));
            let core = self.core.clone();
            let q = query.clone();
            let sid = plugin_scope.clone();
            cx.spawn(async move |this, cx| {
                if debounce {
                    cx.background_executor()
                        .timer(Duration::from_millis(150))
                        .await;
                }
                if this
                    .update(cx, |this, _| this.plugin_gen != pgen)
                    .unwrap_or(true)
                {
                    return;
                }
                let ext = cx
                    .background_executor()
                    .spawn(async move { core.plugins.query_external(sid.as_deref(), &q) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    super::schedule_reap(&this.core.plugins, cx.background_executor());
                    if this.plugin_gen == pgen {
                        this.external_hits = ext;
                        this.sync_plugins();
                        cx.notify();
                    }
                });
            })
            .detach();
        } else if !self.external_hits.is_empty() {
            self.external_hits.clear();
            self.sync_plugins();
        }
        if plugin_scope.is_some() {
            // No model answer is coming to finish a step back.
            self.wanted = None;
            return;
        }
        // Matched here and now: they are in memory.
        self.list_apps(cx);
        if self.programs() {
            // No model answer is coming to finish a step back.
            self.wanted = None;
            return;
        }
        if self.clipboard() {
            let full = format!("{} {query}", Scope::Clipboard.prefix());
            let (_, _, stripped) = crate::app::parse_query(&full);
            let empty_words = stripped.is_empty();
            let typed = (!empty_words).then(|| full.clone());
            let q = full;
            let search = Box::new(move |core: &Core| {
                let quick_clips = core.quick_clipboard(&q).unwrap_or_default();
                if empty_words {
                    return Ok(Found {
                        clips: quick_clips,
                        ..Found::default()
                    });
                }
                if core.model_missing {
                    return Err(Box::new((
                        Trouble::missing_model(),
                        Some(Found {
                            clips: quick_clips,
                            ..Found::default()
                        }),
                    )));
                }
                match core.search_clipboard(&q) {
                    Ok(clips) => Ok(Found {
                        clips,
                        ..Found::default()
                    }),
                    Err(e) => Err(Box::new((
                        Trouble::search(&e),
                        Some(Found {
                            clips: quick_clips,
                            ..Found::default()
                        }),
                    ))),
                }
            });
            self.run(cx, stripped, typed, !empty_words, search);
            return;
        }
        let full = match self.scope {
            Some(Chip::Only(only)) => format!("{} {query}", only.prefix()),
            _ => query.clone(),
        };
        let (_, filter, stripped) = crate::app::parse_query(&full);
        // Lists by time, with or without words, and never needs the model.
        if self.recent() {
            let search = Box::new(move |core: &Core| match core.search(&full) {
                Ok(rest) => Ok(Found {
                    rest,
                    ..Found::default()
                }),
                Err(e) => Err(Box::new((Trouble::plain(&e), Some(Found::default())))),
            });
            self.run(cx, stripped, None, false, search);
            return;
        }
        if stripped.is_empty() && filter.is_empty() {
            return self.clear(cx);
        }
        let q = full.clone();
        // Filters alone list newest first, which use must not reorder.
        let ranked = !stripped.is_empty();
        let search = Box::new(move |core: &Core| {
            if core.model_missing {
                return Err(Box::new((
                    Trouble::missing_model(),
                    Some(without_model(quick(core, &q))),
                )));
            }
            // Side by side: reading every file name mustn't delay the model's answer.
            let history = crate::history::load();
            let (names, found) = std::thread::scope(|s| {
                let found = s.spawn(|| core.search(&q));
                (quick_names_with(core, &q, &history), found.join())
            });
            match found.unwrap_or_else(|_| Err(anyhow::anyhow!("the search stopped"))) {
                Ok(mut rest) => {
                    // Here and not in `Core::search`, so `eval` never sees the user's history.
                    if ranked {
                        history.favor(&mut rest);
                    }
                    Ok(Found {
                        names,
                        rest,
                        ..Found::default()
                    })
                }
                Err(e) => Err(Box::new((
                    Trouble::search(&e),
                    Some(without_model(quick(core, &q))),
                ))),
            }
        });
        self.run(cx, stripped, Some(full), ranked, search);
    }

    /// Shows files like `path`, as a step that Backspace undoes if there was something to
    /// return to.
    pub(super) fn example(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.value(cx);
        if self.scope.is_some() || !query.trim().is_empty() {
            self.back.push(Step {
                scope: self.scope.take(),
                query,
                selected: self.path_at(self.selected).map(Path::to_path_buf),
            });
        }
        self.palette = None;
        self.set_query(String::new(), window, cx);
        self.open_error = None;
        self.scope = Some(Chip::Similar(path.clone()));
        self.clear(cx);
        self.search_like(path, cx);
    }

    /// Shows files visually similar to raw clipboard image bytes.
    pub(super) fn example_image(
        &mut self,
        id: u64,
        bytes: Vec<u8>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_scope = match &self.scope {
            Some(Chip::Only(s))
                if !matches!(*s, Scope::Programs | Scope::Clipboard | Scope::Recent) =>
            {
                *s
            }
            Some(Chip::SimilarImage { scope, .. }) => *scope,
            _ => Scope::Files,
        };
        let query = self.value(cx);
        if self.scope.is_some() || !query.trim().is_empty() {
            self.back.push(Step {
                scope: self.scope.take(),
                query,
                selected: self.path_at(self.selected).map(Path::to_path_buf),
            });
        }
        self.palette = None;
        self.set_query(String::new(), window, cx);
        self.open_error = None;
        let bytes = Arc::new(bytes);
        self.scope = Some(Chip::SimilarImage {
            id,
            bytes: bytes.clone(),
            scope: target_scope,
        });
        self.clear(cx);
        self.search_like_image(bytes, target_scope, cx);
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
                    rest,
                    ..Found::default()
                }),
                Err(e) => {
                    let mut trouble = Trouble::search(&e);
                    // Nothing else to show, so the error is the headline.
                    trouble.headline = format!("{e:#}");
                    trouble.detail.clear();
                    Err(Box::new((trouble, Some(Found::default()))))
                }
            }
        });
        self.run(cx, String::new(), None, false, search);
    }

    fn search_like_image(&mut self, bytes: Arc<Vec<u8>>, scope: Scope, cx: &mut Context<Self>) {
        self.picked = false;
        let search = Box::new(move |core: &Core| {
            let found = match core.model_missing {
                true => Err(anyhow::anyhow!(
                    "Finding similar files needs the model file."
                )),
                false => core.search_like_image(&bytes, scope),
            };
            match found {
                Ok(rest) => Ok(Found {
                    rest,
                    ..Found::default()
                }),
                Err(e) => {
                    let mut trouble = Trouble::search(&e);
                    trouble.headline = format!("{e:#}");
                    trouble.detail.clear();
                    Err(Box::new((trouble, Some(Found::default()))))
                }
            }
        });
        self.run(cx, String::new(), None, false, search);
    }

    pub(super) fn step_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette = None;
        match self.back.pop() {
            Some(step) => {
                self.scope = step.scope;
                self.set_query(step.query, window, cx);
                self.clear(cx);
                self.wanted = step.selected;
            }
            // Nothing to return to: the chip goes, the words stay.
            None => {
                if matches!(
                    self.scope.take(),
                    Some(Chip::Similar(_) | Chip::SimilarImage { .. })
                ) {
                    self.clear(cx);
                }
            }
        }
        self.search(cx);
        cx.notify();
    }

    /// Asks KWin for the open windows titled like `query`, off the UI thread, and lists them as
    /// plugin rows.
    fn list_windows(&mut self, query: String, cx: &mut Context<Self>) {
        // No model answer is coming to finish a step back.
        self.wanted = None;
        self.plugin_gen += 1;
        let pgen = self.plugin_gen;
        cx.spawn(async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async move { windows::find(&query) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.plugin_gen != pgen || !this.windows() {
                    return;
                }
                (this.builtin_hits, this.trouble) = match found {
                    Ok(mut rows) => {
                        let catalog = cx.try_global::<Catalog>();
                        for row in &mut rows {
                            if catalog.and_then(|c| c.icon_image(&row.item.icon)).is_none() {
                                row.item.icon = "app-window".into();
                            }
                        }
                        (rows, None)
                    }
                    Err(e) => {
                        let trouble = Trouble {
                            headline: "Window switching needs KWin".into(),
                            detail: format!("{e}"),
                            waiting: false,
                        };
                        (Vec::new(), Some(trouble))
                    }
                };
                this.sync_plugins();
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.plugin_gen += 1;
        (self.answered, self.listed) = (self.generation, self.generation);
        self.next = None;
        self.actions_menu = None;
        self.active_match = 0;
        self.builtin_hits.clear();
        self.external_hits.clear();
        self.plugin_hits.clear();
        self.fallback_hits.clear();
        self.apps.clear();
        self.good_app = false;
        self.clip_hits.clear();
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
        debounce: bool,
        search: Search,
    ) {
        let debounce = debounce && !self.core.embedder.is_loaded();
        self.generation += 1;
        let generation = self.generation;
        self.next = Some(Job {
            generation,
            query: query.clone(),
            search,
        });
        let core = self.core.clone();
        let is_clipboard = self.clipboard();
        cx.spawn(async move |this, cx| {
            // With nothing to replace, or a model known to be slow, match names at once. Else
            // give the model `GRACE` first: when warm it answers, and this costs nothing.
            let Ok(at_once) = this.update(cx, |this, _| {
                (this.hits.is_empty() && this.clip_hits.is_empty()) || this.slow
            }) else {
                return;
            };
            if !at_once {
                cx.background_executor().timer(GRACE).await;
            }
            if this
                .update(cx, |this, _| {
                    this.answered >= generation || this.generation != generation
                })
                .unwrap_or(true)
            {
                return;
            }
            let preview_found = match typed {
                Some(typed) => {
                    cx.background_executor()
                        .spawn(async move {
                            if is_clipboard {
                                Found {
                                    clips: core.quick_clipboard(&typed).unwrap_or_default(),
                                    ..Found::default()
                                }
                            } else {
                                Found {
                                    names: quick_names(&core, &typed),
                                    ..Found::default()
                                }
                            }
                        })
                        .await
                }
                None => Found::default(),
            };
            let _ = this.update(cx, |this, cx| {
                // Only if newer than what's listed and the model hasn't got there first.
                let new = generation > this.listed && generation > this.answered;
                if new
                    && !(preview_found.names.is_empty()
                        && preview_found.clips.is_empty()
                        && this.hits.is_empty()
                        && this.clip_hits.is_empty())
                {
                    this.apply(generation, preview_found, query);
                    this.by_words = false;
                    cx.notify();
                }
            });
            let extra = match (at_once, debounce) {
                (true, true) => Some(MODEL_DEBOUNCE + GRACE),
                (true, false) => Some(GRACE),
                (false, true) => Some(MODEL_DEBOUNCE),
                (false, false) => None,
            };
            if let Some(wait) = extra {
                cx.background_executor().timer(wait).await;
            }
            let _ = this.update(cx, |this, cx| {
                if generation > this.answered {
                    this.slow = true;
                    cx.notify();
                }
            });
        })
        .detach();
        if debounce {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(MODEL_DEBOUNCE).await;
                let _ = this.update(cx, |this, cx| {
                    if this.generation == generation {
                        this.pump(cx);
                    }
                });
            })
            .detach();
        } else {
            self.pump(cx);
        }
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
                        Err(failed) => {
                            let (trouble, instead) = *failed;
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
        let clips = std::mem::take(&mut found.clips);
        let (hits, names) = bands(found);
        self.relist(|this| {
            this.clip_hits = clips;
            this.hits = hits;
            this.names = names;
        });
        self.query = query;
        self.listed = generation;
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: the gpui glob would shadow `#[test]`.
    use super::{Found, Quick, bands, reselect, without_model};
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
            matches: Vec::new(),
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
        let at =
            |p: Option<&str>| reselect(p.map(Path::new), hits.iter().map(|h| h.path.as_path()));
        assert_eq!(at(Some("/b")), Some(1));
        assert_eq!(at(Some("/gone")), None);
        assert_eq!(at(None), None);
    }

    #[test]
    fn names_lead_and_are_not_repeated() {
        let (all, names) = bands(Found {
            names: hits(&["/n1", "/n2"]),
            rest: hits(&["/m1", "/n2", "/m2"]),
            clips: Vec::new(),
        });
        assert_eq!((paths(&all), names), (vec!["/n1", "/n2", "/m1", "/m2"], 2));
        // At most three names; a fourth stays wherever meaning ranked it.
        let (all, names) = bands(Found {
            names: hits(&["/1", "/2", "/3", "/4"]),
            rest: hits(&["/m", "/4"]),
            clips: Vec::new(),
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
}
