//! Brings the index in line with the folders, then keeps it there with inotify, as far as the
//! battery policy (`power::Mode`) allows.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use notify::{EventKindMask, RecursiveMode, Watcher as _};
use rusqlite::Connection;

use crate::config::power::{self, Limits, Mode, Power};
use crate::config::schedule::{self, Block};
use crate::config::{self, Effort};
use crate::index::embed::{self, Embedder, Part, Unavailable};
use crate::index::extract::{self, Piece};
use crate::index::store::{Stamp, Store};

/// A file event, or `None` when the mode changed.
type Msg = Option<notify::Result<notify::Event>>;

/// Changed paths remembered while paused; past this, the walk on resume is cheaper.
const MAX_DIRTY: usize = 10_000;

/// Passes smaller than this (a few saved files) show no progress ring or ETA.
const SMALL_PASS: usize = 10;
/// How far back the rate behind the ETA mostly looks. Long, because a video can take a hundred
/// times as long as a note.
const RATE_WINDOW: Duration = Duration::from_secs(5 * 60);
/// A pass must have run this long, and handled `SMALL_PASS` files, before it gets an ETA.
const RATE_WARMUP: Duration = Duration::from_secs(30);
/// How much history the rate keeps when the effort changes, so new timings soon outweigh it.
const RATE_RESEED: Duration = Duration::from_secs(30);

/// Indexer status and controls, shared by the indexer, the power watcher, the launcher and the tray.
pub struct Control {
    done: AtomicUsize,
    total: AtomicUsize,
    rate: Mutex<Rate>,
    /// Backing off because the model can't be used.
    waiting: AtomicBool,
    /// The folders or exclusions changed: the indexer starts over.
    reload: AtomicBool,
    /// Nothing was indexed when the app started, and the first walk hasn't finished.
    // shortcut: a restart midway shows the ordinary status instead; store the fact if it matters.
    first_run: AtomicBool,
    state: Mutex<State>,
    tx: mpsc::Sender<Msg>,
    rx: Mutex<mpsc::Receiver<Msg>>,
}

struct State {
    power: Power,
    user_paused: bool,
    mode: Mode,
    /// The effort outside the schedule.
    effort: Effort,
    limits: Limits,
    schedule: Vec<Block>,
    /// The block in force, as of the last look at the clock.
    block: Option<Scheduled>,
    over: Option<Override>,
    // shortcut: in memory only, so a restart forgets it; store it if that bites.
    snooze: Option<SystemTime>,
}

/// The schedule block in force.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scheduled {
    pub index: usize,
    pub until: SystemTime,
    /// The block's own level; `None` is off.
    pub effort: Option<Effort>,
    /// The user picked otherwise, until it ends.
    pub overridden: bool,
}

/// What the user picked during a block.
#[derive(Clone, Copy)]
struct Override {
    index: usize,
    until: SystemTime,
    /// `None` is the effort outside the schedule.
    effort: Option<Effort>,
}

impl State {
    /// Finds the block in force at `now` and drops an override or snooze that has run out.
    fn settle(&mut self, now: SystemTime) {
        self.snooze = self.snooze.filter(|until| now < *until);
        let found = schedule::current(&self.schedule, schedule::minute_of_day(now));
        self.over = self
            .over
            .filter(|o| now < o.until && found.is_some_and(|(i, _)| i == o.index));
        self.block = found.map(|(index, end)| Scheduled {
            index,
            until: schedule::next_at(now, end),
            effort: self.schedule[index].effort,
            overridden: self.over.is_some(),
        });
    }

    /// The effort to work at now.
    fn effective(&self) -> Effort {
        match self.over {
            Some(o) => o.effort,
            None => self.block.and_then(|b| b.effort),
        }
        .unwrap_or(self.effort)
    }

    /// The schedule says no indexing.
    fn off(&self) -> bool {
        self.over.is_none() && self.block.is_some_and(|b| b.effort.is_none())
    }

