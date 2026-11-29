//! What the launcher says about indexing: nothing when all is well, else one short state with a
//! glyph, in the design's order of precedence.

use std::time::Duration;

use gpui_kit::assets::IconName;

use crate::config::Effort;
use crate::indexer::Status;
use crate::menu::effort_label;
use crate::power::Mode;
use crate::schedule;
use crate::settings::{GENERAL_TAB, INDEXING_TAB};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Plain,
    Warn,
    Error,
}

/// What a click on the bar's chip does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
    Nothing,
    Resume,
    /// Opens settings at this tab.
    Settings(usize),
}

#[derive(Debug, PartialEq)]
pub struct Notice {
    /// In the collapsed bar.
    pub chip: String,
    /// In the footer, with results open.
    pub foot: String,
    pub tone: Tone,
    /// The glyph; `None` while there is a progress ring instead.
    pub icon: Option<IconName>,
    pub progress: Option<u8>,
    pub click: Click,
}

/// The first state that applies. `effort` is the one in force.
// shortcut: battery and schedule holds show even with no file waiting, as nothing counts those
// while indexing is held; count them in the indexer if the chip at night bothers.
pub fn notice(s: &Status, effort: Effort, model_missing: bool) -> Option<Notice> {
    let held = |chip: String, foot: String, tone, icon, click| {
        Some(Notice {
            chip,
            foot,
            tone,
            icon: Some(icon),
            progress: None,
            click,
        })
    };
    let both = |line: String| (line.clone(), line);
    if model_missing {
        return held(
            "Model missing".into(),
            "Model file missing · names and words only".into(),
            Tone::Error,
            IconName::TriangleAlert,
            Click::Settings(GENERAL_TAB),
        );
    }
    match s.mode {
        Mode::UserPaused => {
            return held(
                "Paused".into(),
                "Paused until you resume".into(),
                Tone::Plain,
                IconName::Pause,
                Click::Resume,
            );
        }
        Mode::Snoozed => {
            let until = s.snoozed.map(schedule::clock).unwrap_or_default();
            let (chip, foot) = both(format!("Snoozed until {until}"));
            return held(chip, foot, Tone::Plain, IconName::Moon, Click::Resume);
        }
        Mode::Unplugged => {
            return held(
                "Paused on battery".into(),
                "Paused on battery · starts when plugged in".into(),
                Tone::Warn,
                IconName::Plug,
                Click::Settings(INDEXING_TAB),
            );
        }
        Mode::LowPaused => {
            let (chip, foot) = both(format!("Paused · battery {:.0}%", s.power.percent));
            let click = Click::Settings(INDEXING_TAB);
            return held(chip, foot, Tone::Warn, IconName::BatteryLow, click);
        }
        Mode::ScheduledOff => {
            let until = s.scheduled.map(|b| schedule::clock(b.until));
            let until = until.unwrap_or_default();
            return held(
                format!("Off until {until}"),
                format!("Off by schedule until {until}"),
                Tone::Plain,
                IconName::CircleMinus,
                Click::Resume,
            );
        }
        Mode::Full | Mode::Light => {}
    }
    if s.waiting {
        return held(
            "Waiting for GPU".into(),
            "Waiting for graphics memory".into(),
            Tone::Warn,
            IconName::Clock,
            Click::Nothing,
        );
    }
    let progress = s.progress()?;
    let on_battery = s.mode == Mode::Light && s.power.on_battery;
    let level = effort_label(effort);
    let block = s.scheduled.map(|b| (b, schedule::clock(b.until)));
    let name = match &block {
        Some((b, until)) if b.overridden => format!("Indexing at {level} until {until}"),
        _ if on_battery => "Light indexing on battery".into(),
        Some((_, until)) => format!("Indexing at {level} until {until}"),
        None if s.mode == Mode::Light => "Light indexing (power saver)".into(),
        None => "Indexing".into(),
    };
    let short = if on_battery { "On battery" } else { "Indexing" };
    let (chip, foot) = match s.eta {
        Some(left) => (
            format!("{short} · {}", brief(left)),
            format!("{name} · {}", crate::time_left(left)),
        ),
        None => (short.into(), format!("{name} · estimating…")),
    };
    Some(Notice {
        chip,
        foot,
        tone: Tone::Plain,
        icon: None,
        progress: Some(progress),
        click: Click::Nothing,
    })
}

