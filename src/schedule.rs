//! Daily time blocks, in local time, that set the effort or switch indexing off.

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

/// The first block covering `minute`, and the minute it stops being in force: its end, or the
/// start of an earlier-listed one.
pub fn current(blocks: &[Block], minute: u16) -> Option<(usize, u16)> {
    let first = |m| blocks.iter().position(|b| b.covers(m));
    let i = first(minute)?;
    let end = (1..DAY)
        .map(|d| (minute + d) % DAY)
        .find(|&m| first(m) != Some(i))?;
    Some((i, end))
}

/// `"22:00"`, or `"22:00:00"` as TOML writes an unquoted time.
pub fn minutes(time: &str) -> Option<u16> {
    let mut parts = time.split(':');
    let mut part = |below| parts.next()?.parse::<u16>().ok().filter(|&n| n < below);
    let (hour, minute) = (part(24)?, part(60)?);
    let seconds = parts.next().is_none_or(|s| s == "00");
    (seconds && parts.next().is_none()).then_some(hour * 60 + minute)
}

pub fn hhmm(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

fn local(at: SystemTime) -> libc::tm {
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

/// `at` on the local clock, as "18:30".
pub fn clock(at: SystemTime) -> String {
    hhmm(minute_of_day(at))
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
}