    /// Overrides the block in force, if any, until it ends.
    fn override_block(&mut self, effort: Option<Effort>) -> bool {
        self.over = self.block.map(|b| Override {
            index: b.index,
            until: b.until,
            effort,
        });
        self.over.is_some()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Status {
    pub mode: Mode,
    pub power: Power,
    /// Files handled out of `total` in the current pass.
    pub done: usize,
    pub total: usize,
    /// Time left in the pass; `None` until there's enough to judge by.
    pub eta: Option<Duration>,
    /// Waiting to try the GPU again.
    pub waiting: bool,
    pub scheduled: Option<Scheduled>,
    /// When the snooze ends.
    pub snoozed: Option<SystemTime>,
}

impl Status {
    /// Percent (0 to 99) through a pass worth showing progress for: running, and more than a few
    /// files.
    pub fn progress(&self) -> Option<u8> {
        let running = !self.waiting && self.mode.runs();
        (running && self.total >= SMALL_PASS && self.done < self.total)
            .then(|| (self.done * 100 / self.total) as u8)
    }
}

/// Files per second in the current pass, exponentially weighted by time, so batches that finish
/// together and one slow file both average out.
struct Rate {
    last: Instant,
    ran: Duration,
    files: f64,
    secs: f64,
}

impl Rate {
    fn new(now: Instant) -> Self {
        Self {
            last: now,
            ran: Duration::ZERO,
            files: 0.,
            secs: 0.,
        }
    }

    /// One more file is done.
    fn step(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last);
        let keep = (-dt.as_secs_f64() / RATE_WINDOW.as_secs_f64()).exp();
        self.files = self.files * keep + 1.;
        self.secs = self.secs * keep + dt.as_secs_f64();
        self.ran += dt;
        self.last = now;
    }

    /// Files now take `slower` times as long: shift the estimate at once and trust it less.
    /// shortcut: assumes the model is the whole cost, so extraction-heavy folders overshoot until
    /// new timings take over.
    fn repace(&mut self, slower: f64) {
        let keep = (RATE_RESEED.as_secs_f64() / self.secs).min(1.);
        self.files *= keep;
        self.secs *= keep * slower;
    }

    fn left(&self, done: usize, total: usize) -> Option<Duration> {
        (done >= SMALL_PASS && done < total && self.ran >= RATE_WARMUP)
            .then(|| Duration::from_secs_f64((total - done) as f64 * self.secs / self.files))
    }
}

impl Default for Control {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            done: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
            rate: Mutex::new(Rate::new(Instant::now())),
            waiting: AtomicBool::new(false),
            reload: AtomicBool::new(false),
            first_run: AtomicBool::new(false),
            state: Mutex::new(State {
                power: Power::default(),
                user_paused: false,
                mode: Mode::Full,
                // Flat out until the config's is set: `eval` and the tests never rest.
                effort: Effort::High,
                limits: Limits::default(),
                schedule: Vec::new(),
                block: None,
                over: None,
                snooze: None,
            }),
            tx,
            rx: Mutex::new(rx),
        }
    }
}

impl Control {
    pub fn status(&self) -> Status {
        let s = self.state.lock().unwrap();
        let done = self.done.load(Ordering::Relaxed);
        let total = self.total.load(Ordering::Relaxed);
        Status {
            mode: s.mode,
            power: s.power,
            done,
            total,
            eta: self.rate.lock().unwrap().left(done, total),
            waiting: self.waiting.load(Ordering::Relaxed),
            scheduled: s.block,
            snoozed: s.snooze,
        }
    }

    /// Pauses, or resumes, which also ends a snooze. During a scheduled off block, resuming
    /// overrides it until it ends.
    pub fn set_user_paused(&self, paused: bool) {
        self.update(|s| {
            s.user_paused = paused;
            s.snooze = None;
            if !paused && s.off() {
                s.override_block(None);
            }
        });
    }

    pub fn set_power(&self, power: Power) -> Mode {
        self.update(|s| s.power = power)
    }

    pub fn set_limits(&self, limits: Limits) {
        self.update(|s| s.limits = limits);
    }

    /// Pauses for `long`, in place of any pause, rounded up to a whole minute: the clock is
    /// looked at on those.
    pub fn snooze(&self, long: Duration) {
        let now = SystemTime::now();
        self.update_at(now, |s| {
            s.user_paused = false;
            s.snooze = Some(schedule::whole_minute(now + long));
        });
    }

    pub fn first_run(&self) -> bool {
        self.first_run.load(Ordering::Relaxed)
    }

    pub fn set_first_run(&self, first_run: bool) {
        self.first_run.store(first_run, Ordering::Relaxed);
    }

    /// Makes the indexer read the folders and exclusions again.
    pub fn reload(&self) {
        self.reload.store(true, Ordering::Relaxed);
        let _ = self.tx.send(None);
    }

    fn reloading(&self) -> bool {
        self.reload.load(Ordering::Relaxed)
    }

    /// The effort to work at now: the schedule's, or the one outside it.
    pub fn effort(&self) -> Effort {
        self.state.lock().unwrap().effective()
    }

    /// The effort to show as chosen; none while the schedule says off.
    pub fn shown_effort(&self) -> Option<Effort> {
        let s = self.state.lock().unwrap();
        (!s.off()).then(|| s.effective())
    }

    /// The effort outside the schedule.
    pub fn normal_effort(&self) -> Effort {
        self.state.lock().unwrap().effort
    }

    /// The block that comes into force next: the minute of the day it does, and its effort.
    pub fn next_block(&self) -> Option<(u16, Option<Effort>)> {
        let s = self.state.lock().unwrap();
        let now = schedule::minute_of_day(SystemTime::now());
        schedule::next_start(&s.schedule, now).map(|(i, at)| (at, s.schedule[i].effort))
    }

    /// Takes back what was picked during the block in force.
    pub fn use_schedule(&self) {
        self.update(|s| s.over = None);
    }

    /// The effort outside the schedule, as configured.
    pub fn set_effort(&self, effort: Effort) {
        self.update(|s| s.effort = effort);
    }

    /// An effort picked in the tray. During a block it only lasts until the block ends; otherwise
    /// true: it is the configured one now, for the caller to save.
    pub fn pick_effort(&self, effort: Effort) -> bool {
        let mut keep = false;
        self.update(|s| {
            keep = !s.override_block(Some(effort));
            if keep {
                s.effort = effort;
            }
        });
        keep
    }

