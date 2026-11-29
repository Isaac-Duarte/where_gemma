//! Daily time blocks, in local time, that set the effort or switch indexing off, and how clock
//! times read: the UI follows the system's 12- or 24-hour form, the config file is 24-hour.

use std::ffi::CStr;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::config::Effort;

const DAY: u16 = 24 * 60;

/// From `from` up to `to`, in minutes after midnight; past midnight if `to` is the earlier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    pub from: u16,
    pub to: u16,
    /// `None` is off.
    pub effort: Option<Effort>,
}

impl Block {
    fn covers(&self, minute: u16) -> bool {
        if self.from < self.to {
            (self.from..self.to).contains(&minute)
        } else {
            minute >= self.from || minute < self.to
        }
    }
}

/// The first block covering `minute`: the one in force.
fn first(blocks: &[Block], minute: u16) -> Option<usize> {
    blocks.iter().position(|b| b.covers(minute))
}

/// The block in force at `minute`, and the minute it stops being so: its end, or the start of an
/// earlier-listed one.
pub fn current(blocks: &[Block], minute: u16) -> Option<(usize, u16)> {
    let i = first(blocks, minute)?;
    let end = (1..DAY)
        .map(|d| (minute + d) % DAY)
        .find(|&m| first(blocks, m) != Some(i))?;
    Some((i, end))
}

/// The next block to come into force after `minute`, and when.
pub fn next_start(blocks: &[Block], minute: u16) -> Option<(usize, u16)> {
    (1..=DAY)
        .map(|d| (minute + d) % DAY)
        .find_map(|m| Some((first(blocks, m)?, m)))
}

/// Either clock form, "18:00" or "6:00 PM", and TOML's "18:00:00".
pub fn minutes(time: &str) -> Option<u16> {
    let time = time.trim().to_ascii_lowercase().replace('.', "");
    let (time, noon) = match (time.strip_suffix("am"), time.strip_suffix("pm")) {
        (Some(rest), _) => (rest.trim_end(), Some(0)),
        (_, Some(rest)) => (rest.trim_end(), Some(12)),
        _ => (time.as_str(), None),
    };
    let mut parts = time.split(':');
    let mut part = |below| parts.next()?.parse::<u16>().ok().filter(|&n| n < below);
    let (mut hour, minute) = (part(24)?, part(60)?);
    let seconds = parts.next().is_none_or(|s| s == "00");
    if let Some(noon) = noon {
        // 12 AM is midnight and 12 PM is noon.
        hour = (1..=12).contains(&hour).then_some(hour % 12 + noon)?;
    }
    (seconds && parts.next().is_none()).then_some(hour * 60 + minute)
}

