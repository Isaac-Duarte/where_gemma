//! What the launcher says about indexing: nothing when all is well, else one short state with a
//! glyph, in the design's order of precedence.

use std::time::Duration;

use gpui_kit::assets::IconName;

use crate::config::Effort;
use crate::config::power::Mode;
use crate::config::schedule;
use crate::index::control::Status;
use crate::ui::menu::{effort_label, effort_text};
use crate::ui::settings_window::{GENERAL_TAB, INDEXING_TAB};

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
                String::new(),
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
    if s.failed {
        return held(
            "Indexing failed".into(),
            "Indexing failed · retries by itself".into(),
            Tone::Warn,
            IconName::TriangleAlert,
            Click::Nothing,
        );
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
            format!("{name} · {}", crate::app::time_left(left)),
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

/// The tray menu's header: the state, large, with a line under it.
#[derive(Debug, PartialEq)]
pub struct Header {
    pub title: String,
    pub detail: String,
    pub tone: Tone,
    /// `None` while there is a progress ring instead.
    pub icon: Option<IconName>,
    pub progress: Option<u8>,
}

/// The first state that applies, in the same order as `notice`. `files` is how many are
/// searchable, once counted; `resume_at` the battery level that ends a low-battery pause.
pub fn header(
    s: &Status,
    effort: Effort,
    model_missing: bool,
    files: Option<usize>,
    resume_at: f64,
) -> Header {
    let say = |title: &str, detail: &str, tone, icon| Header {
        title: title.into(),
        detail: detail.into(),
        tone,
        icon: Some(icon),
        progress: None,
    };
    let searchable = files.map_or_else(String::new, |n| {
        format!("{} files searchable", crate::app::thousands(n))
    });
    let block = s.scheduled.map(|b| (b, schedule::clock(b.until)));
    if model_missing {
        return say(
            "Model file missing",
            "Names and words only",
            Tone::Error,
            IconName::TriangleAlert,
        );
    }
    match s.mode {
        Mode::UserPaused => {
            return say("Paused", "Until you resume", Tone::Plain, IconName::Pause);
        }
        Mode::Snoozed => {
            let until = s.snoozed.map(schedule::clock).unwrap_or_default();
            let title = format!("Snoozed until {until}");
            return say(&title, "Resumes by itself", Tone::Plain, IconName::Moon);
        }
        Mode::Unplugged => {
            let detail = "Starts when plugged in";
            return say("Paused on battery", detail, Tone::Warn, IconName::Plug);
        }
        Mode::LowPaused => {
            return say(
                &format!("Paused: battery {:.0}%", s.power.percent),
                &format!("Resumes at {resume_at:.0}% or plugged in"),
                Tone::Warn,
                IconName::BatteryLow,
            );
        }
        Mode::ScheduledOff => {
            let until = block.map(|(_, until)| until).unwrap_or_default();
            let title = format!("Off until {until}");
            return say(&title, &searchable, Tone::Plain, IconName::CircleMinus);
        }
        Mode::Full | Mode::Light => {}
    }
    if s.failed {
        let icon = IconName::TriangleAlert;
        return say("Indexing failed", "Retries by itself", Tone::Warn, icon);
    }
    if s.waiting {
        let title = "Waiting for the GPU";
        return say(title, "Retries by itself", Tone::Warn, IconName::Clock);
    }
    let progress = s.progress();
    let running = |title: String, detail: String, icon| Header {
        title,
        detail,
        tone: Tone::Plain,
        icon: progress.is_none().then_some(icon),
        progress,
    };
    let level = effort_label(effort);
    // A pick of the user's own shows ahead of what the battery makes of it.
    if let (Some(_), Some((b, until))) = (progress, &block)
        && b.overridden
    {
        return running(
            format!("Indexing at {level}"),
            format!("Your choice until {until}"),
            IconName::CircleCheck,
        );
    }
    if s.mode == Mode::Light {
        let (title, detail) = if s.power.on_battery {
            ("On battery: light indexing", "Media waits for mains power")
        } else {
            ("Power saver: light indexing", "Media waits until it is off")
        };
        return running(title.into(), detail.into(), IconName::BatteryLow);
    }
    if progress.is_none() {
        return running("Up to date".into(), searchable, IconName::CircleCheck);
    }
    let left = s.eta.map(crate::app::time_left);
    if block.is_some() {
        let detail = left.map_or_else(|| "Estimating time…".into(), capitalized);
        return running(
            format!("Indexing at {level}"),
            detail,
            IconName::CircleCheck,
        );
    }
    let title = left.map_or_else(
        || "Indexing".into(),
        |left| format!("Indexing, {}", left.trim_end_matches(" left")),
    );
    let (done, total) = (
        crate::app::thousands(s.done),
        crate::app::thousands(s.total),
    );
    running(
        title,
        format!("{done} of {total} files"),
        IconName::CircleCheck,
    )
}

pub fn capitalized(line: String) -> String {
    let mut chars = line.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// The line under the tray menu's effort control: what a pick there does now. `normal` is the
/// effort outside the schedule; `next` the time and effort of the block that starts next.
pub fn caption(s: &Status, normal: Effort, next: Option<(String, Option<Effort>)>) -> String {
    let named = |effort: Option<Effort>| effort.map_or("off", effort_label);
    match s.mode {
        Mode::UserPaused | Mode::Snoozed | Mode::LowPaused => "Applies when it resumes.".into(),
        Mode::Unplugged => "Applies when plugged in.".into(),
        _ => match s.scheduled {
            Some(b) if b.overridden => "Then the schedule.".into(),
            Some(b) if b.effort.is_none() => "Off by schedule. Pick to run.".into(),
            Some(_) => format!("Set by schedule. Normal: {}.", effort_label(normal)),
            None => match next {
                Some((at, effort)) => format!("Schedule: {} from {at}.", named(effort)),
                None => effort_text(normal).into(),
            },
        },
    }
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
    use crate::config::power::Power;
    use crate::index::control::Scheduled;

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
            failed: false,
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
            said(status(Mode::Unplugged, 0, 0)),
            both("", "Paused on battery · starts when plugged in")
        );
        // Pausing outranks waiting for the GPU, which outranks progress.
        let waiting = |mode| Status {
            waiting: true,
            ..status(mode, 2, 40)
        };
        assert_eq!(said(waiting(Mode::UserPaused)).0, "Paused");
        assert_eq!(said(waiting(Mode::Full)).0, "Waiting for GPU");
        let failed = Status {
            failed: true,
            ..status(Mode::Full, 40, 40)
        };
        assert_eq!(said(failed).0, "Indexing failed");
        assert_eq!(
            header(&failed, Effort::Low, false, None, 25.).title,
            "Indexing failed"
        );
        // A missing model outranks everything.
        let missing = notice(&status(Mode::UserPaused, 0, 0), Effort::Low, true).unwrap();
        assert_eq!(
            (missing.chip.as_str(), missing.tone),
            ("Model missing", Tone::Error)
        );
    }

    #[test]
    fn the_menu_header_names_the_first_state_that_applies() {
        let said = |s: &Status| {
            let h = header(s, Effort::High, false, Some(14_800), 25.);
            (h.title, h.detail)
        };
        let running = status(Mode::Full, 2_064, 14_800);
        assert_eq!(
            said(&running),
            both("Indexing, about 10 min", "2,064 of 14,800 files")
        );
        let idle = status(Mode::Full, 40, 40);
        assert_eq!(said(&idle), both("Up to date", "14,800 files searchable"));
        assert_eq!(
            said(&status(Mode::LowPaused, 2, 40)),
            both("Paused: battery 17%", "Resumes at 25% or plugged in")
        );
        assert_eq!(
            said(&status(Mode::Light, 2, 40)).0,
            "On battery: light indexing"
        );
        // A pause outranks waiting for the GPU, which outranks a pass.
        let waiting = |mode| Status {
            waiting: true,
            ..status(mode, 2, 40)
        };
        assert_eq!(said(&waiting(Mode::UserPaused)).0, "Paused");
        assert_eq!(said(&waiting(Mode::Full)).0, "Waiting for the GPU");

        let now = SystemTime::now();
        let until = schedule::clock(now);
        let block = |overridden| Status {
            scheduled: Some(Scheduled {
                index: 0,
                until: now,
                effort: None,
                overridden,
            }),
            ..running
        };
        assert_eq!(
            said(&block(false)),
            both("Indexing at High", "About 10 min left")
        );
        assert_eq!(
            said(&block(true)),
            both("Indexing at High", &format!("Your choice until {until}"))
        );
    }

    #[test]
    fn the_effort_caption_says_what_a_pick_does_now() {
        let said = |s: &Status, next| caption(s, Effort::Medium, next);
        let idle = status(Mode::Full, 0, 0);
        assert_eq!(said(&idle, None), "Rests as long as it works.");
        assert_eq!(
            said(&idle, Some(("18:00".into(), None))),
            "Schedule: off from 18:00."
        );
        let block = |mode, effort, overridden| Status {
            scheduled: Some(Scheduled {
                index: 0,
                until: SystemTime::now(),
                effort,
                overridden,
            }),
            ..status(mode, 0, 0)
        };
        assert_eq!(
            said(&block(Mode::Full, Some(Effort::High), false), None),
            "Set by schedule. Normal: Medium."
        );
        assert_eq!(
            said(&block(Mode::ScheduledOff, None, false), None),
            "Off by schedule. Pick to run."
        );
        assert_eq!(
            said(&block(Mode::Full, None, true), None),
            "Then the schedule."
        );
        assert_eq!(
            said(&block(Mode::Snoozed, None, true), None),
            "Applies when it resumes."
        );
        assert_eq!(
            said(&status(Mode::Unplugged, 0, 0), None),
            "Applies when plugged in."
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