    pub fn set_schedule(&self, schedule: Vec<Block>) {
        self.update(|s| {
            if s.schedule != schedule {
                s.over = None;
                s.schedule = schedule;
            }
        });
    }

    /// Looks at the clock again.
    fn tick(&self) {
        self.update(|_| {});
    }

    /// Rests after a background model call that took `busy`, as the effort asks. A pause, another
    /// mode or another effort cuts it short.
    fn rest(&self, busy: Duration) {
        let now = || (self.mode(), self.effort());
        let was = now();
        let until = Instant::now() + was.1.rest(busy);
        while now() == was {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(250)));
        }
    }

    /// Starts counting a pass of `total` files. The rate starts over, so time spent paused,
    /// waiting or idle never counts.
    fn begin(&self, total: usize) {
        *self.rate.lock().unwrap() = Rate::new(Instant::now());
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }

    fn step(&self) {
        self.rate.lock().unwrap().step(Instant::now());
        self.done.fetch_add(1, Ordering::Relaxed);
    }

    /// Ends the pass, finished or cut short: nothing more is expected of it.
    fn end(&self) {
        let done = self.done.load(Ordering::Relaxed);
        self.total.store(done, Ordering::Relaxed);
    }

    fn mode(&self) -> Mode {
        self.state.lock().unwrap().mode
    }

    fn update(&self, f: impl FnOnce(&mut State)) -> Mode {
        self.update_at(SystemTime::now(), f)
    }

    fn update_at(&self, now: SystemTime, f: impl FnOnce(&mut State)) -> Mode {
        let mut s = self.state.lock().unwrap();
        let was = s.effective();
        s.settle(now);
        f(&mut s);
        s.settle(now);
        let effort = s.effective();
        if effort != was {
            let slower = f64::from(effort.slowdown()) / f64::from(was.slowdown());
            self.rate.lock().unwrap().repace(slower);
        }
        // Pause and snooze come first, then the battery; the schedule only ever holds back.
        let mode = match power::next(s.mode, s.power, s.user_paused, s.limits) {
            Mode::UserPaused => Mode::UserPaused,
            _ if s.snooze.is_some() => Mode::Snoozed,
            m if m.runs() && s.off() => Mode::ScheduledOff,
            m => m,
        };
        if mode != s.mode {
            eprintln!("where-gemma: indexing {:?} -> {mode:?}", s.mode);
            s.mode = mode;
            let _ = self.tx.send(None);
        }
        mode
    }
}

