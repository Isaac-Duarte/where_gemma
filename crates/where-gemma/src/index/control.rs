//! What the indexer is doing and may do: pause, snooze, the schedule, the effort, and the
//! progress and time left of the current pass.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::Effort;
use crate::config::power::{self, Limits, Mode, Power};
use crate::config::schedule::{self, Block};

/// A file event, or `None` when the mode changed.
pub(super) type Msg = Option<notify::Result<notify::Event>>;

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
    pub(super) done: AtomicUsize,
    pub(super) total: AtomicUsize,
    rate: Mutex<Rate>,
    /// Backing off because the model can't be used.
    pub(super) waiting: AtomicBool,
    /// Backing off because indexing failed for another reason.
    pub(super) failed: AtomicBool,
    /// The folders or exclusions changed: the indexer starts over.
    pub(super) reload: AtomicBool,
    /// Nothing was indexed when the app started, and the first walk hasn't finished.
    // shortcut: a restart midway shows the ordinary status instead; store the fact if it matters.
    first_run: AtomicBool,
    state: Mutex<State>,
    changed: Condvar,
    wakers: Mutex<Vec<mpsc::Sender<()>>>,
    pub(super) tx: mpsc::Sender<Msg>,
    pub(super) rx: Mutex<mpsc::Receiver<Msg>>,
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
    /// Indexing failed and waits to try again.
    pub failed: bool,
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
            failed: AtomicBool::new(false),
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
            changed: Condvar::new(),
            wakers: Mutex::new(Vec::new()),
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
            failed: self.failed.load(Ordering::Relaxed),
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
        if self.first_run.swap(first_run, Ordering::Relaxed) != first_run {
            crate::desktop::tray::refresh();
        }
    }

    /// Registers a channel woken when indexing runnability or AC power changes.
    pub fn wake_on_change(&self, tx: mpsc::Sender<()>) {
        self.wakers.lock().unwrap().push(tx);
    }

    pub(super) fn set_waiting(&self, waiting: bool) {
        if self.waiting.swap(waiting, Ordering::Relaxed) != waiting {
            crate::desktop::tray::refresh();
        }
    }

    pub(super) fn set_failed(&self, failed: bool) {
        if self.failed.swap(failed, Ordering::Relaxed) != failed {
            crate::desktop::tray::refresh();
        }
    }

    /// Makes the indexer read the folders and exclusions again.
    pub fn reload(&self) {
        self.reload.store(true, Ordering::Relaxed);
        let _ = self.tx.send(None);
    }

    pub(super) fn reloading(&self) -> bool {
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
    pub(super) fn rest(&self, busy: Duration) {
        let mut s = self.state.lock().unwrap();
        let was = (s.mode, s.effective());
        let until = Instant::now() + was.1.rest(busy);
        while (s.mode, s.effective()) == was {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            s = self.changed.wait_timeout(s, left).unwrap().0;
        }
    }

    /// Starts counting a pass of `total` files. The rate starts over, so time spent paused,
    /// waiting or idle never counts.
    pub(super) fn begin(&self, total: usize) {
        *self.rate.lock().unwrap() = Rate::new(Instant::now());
        let prev_done = self.done.swap(0, Ordering::Relaxed);
        let prev_total = self.total.swap(total, Ordering::Relaxed);
        if total > 0 || prev_done < prev_total {
            crate::desktop::tray::refresh();
        }
    }

    pub(super) fn step(&self) {
        self.rate.lock().unwrap().step(Instant::now());
        let done = self.done.fetch_add(1, Ordering::Relaxed) + 1;
        if done == self.total.load(Ordering::Relaxed) {
            crate::desktop::tray::refresh();
        }
    }

    /// Ends the pass, finished or cut short: nothing more is expected of it.
    pub(super) fn end(&self) {
        let done = self.done.load(Ordering::Relaxed);
        if self.total.swap(done, Ordering::Relaxed) != done {
            crate::desktop::tray::refresh();
        }
    }

    pub(super) fn mode(&self) -> Mode {
        self.state.lock().unwrap().mode
    }

    fn update(&self, f: impl FnOnce(&mut State)) -> Mode {
        self.update_at(SystemTime::now(), f)
    }

    fn update_at(&self, now: SystemTime, f: impl FnOnce(&mut State)) -> Mode {
        let (mode, wake_channels, refresh_tray) = {
            let mut s = self.state.lock().unwrap();
            let was = s.effective();
            let prev_mode = s.mode;
            let prev_battery = s.power.on_battery;
            let prev_saver = s.power.saver;
            let prev_pct = s.power.percent.round();
            let prev_block = s.block;
            let prev_snooze = s.snooze;
            let prev_schedule_empty = s.schedule.is_empty();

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
            let notify_waiters = mode != prev_mode
                || effort != was
                || s.block != prev_block
                || s.snooze != prev_snooze
                || s.power.on_battery != prev_battery
                || s.power.saver != prev_saver
                || s.schedule.is_empty() != prev_schedule_empty;
            if notify_waiters {
                self.changed.notify_all();
            }
            let wake_channels = mode != prev_mode || s.power.on_battery != prev_battery;
            let refresh_tray = notify_waiters
                || (!mode.runs() && (s.power.percent.round() - prev_pct).abs() > f64::EPSILON);
            (mode, wake_channels, refresh_tray)
        };
        if wake_channels {
            self.wakers.lock().unwrap().retain(|tx| tx.send(()).is_ok());
        }
        if refresh_tray {
            crate::desktop::tray::refresh();
        }
        mode
    }
}

/// Rechecks the wall clock each minute while a schedule or snooze is active, and sleeps until
/// one is set otherwise.
pub fn keep_time(ctl: Arc<Control>) {
    std::thread::Builder::new()
        .name("clock".into())
        .spawn(move || {
            loop {
                let timed_out = {
                    let mut s = ctl.state.lock().unwrap();
                    while s.schedule.is_empty() && s.snooze.is_none() {
                        s = ctl.changed.wait(s).unwrap();
                    }
                    let secs = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let wait = Duration::from_secs(60 - secs % 60);
                    let (guard, res) = ctl.changed.wait_timeout(s, wait).unwrap();
                    drop(guard);
                    res.timed_out()
                };
                if timed_out {
                    ctl.tick();
                }
            }
        })
        .expect("spawn clock");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::embed::Embedder;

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