/// As the config file writes it: "18:00".
pub fn hhmm(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

/// As the system writes clock times: "18:00" or "6:00 PM".
pub fn show(minute: u16) -> String {
    written(minute, *TWELVE_HOUR)
}

fn written(minute: u16, twelve_hour: bool) -> String {
    if !twelve_hour {
        return hhmm(minute);
    }
    let (hour, minute) = (minute / 60, minute % 60);
    let half = if hour < 12 { "AM" } else { "PM" };
    format!("{}:{minute:02} {half}", (hour + 11) % 12 + 1)
}

/// Read from a locale object of our own: the process's locale stays "C", so nothing else changes
/// how it formats or parses. 24-hour if `LC_TIME` names a locale that isn't installed.
static TWELVE_HOUR: LazyLock<bool> = LazyLock::new(|| {
    // SAFETY: the name is a C string, and the locale outlives the string borrowed from it.
    unsafe {
        let locale = libc::newlocale(libc::LC_TIME_MASK, c"".as_ptr(), std::ptr::null_mut());
        if locale.is_null() {
            return false;
        }
        let format = CStr::from_ptr(libc::nl_langinfo_l(libc::T_FMT, locale));
        let twelve = is_twelve_hour(&format.to_string_lossy());
        libc::freelocale(locale);
        twelve
    }
});

/// Whether a `strftime` time format counts hours to 12: `%I`, `%l`, or `%r` for the whole time.
fn is_twelve_hour(format: &str) -> bool {
    let flags = ['-', '_', '0', '^', '#', 'O', 'E'];
    format
        .split('%')
        .skip(1)
        .any(|s| s.trim_start_matches(flags).starts_with(['I', 'l', 'r']))
}

/// `at` on the local calendar and clock.
pub fn local(at: SystemTime) -> libc::tm {
    let secs = at.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as libc::time_t;
    // SAFETY: `tm` is plain data, and both pointers are to live locals.
    unsafe {
        let mut tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm
    }
}

pub fn minute_of_day(at: SystemTime) -> u16 {
    let tm = local(at);
    (tm.tm_hour * 60 + tm.tm_min) as u16
}

/// The first time after `now` that the local clock reads `minute`.
pub fn next_at(now: SystemTime, minute: u16) -> SystemTime {
    let mut tm = local(now);
    if minute <= minute_of_day(now) {
        tm.tm_mday += 1;
    }
    tm.tm_hour = (minute / 60).into();
    tm.tm_min = (minute % 60).into();
    tm.tm_sec = 0;
    // mktime works out whether DST applies on that day, and carries the day into the month.
    tm.tm_isdst = -1;
    // SAFETY: `tm` is a live local.
    let secs = unsafe { libc::mktime(&mut tm) };
    UNIX_EPOCH + Duration::from_secs(secs.max(0) as u64)
}

/// `at`, or the whole minute after it.
pub fn whole_minute(at: SystemTime) -> SystemTime {
    let since = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since.as_secs() + u64::from(since.subsec_nanos() > 0);
    UNIX_EPOCH + Duration::from_secs(secs.div_ceil(60) * 60)
}

/// `at` on the local clock, as the system writes it.
pub fn clock(at: SystemTime) -> String {
    show(minute_of_day(at))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_block_wins_and_may_cross_midnight() {
        let block = |from, to| Block {
            from: minutes(from).unwrap(),
            to: minutes(to).unwrap(),
            effort: None,
        };
        let blocks = [
            block("12:00", "13:00"),
            block("22:00", "08:00"),
            block("09:00", "18:00"),
        ];
        let at = |time| current(&blocks, minutes(time).unwrap()).map(|(i, end)| (i, hhmm(end)));
        let until = |i, end: &str| Some((i, end.to_string()));
        assert_eq!(at("22:00"), until(1, "08:00"));
        assert_eq!(at("00:00"), until(1, "08:00"));
        assert_eq!(at("07:59"), until(1, "08:00"));
        assert_eq!(at("08:00"), None);
        assert_eq!(at("21:59"), None);
        // An earlier-listed block cuts a later one short.
        assert_eq!(at("10:00"), until(2, "12:00"));
        assert_eq!(at("12:30"), until(0, "13:00"));
        assert_eq!(at("13:00"), until(2, "18:00"));
        // What comes next, also around midnight.
        let next = |time| next_start(&blocks, minutes(time).unwrap()).map(|(i, m)| (i, hhmm(m)));
        assert_eq!(next("08:00"), until(2, "09:00"));
        assert_eq!(next("18:00"), until(1, "22:00"));
        assert_eq!(next_start(&[], 0), None);

        assert_eq!(minutes("8:05"), Some(485));
        assert_eq!(minutes("22:00:00"), Some(1320));
        for bad in ["24:00", "7:60", "noon", "7", "07:00:30", "1:2:00:00"] {
            assert_eq!(minutes(bad), None, "{bad}");
        }

        // The end as an instant, today or tomorrow.
        let now = SystemTime::now();
        for ahead in [1, 600, DAY] {
            let minute = (minute_of_day(now) + ahead) % DAY;
            let then = next_at(now, minute);
            assert_eq!(minute_of_day(then), minute);
            let wait = then.duration_since(now).unwrap();
            assert!(wait <= Duration::from_secs(25 * 3600), "{wait:?}");
        }
    }

    #[test]
    fn clock_times_round_trip_in_both_forms() {
        for minute in 0..DAY {
            for twelve_hour in [false, true] {
                let text = written(minute, twelve_hour);
                assert_eq!(minutes(&text), Some(minute), "{text}");
            }
        }
        let shown = |m| (written(m, false), written(m, true));
        let both = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(shown(0), both("00:00", "12:00 AM"));
        assert_eq!(shown(12 * 60), both("12:00", "12:00 PM"));
        assert_eq!(shown(18 * 60 + 30), both("18:30", "6:30 PM"));
        for (typed, minute) in [("6:00pm", 1080), ("06:00 p.m.", 1080), (" 12:05 am ", 5)] {
            assert_eq!(minutes(typed), Some(minute), "{typed}");
        }
        for bad in ["0:00 AM", "13:00 PM", "6 PM", "pm", "6:00 xm"] {
            assert_eq!(minutes(bad), None, "{bad}");
        }

        // As glibc gives them: en_US, en_GB, C, and the other ways to say 12 hours.
        for format in ["%r", "%I:%M:%S %p", "%p %l:%M", "%-I:%M"] {
            assert!(is_twelve_hour(format), "{format}");
        }
        for format in ["%T", "%H:%M:%S", "%H.%M.%S", "%k:%M", "%R"] {
            assert!(!is_twelve_hour(format), "{format}");
        }
    }
}