/// Initial scan, then watch forever (unless `watch` is false).
pub fn run(
    store: &Store,
    embedder: &Embedder,
    roots: &[PathBuf],
    ctl: &Arc<Control>,
    watch: bool,
) -> Result<()> {
    let pace = ctl.clone();
    let embedder = embedder.background(move |busy| pace.rest(busy));
    let mut ix = Indexer {
        store,
        conn: store.conn()?,
        embedder: &embedder,
        ctl,
        pending: Vec::new(),
    };
    if !watch {
        ix.reconcile(roots)?;
        return Ok(());
    }

    let rx = ctl.rx.lock().unwrap();
    let tx = ctl.tx.clone();
    // CORE leaves out access events: a file merely opened under a root doesn't wake us.
    let mut watcher = notify::RecommendedWatcher::new(
        move |ev| {
            let _ = tx.send(Some(ev));
        },
        notify::Config::default().with_event_kinds(EventKindMask::CORE),
    )?;
    // Left from watching other folders; the walk below finds anything they meant.
    while rx.try_recv().is_ok() {}
    // Watch before scanning so changes made during the scan aren't missed.
    for root in roots {
        if let Err(e) = watcher.watch(root, RecursiveMode::Recursive) {
            eprintln!("where-gemma: can't watch {}: {e}", root.display());
        }
    }

    // Deferred work needs no queue: the walk compares stamps, so it finds whatever was skipped.
    let mut rescan = true;
    let mut dirty = HashSet::new();
    // While the model can't be used: when to try again, and the wait that led there.
    let (mut retry, mut delay) = (None::<Instant>, Duration::ZERO);
    while !ctl.reloading() {
        if retry.is_none_or(|at| Instant::now() >= at) {
            ctl.waiting.store(false, Ordering::Relaxed);
            match ix.pass(roots, &mut rescan, &mut dirty) {
                Ok(()) => (retry, delay) = (None, Duration::ZERO),
                Err(e) if e.is::<Unavailable>() => {
                    delay = backoff(delay);
                    eprintln!(
                        "where-gemma: {e:#}; retrying in {} min",
                        delay.as_secs() / 60
                    );
                    retry = Some(Instant::now() + delay);
                    ctl.waiting.store(true, Ordering::Relaxed);
                }
                Err(e) => return Err(e),
            }
            ix.embedder.release();
        }
        // Paused or waiting for long: the walk is cheaper than the list.
        if dirty.len() > MAX_DIRTY {
            dirty.clear();
            rescan = true;
        }

        let first = match retry {
            Some(at) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let first = match first {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        // Debounce: gather a burst, then handle each path once. Light waits longer so a run of
        // saves costs one GPU wake.
        let quiet = if ctl.mode() == Mode::Light {
            30_000
        } else {
            1500
        };
        let mut add = |m: Msg| match m {
            Some(Ok(ev)) => {
                rescan |= ev.need_rescan();
                dirty.extend(ev.paths);
            }
            Some(Err(e)) => {
                eprintln!("where-gemma: watch: {e}");
                rescan = true;
            }
            None => {}
        };
        add(first);
        while !ctl.reloading()
            && let Ok(m) = rx.recv_timeout(Duration::from_millis(quiet))
        {
            add(m);
        }
    }
    Ok(())
}

/// 1 min after the first failure, doubling to 30 min.
/// shortcut: a file that alone exhausts GPU memory holds back those after it; skip it after a
/// few tries if one shows up.
fn backoff(last: Duration) -> Duration {
    (last * 2).clamp(Duration::from_secs(60), Duration::from_secs(30 * 60))
}

/// A text-only file waiting for the next shared embed call.
struct Doc {
    path: PathBuf,
    stamp: Stamp,
    pieces: Vec<Piece>,
    texts: Vec<String>,
}

struct Indexer<'a> {
    store: &'a Store,
    conn: Connection,
    embedder: &'a Embedder,
    ctl: &'a Control,
    pending: Vec<Doc>,
}

impl Indexer<'_> {
    /// One round of work, as far as the mode allows. On error nothing is lost: `rescan` stays
    /// set and `dirty` keeps its paths.
    fn pass(
        &mut self,
        roots: &[PathBuf],
        rescan: &mut bool,
        dirty: &mut HashSet<PathBuf>,
    ) -> Result<()> {
        let mode = self.ctl.mode();
        if mode == Mode::Full && *rescan {
            *rescan = !self.reconcile(roots)?;
        }
        if mode.runs() {
            let todo = dirty.clone();
            match self.apply(dirty) {
                Ok(deferred) => *rescan |= deferred,
                Err(e) => {
                    dirty.extend(todo);
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Walks the roots and indexes what changed since it was stored. False if the mode left
    /// Full before the end.
    fn reconcile(&mut self, roots: &[PathBuf]) -> Result<bool> {
        let known = self.store.known(&self.conn)?;
        let mut seen = HashSet::new();
        let mut todo = Vec::new();
        for root in roots {
            walk(root, None, &mut |p| {
                seen.insert(p.to_path_buf());
                if known.get(p) != stat(p).as_ref() {
                    todo.push(p.to_path_buf());
                }
            });
        }
        for gone in known.keys().filter(|p| !seen.contains(*p)) {
            self.store.remove(&self.conn, gone)?;
        }
        self.ctl.begin(todo.len());
        for path in &todo {
            if self.ctl.mode() != Mode::Full || self.ctl.reloading() {
                self.flush()?;
                self.ctl.end();
                return Ok(false);
            }
            self.index(path)?;
        }
        self.flush()?;
        self.ctl.set_first_run(false);
        Ok(true)
    }

    /// Handles changed paths as the mode allows; paths left over when it pauses stay in `dirty`.
    /// True if Light skipped heavy files, which the next walk picks up.
    fn apply(&mut self, dirty: &mut HashSet<PathBuf>) -> Result<bool> {
        let mut changed = Vec::new();
        let mut by_dir: HashMap<PathBuf, HashSet<PathBuf>> = HashMap::new();
        for path in dirty.drain() {
            if path
                .ancestors()
                .filter_map(|a| a.file_name()?.to_str())
                .any(extract::skip_dir)
                || config::get().excluded(&path, path.is_dir())
            {
                continue;
            }
            if path.is_dir() {
                walk(&path, None, &mut |p| changed.push(p.to_path_buf()));
            } else if !path.exists() {
                self.store.remove(&self.conn, &path)?;
            } else if let Some(dir) = path.parent() {
                by_dir.entry(dir.to_path_buf()).or_default().insert(path);
            }
        }
        // One level of each parent, so .gitignore and the skip rules apply as in the full walk.
        // shortcut: `ignore` doesn't match a parent's `dir/` pattern against paths inside that
        // dir, so a file under a gitignored dir (not a skip_dir name) is indexed on change and
        // dropped by the next walk; check ancestors if generated trees show up.
        for (dir, files) in by_dir {
            walk(&dir, Some(1), &mut |p| {
                if files.contains(p) {
                    changed.push(p.to_path_buf());
                }
            });
        }

        // Count the whole pass up front, so progress and ETA are of this pass alone.
        changed.sort();
        changed.dedup();
        changed.retain(|p| self.changed(p));
        self.ctl.begin(changed.len());

        let mut deferred = false;
        let mut rest = changed.into_iter();
        while let Some(path) = rest.next() {
            if self.ctl.reloading() {
                break;
            }
            match self.ctl.mode() {
                Mode::Full => {}
                Mode::Light if extract::heavy(&path) => {
                    deferred = true;
                    self.ctl.total.fetch_sub(1, Ordering::Relaxed);
                    continue;
                }
                Mode::Light => {}
                // Paused, whatever the reason.
                _ => {
                    dirty.insert(path);
                    dirty.extend(rest);
                    break;
                }
            }
            self.index(&path)?;
        }
        self.flush()?;
        self.ctl.end();
        Ok(deferred)
    }

    fn changed(&self, path: &Path) -> bool {
        let stored = self
            .conn
            .query_row(
                "SELECT mtime, size, mods FROM files WHERE path = ?1",
                [path.to_string_lossy()],
                |r| {
                    Ok(Stamp {
                        mtime: r.get(0)?,
                        size: r.get(1)?,
                        mods: r.get(2)?,
                    })
                },
            )
            .ok();
        stored != stat(path)
    }

    /// Text-only files join the pending batch; media is embedded now. Errors are per file;
    /// only `Unavailable` is returned.
    fn index(&mut self, path: &Path) -> Result<()> {
        let res = (|| -> Result<Option<Doc>> {
            let Some(stamp) = stat(path) else {
                return Ok(None);
            };
            let mut pieces = extract::pieces(path)?;
            let title = path.file_name().unwrap_or_default().to_string_lossy();
            if pieces.iter().all(|p| p.media.is_none()) {
                let texts = pieces
                    .iter()
                    .map(|p| embed::document_prompt(&title, &p.text))
                    .collect();
                return Ok(Some(Doc {
                    path: path.to_path_buf(),
                    stamp,
                    pieces,
                    texts,
                }));
            }
            let inputs = pieces
                .iter_mut()
                .map(|p| match p.media.take() {
                    Some(part) => vec![part],
                    None => vec![Part::Text(embed::document_prompt(&title, &p.text))],
                })
                .collect();
            let vecs = self.embedder.embed_parts(inputs)?;
            let code = extract::in_code_index(path);
            self.store
                .put(&mut self.conn, path, stamp, code, &pieces, &vecs)?;
            Ok(None)
        })();
        match res {
            Ok(Some(doc)) => {
                self.pending.push(doc);
                let inputs: usize = self.pending.iter().map(|d| d.texts.len()).sum();
                if inputs >= self.ctl.effort().batch() {
                    self.flush()?;
                }
            }
            res => self.finish(path, res.map(drop))?,
        }
        Ok(())
    }

    /// Embeds the pending files in one call, so the GPU wakes once per batch, not per file.
    fn flush(&mut self) -> Result<()> {
        let docs = std::mem::take(&mut self.pending);
        let texts: Vec<&[String]> = docs.iter().map(|d| d.texts.as_slice()).collect();
        let size = self.ctl.effort().batch();
        let vecs = embed_batch(&texts, |t| {
            // A big file goes in parts too, so no model call outlasts a batch.
            let mut out = Vec::with_capacity(t.len());
            for part in t.chunks(size) {
                out.extend(self.embedder.embed(part.to_vec())?);
            }
            Ok(out)
        });
        for (doc, vecs) in docs.iter().zip(vecs) {
            let code = extract::in_code_index(&doc.path);
            let res = vecs.and_then(|v| {
                self.store
                    .put(&mut self.conn, &doc.path, doc.stamp, code, &doc.pieces, &v)
            });
            self.finish(&doc.path, res)?;
        }
        Ok(())
    }

    /// Counts the file as handled, unless the model was `Unavailable`: then it is neither
    /// skipped nor done, and the error goes up.
    fn finish(&mut self, path: &Path, res: Result<()>) -> Result<()> {
        if let Err(e) = res {
            if e.is::<Unavailable>() {
                self.pending.clear();
                self.ctl.end();
                return Err(e);
            }
            eprintln!("where-gemma: skip {}: {e:#}", path.display());
        }
        self.ctl.step();
        Ok(())
    }
}

/// One embed call for every doc's texts. If it fails, retries doc by doc, so a bad file only
/// skips itself. Stops at the first `Unavailable`, so the result can be shorter than `docs`.
fn embed_batch(
    docs: &[&[String]],
    embed: impl Fn(Vec<String>) -> Result<Vec<Vec<f32>>>,
) -> Vec<Result<Vec<Vec<f32>>>> {
    if docs.len() > 1 {
        let all = docs.concat();
        let n = all.len();
        match embed(all) {
            Ok(mut vecs) if vecs.len() == n => {
                return docs
                    .iter()
                    .map(|d| Ok(vecs.drain(..d.len()).collect()))
                    .collect();
            }
            Err(e) if e.is::<Unavailable>() => return vec![Err(e)],
            _ => {}
        }
    }
    let mut out = Vec::with_capacity(docs.len());
    for d in docs {
        let res = embed(d.to_vec());
        let stop = res.as_ref().is_err_and(|e| e.is::<Unavailable>());
        out.push(res);
        if stop {
            break;
        }
    }
    out
}

/// Drops what the settings no longer cover. At once, whatever the battery: something just
/// excluded should stop showing up. `folders` is every one listed, so a folder that is only
/// missing (an unplugged drive) keeps its files.
fn prune(store: &Store, folders: &[PathBuf], excluded: impl Fn(&Path) -> bool) -> Result<()> {
    let conn = store.conn()?;
    for path in store.known(&conn)?.into_keys() {
        if !folders.iter().any(|f| path.starts_with(f)) || excluded(&path) {
            store.remove(&conn, &path)?;
        }
    }
    Ok(())
}

fn stat(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    let mtime = m
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    Some(Stamp {
        mtime,
        size: m.len() as i64,
        mods: extract::wanted_mask(path),
    })
}

/// Indexable files under `dir`, `depth` levels deep, honoring .gitignore, our skip rules and the
/// config's `exclude`.
/// Symlinks aren't followed.
fn walk(dir: &Path, depth: Option<usize>, f: &mut dyn FnMut(&Path)) {
    let walker = ignore::WalkBuilder::new(dir)
        .max_depth(depth)
        .filter_entry(|e| {
            let is_dir = e.file_type().is_some_and(|t| t.is_dir());
            !(is_dir && extract::skip_dir(&e.file_name().to_string_lossy()))
                && !config::get().excluded(e.path(), is_dir)
        })
        .build();
    for entry in walker.flatten() {
        if entry.file_type().is_some_and(|t| t.is_file()) && extract::indexable(entry.path()) {
            f(entry.path());
        }
    }
}

/// Rechecks the wall clock each minute, so snoozes and schedule blocks start and end on time, and
/// soon after a suspend, which the sleep doesn't count.
pub fn keep_time(ctl: Arc<Control>) {
    std::thread::Builder::new()
        .name("clock".into())
        .spawn(move || {
            loop {
                let secs = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                std::thread::sleep(Duration::from_secs(60 - secs % 60));
                ctl.tick();
            }
        })
        .expect("spawn clock");
}

pub fn start(store: Arc<Store>, embedder: Embedder, ctl: Arc<Control>) {
    std::thread::Builder::new()
        .name("indexer".into())
        .spawn(move || {
            // Per thread on Linux: yield the CPU to everything else. Extractor subprocesses and
            // notify's thread inherit it.
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS, 0, 19);
                let idle = libc::sched_param { sched_priority: 0 };
                libc::sched_setscheduler(0, libc::SCHED_IDLE, &idle);
            }
            let res = (|| -> Result<()> {
                loop {
                    run(&store, &embedder, &config::get().roots(), &ctl, true)?;
                    if !ctl.reload.swap(false, Ordering::Relaxed) {
                        return Ok(());
                    }
                    let config = config::get();
                    prune(&store, &config.listed(), |p| config.excluded(p, false))?;
                }
            })();
            if let Err(e) = res {
                eprintln!("where-gemma: indexer stopped: {e:#}");
            }
        })
        .expect("spawn indexer");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn batch_embeds_once_and_isolates_failures() {
        let calls = Cell::new(0);
        let fake = |t: Vec<String>| {
            calls.set(calls.get() + 1);
            anyhow::ensure!(!t.iter().any(|s| s == "bad"), "bad input");
            Ok(t.iter().map(|s| vec![s.len() as f32]).collect())
        };
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let (a, b, c) = (s(&["a", "bb"]), s(&[]), s(&["ccc"]));

        let out = embed_batch(&[&a, &b, &c], fake);
        assert_eq!(calls.get(), 1);
        let got: Vec<_> = out.into_iter().map(Result::unwrap).collect();
        assert_eq!(got, [vec![vec![1.], vec![2.]], vec![], vec![vec![3.]]]);

        // One bad file: the batch call fails, then each file goes alone; only the bad one fails.
        calls.set(0);
        let bad = s(&["bad"]);
        let out = embed_batch(&[&a, &bad, &c], fake);
        assert_eq!(calls.get(), 4);
        assert!(out[0].is_ok() && out[1].is_err() && out[2].is_ok());
    }

    #[test]
    fn unavailable_is_not_retried_per_doc() {
        let calls = Cell::new(0);
        let down = |_: Vec<String>| {
            calls.set(calls.get() + 1);
            Err(Unavailable("no memory".into()).into())
        };
        let a = vec!["a".to_string()];
        let out = embed_batch(&[&a, &a, &a], down);
        assert_eq!((calls.get(), out.len()), (1, 1));

        let waits: Vec<u64> =
            std::iter::successors(Some(backoff(Duration::ZERO)), |d| Some(backoff(*d)))
                .map(|d| d.as_secs() / 60)
                .take(7)
                .collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30]);
    }

    #[test]
    fn eta_waits_for_data_smooths_and_starts_over() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut r = Rate::new(start);
        // A batch of 20 lands at once, 10 s in: too soon to say.
        (0..20).for_each(|_| r.step(at(10)));
        assert_eq!(r.left(20, 1000), None);
        // A batch every 10 s: 2 files/s.
        for t in 2..=6 {
            (0..20).for_each(|_| r.step(at(t * 10)));
        }
        let left = |r: &Rate| r.left(120, 1120).unwrap().as_secs();
        assert!((480..=500).contains(&left(&r)), "{}", left(&r));
        // One 30 s file slows the estimate without taking it over (naively: 8 h).
        r.step(at(90));
        assert!((600..900).contains(&left(&r)), "{}", left(&r));
        assert_eq!(r.left(1000, 1000), None);
        // Lower effort shows in the estimate at once.
        let before = left(&r);
        r.repace(2.);
        assert!(left(&r).abs_diff(2 * before) <= 1);

        // A new pass forgets the old one, and a pass cut short reads as finished.
        let ctl = Control::default();
        *ctl.rate.lock().unwrap() = r;
        ctl.begin(100);
        (0..SMALL_PASS).for_each(|_| ctl.step());
        let s = ctl.status();
        assert_eq!((s.progress(), s.eta), (Some(10), None));
        ctl.end();
        assert_eq!(ctl.status().progress(), None);
        ctl.begin(2);
        assert_eq!(ctl.status().progress(), None, "too small to show");
    }

    #[test]
    fn only_the_indexer_rests_and_a_new_effort_ends_it() {
        let rests = Arc::new(AtomicUsize::new(0));
        let n = rests.clone();
        let search = Embedder::fake(|inputs| Ok(vec![Vec::new(); inputs.len()]));
        let indexer = search.background(move |_| {
            n.fetch_add(1, Ordering::Relaxed);
        });
        search.embed(vec!["q".into()]).unwrap();
        indexer.embed(vec!["d".into()]).unwrap();
        assert_eq!(rests.load(Ordering::Relaxed), 1);

        let ctl = Arc::new(Control::default());
        ctl.set_effort(Effort::Low);
        let other = ctl.clone();
        let start = Instant::now();
        let resting = std::thread::spawn(move || other.rest(Duration::from_secs(20)));
        std::thread::sleep(Duration::from_millis(100));
        ctl.set_effort(Effort::High);
        resting.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn pruning_drops_only_what_the_settings_left_out() {
        let dir = std::env::temp_dir().join(format!("wg-prune-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("index.db")).unwrap();
        let mut conn = store.conn().unwrap();
        let stamp = Stamp {
            mtime: 0,
            size: 0,
            mods: 0,
        };
        for p in ["/n/a", "/n/secret/b", "/unplugged/c", "/removed/d", "/nx/e"] {
            store
                .put(&mut conn, Path::new(p), stamp, false, &[], &[])
                .unwrap();
        }
        // `/unplugged` isn't there, but it is still listed.
        let folders = ["/n".into(), "/unplugged/".into()];
        prune(&store, &folders, |p| p.starts_with("/n/secret")).unwrap();
        let mut left: Vec<_> = store.known(&conn).unwrap().into_keys().collect();
        left.sort();
        assert_eq!(left, ["/n/a", "/unplugged/c"].map(PathBuf::from));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_unavailable_model_skips_and_loses_nothing() {
        let dir = std::env::temp_dir().join(format!("wg-unavailable-{}", std::process::id()));
        let files = dir.join("files");
        std::fs::create_dir_all(&files).unwrap();
        let paths = [files.join("a.txt"), files.join("b.txt")];
        for p in &paths {
            std::fs::write(p, "some words").unwrap();
        }
        let down = Arc::new(AtomicBool::new(true));
        let gpu = down.clone();
        let embedder = Embedder::fake(move |inputs| {
            if gpu.load(Ordering::Relaxed) {
                Err(Unavailable("no memory".into()).into())
            } else {
                Ok(vec![vec![0.; embed::DIMS]; inputs.len()])
            }
        });
        let store = Store::open(&dir.join("index.db")).unwrap();
        let ctl = Control::default();
        let mut ix = Indexer {
            store: &store,
            conn: store.conn().unwrap(),
            embedder: &embedder,
            ctl: &ctl,
            pending: Vec::new(),
        };
        let roots = [files];
        // The walk, then changed paths.
        for (mut rescan, mut dirty) in [(true, HashSet::new()), (false, HashSet::from(paths))] {
            down.store(true, Ordering::Relaxed);
            let before = dirty.len();
            let walk = rescan;
            let err = ix.pass(&roots, &mut rescan, &mut dirty).unwrap_err();
            assert!(err.is::<Unavailable>());
            assert_eq!((rescan, dirty.len()), (walk, before));
            let s = ctl.status();
            assert_eq!(s.done, s.total);
            assert!(store.known(&ix.conn).unwrap().is_empty());

            down.store(false, Ordering::Relaxed);
            ix.pass(&roots, &mut rescan, &mut dirty).unwrap();
            assert_eq!(store.known(&ix.conn).unwrap().len(), 2);
            assert!(!rescan && dirty.is_empty());
            // Counts are of the last pass alone; after a walk that's the (empty) changed files.
            let n = if walk { 0 } else { 2 };
            assert_eq!((ctl.status().done, ctl.status().total), (n, n));
            store.remove(&ix.conn, &roots[0]).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn changes_seen_while_unplugged_index_once_back_on_ac() {
        let dir = std::env::temp_dir().join(format!("wg-unplugged-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, "some words").unwrap();
        let embedder = Embedder::fake(|inputs| Ok(vec![vec![0.; embed::DIMS]; inputs.len()]));
        let store = Store::open(&dir.join("index.db")).unwrap();
        let ctl = Control::default();
        ctl.set_limits(Limits {
            plugged_in_only: true,
            ..Limits::default()
        });
        ctl.set_power(Power {
            on_battery: true,
            ..Power::default()
        });
        let mut ix = Indexer {
            store: &store,
            conn: store.conn().unwrap(),
            embedder: &embedder,
            ctl: &ctl,
            pending: Vec::new(),
        };
        let (mut rescan, mut dirty) = (false, HashSet::from([file]));
        ix.pass(&[], &mut rescan, &mut dirty).unwrap();
        assert!(store.known(&ix.conn).unwrap().is_empty());
        assert_eq!(dirty.len(), 1);

        ctl.set_power(Power::default());
        ix.pass(&[], &mut rescan, &mut dirty).unwrap();
        assert_eq!(store.known(&ix.conn).unwrap().len(), 1);
        assert!(dirty.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_schedule_holds_back_last_and_overrides_end_with_the_block() {
        use Effort::{High, Low, Medium};
        // Blocks around a fixed instant, whatever the time zone.
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let minute = schedule::minute_of_day(now);
        let block = |effort| Block {
            from: minute,
            to: (minute + 60) % (24 * 60),
            effort,
        };
        let later = now + Duration::from_secs(2 * 3600);
        let ctl = Control::default();
        let at = |time, f: &dyn Fn(&mut State)| ctl.update_at(time, f);
        let nothing = |_: &mut State| {};
        let effort = || ctl.state.lock().unwrap().effective();

        at(now, &|s| {
            s.effort = Medium;
            s.schedule = vec![block(None)];
        });
        assert_eq!(ctl.mode(), Mode::ScheduledOff);
        let until = ctl.status().scheduled.unwrap().until;
        assert_eq!(until, schedule::next_at(now, block(None).to));
        // Pause and the battery come first.
        assert_eq!(at(now, &|s| s.user_paused = true), Mode::UserPaused);
        at(now, &|s| s.user_paused = false);
        let unplugged = |s: &mut State| {
            s.power.on_battery = true;
            s.limits.plugged_in_only = true;
        };
        assert_eq!(at(now, &unplugged), Mode::Unplugged);
        at(now, &|s| s.power = Power::default());
        assert_eq!(at(later, &nothing), Mode::Full, "the block ended");

        // Resuming during an off block lasts until it ends.
        at(now, &nothing);
        at(now, &|s| {
            s.override_block(None);
        });
        assert_eq!((ctl.mode(), effort()), (Mode::Full, Medium));
        assert!(ctl.status().scheduled.unwrap().overridden);
        // It never beats the battery.
        assert_eq!(at(now, &unplugged), Mode::Unplugged);
        at(now, &|s| s.power = Power::default());
        at(later, &nothing);
        assert_eq!(at(now, &nothing), Mode::ScheduledOff, "next time it is off");

        // A block's effort applies, a pick overrides it, and both end with it.
        at(now, &|s| s.schedule = vec![block(Some(High))]);
        assert_eq!((ctl.mode(), effort()), (Mode::Full, High));
        at(now, &|s| {
            s.override_block(Some(Low));
        });
        assert_eq!(effort(), Low);
        at(later, &nothing);
        assert_eq!(effort(), Medium);

        // Through the public calls, at the real time: a block over the whole day but a minute.
        let minute = schedule::minute_of_day(SystemTime::now());
        let ctl = Control::default();
        ctl.set_schedule(vec![Block {
            from: (minute + 24 * 60 - 2) % (24 * 60),
            to: (minute + 24 * 60 - 3) % (24 * 60),
            effort: None,
        }]);
        assert_eq!((ctl.mode(), ctl.shown_effort()), (Mode::ScheduledOff, None));
        ctl.set_user_paused(false);
        assert_eq!(ctl.mode(), Mode::Full);
        assert!(!ctl.pick_effort(Low), "not saved during a block");
        assert_eq!(ctl.shown_effort(), Some(Low));
        // Taking the pick back returns to the block.
        ctl.use_schedule();
        assert_eq!((ctl.mode(), ctl.shown_effort()), (Mode::ScheduledOff, None));
        assert!(!ctl.pick_effort(Low));
        ctl.set_schedule(Vec::new());
        assert!(ctl.pick_effort(High));
    }

    #[test]
    fn a_snooze_pauses_until_its_minute_or_resume() {
        let ctl = Control::default();
        let half_hour = Duration::from_secs(30 * 60);
        let before = SystemTime::now();
        ctl.snooze(half_hour);
        let until = ctl.status().snoozed.unwrap();
        assert_eq!(until.duration_since(UNIX_EPOCH).unwrap().as_secs() % 60, 0);
        assert!(until >= before + half_hour);
        assert!(until <= SystemTime::now() + half_hour + Duration::from_secs(60));

        // The battery and the schedule don't change what it shows; the clock ends it.
        let unplugged = |s: &mut State| {
            s.power.on_battery = true;
            s.limits.plugged_in_only = true;
        };
        assert_eq!(ctl.update_at(before, unplugged), Mode::Snoozed);
        assert_eq!(ctl.update_at(until, |_| {}), Mode::Unplugged);
        assert_eq!(ctl.status().snoozed, None);

        ctl.set_power(Power::default());
        ctl.snooze(half_hour);
        assert_eq!(ctl.mode(), Mode::Snoozed);
        ctl.set_user_paused(false);
        assert_eq!(ctl.mode(), Mode::Full, "Resume cancels it");
        // A snooze replaces a pause, so it resumes by itself.
        ctl.set_user_paused(true);
        ctl.snooze(half_hour);
        assert_eq!(ctl.update_at(until + half_hour, |_| {}), Mode::Full);
    }
}