/// "10 min", rounded as `time_left` rounds.
fn brief(left: Duration) -> String {
    let min = left.as_secs_f64() / 60.;
    if min < 1. {
        "<1 min".into()
    } else if min < 10. {
        format!("{min:.0} min")
    } else if min < 57.5 {
        format!("{:.0} min", (min / 5.).round() * 5.)
    } else {
        format!("{:.0} h", (min / 60.).round().max(1.))
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::indexer::Scheduled;
    use crate::power::Power;

    fn status(mode: Mode, done: usize, total: usize) -> Status {
        Status {
            mode,
            power: Power {
                on_battery: mode != Mode::Full,
                percent: 17.,
                saver: false,
            },
            done,
            total,
            eta: Some(Duration::from_secs(600)),
            waiting: false,
            scheduled: None,
            snoozed: None,
        }
    }

    fn said(s: Status) -> (String, String) {
        let n = notice(&s, Effort::Low, false).unwrap();
        (n.chip, n.foot)
    }

    fn both(a: &str, b: &str) -> (String, String) {
        (a.to_string(), b.to_string())
    }

    #[test]
    fn quiet_when_all_is_well_else_the_first_state_that_applies() {
        // Nothing to do, and a few saved files: nothing to say.
        for (done, total) in [(40, 40), (1, 4)] {
            let quiet = status(Mode::Full, done, total);
            assert_eq!(notice(&quiet, Effort::Low, false), None);
        }
        assert_eq!(
            said(status(Mode::Full, 2, 40)),
            both("Indexing · 10 min", "Indexing · about 10 min left")
        );
        assert_eq!(
            said(status(Mode::Light, 2, 40)),
            both(
                "On battery · 10 min",
                "Light indexing on battery · about 10 min left"
            )
        );
        assert_eq!(
            said(status(Mode::LowPaused, 0, 0)),
            both("Paused · battery 17%", "Paused · battery 17%")
        );
        assert_eq!(
            said(status(Mode::Unplugged, 0, 0)).1,
            "Paused on battery · starts when plugged in"
        );
        // Pausing outranks waiting for the GPU, which outranks progress.
        let waiting = |mode| Status {
            waiting: true,
            ..status(mode, 2, 40)
        };
        assert_eq!(said(waiting(Mode::UserPaused)).0, "Paused");
        assert_eq!(said(waiting(Mode::Full)).0, "Waiting for GPU");
        // A missing model outranks everything.
        let missing = notice(&status(Mode::UserPaused, 0, 0), Effort::Low, true).unwrap();
        assert_eq!(
            (missing.chip.as_str(), missing.tone),
            ("Model missing", Tone::Error)
        );
    }

    #[test]
    fn snoozes_and_the_schedule_say_until_when() {
        let now = SystemTime::now();
        let until = schedule::clock(now);
        let block = |overridden| {
            Some(Scheduled {
                index: 0,
                until: now,
                effort: None,
                overridden,
            })
        };
        let snoozed = Status {
            snoozed: Some(now),
            ..status(Mode::Snoozed, 0, 0)
        };
        assert_eq!(said(snoozed).0, format!("Snoozed until {until}"));
        let off = Status {
            scheduled: block(false),
            ..status(Mode::ScheduledOff, 0, 0)
        };
        assert_eq!(said(off).1, format!("Off by schedule until {until}"));
        let running = Status {
            scheduled: block(true),
            ..status(Mode::Full, 2, 40)
        };
        assert_eq!(
            said(running).1,
            format!("Indexing at Low until {until} · about 10 min left")
        );
    }
}
