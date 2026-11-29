//! Plain date words in a search ("from last spring", "two weeks ago") and the date a file has
//! for them. They only rank: `last:`, `after:` and `before:` are the strict way.

use std::ops::Range;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use crate::config::schedule;
use crate::index::filter::{days_from_civil, days_in_month};

const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];

const NUMBERS: [&str; 12] = [
    "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven",
    "twelve",
];

/// The first date phrase in `words`: the local days it means, in unix seconds, and the words
/// without it (all of them if there are no others).
pub fn phrase(words: &str, now: i64) -> Option<(Range<i64>, String)> {
    let mut tokens: Vec<&str> = words.split_whitespace().collect();
    let lower: Vec<String> = tokens
        .iter()
        .map(|t| t.trim_end_matches([',', '.', '?', '!']).to_lowercase())
        .collect();
    let lower: Vec<&str> = lower.iter().map(String::as_str).collect();
    let today = schedule::local(UNIX_EPOCH + Duration::from_secs(now.max(0) as u64));
    let (start, len, days) =
        (0..lower.len()).find_map(|i| at(&lower[i..], &today).map(|(len, days)| (i, len, days)))?;
    if len < tokens.len() {
        tokens.drain(start..start + len);
    }
    Some((days, tokens.join(" ")))
}

/// A date phrase at the start of `t`: how many words it is and what days it means. It needs
/// "from", "in" or "during" in front, or "ago" at its end, so that "spring boot", "march
/// madness" or "tax 2024" stay words.
fn at(t: &[&str], today: &libc::tm) -> Option<(usize, Range<i64>)> {
    let (y, m, d) = (today.tm_year + 1900, today.tm_mon + 1, today.tm_mday);
    let lead = usize::from(matches!(t.first(), Some(&("from" | "in" | "during"))));
    if let [n, unit, "ago", ..] = t[lead..]
        && let Some(days) = ago(n, unit, (y, m, d))
    {
        return Some((lead + 3, days));
    }
    if lead == 0 {
        return None;
    }
    let year = |s: &str| {
        let n = s.parse().ok().filter(|n| (1990..=y).contains(n));
        n.filter(|_| s.len() == 4)
    };
    // A month or a season: the month it starts with, and how many it lasts.
    let span = |s: &str| match s {
        "spring" => Some((3, 3)),
        "summer" => Some((6, 3)),
        "fall" | "autumn" => Some((9, 3)),
        "winter" => Some((12, 3)),
        _ => MONTHS
            .iter()
            .position(|month| *month == s)
            .map(|i| (i as i32 + 1, 1)),
    };
    let months = |y, m, n| midnight(y, m, 1)..midnight(y, m + n, 1);
    let day = |offset| midnight(y, m, d + offset)..midnight(y, m, d + offset + 1);
    let (len, days) = match t[1..] {
        ["today", ..] => (1, day(0)),
        ["yesterday", ..] => (1, day(-1)),
        [which @ ("last" | "this"), unit, ..] => {
            let back = i32::from(which == "last");
            let days = match unit {
                // Weeks start on Monday.
                "week" => {
                    let monday = d - (today.tm_wday + 6) % 7 - 7 * back;
                    midnight(y, m, monday)..midnight(y, m, monday + 7)
                }
                "month" => months(y, m - back, 1),
                "year" => months(y - back, 1, 12),
                _ => {
                    let (first, n) = span(unit)?;
                    let end = first + n;
                    let year = match which {
                        // The latest one that is over.
                        "last" if end <= m => y,
                        "last" if end <= m + 12 => y - 1,
                        "last" => y - 2,
                        // This year's, or the winter still running from the year before.
                        _ => y - i32::from(m + 12 < end),
                    };
                    months(year, first, n)
                }
            };
            (2, days)
        }
        [n, ..] if year(n).is_some() => (1, months(year(n)?, 1, 12)),
        [name, n, ..] if span(name).is_some() && year(n).is_some() => {
            let (first, len) = span(name)?;
            (2, months(year(n)?, first, len))
        }
        // A month alone only at the end ("from march madness" isn't one), and no season.
        [name] => {
            let (first, _) = span(name).filter(|(_, n)| *n == 1)?;
            (1, months(y - i32::from(first > m), first, 1))
        }
        _ => return None,
    };
    Some((lead + len, days))
}

/// "<n> <unit> ago": that day, or a window as wide as the unit around it.
fn ago(n: &str, unit: &str, (y, m, d): (i32, i32, i32)) -> Option<Range<i64>> {
    let n = match n {
        "a" | "an" => 1,
        _ => match NUMBERS.iter().position(|word| *word == n) {
            Some(i) => i as i32 + 1,
            None => n.parse().ok().filter(|n| (1..1000).contains(n))?,
        },
    };
    Some(match unit {
        "day" | "days" => midnight(y, m, d - n)..midnight(y, m, d - n + 1),
        "week" | "weeks" => midnight(y, m, d - 7 * n - 3)..midnight(y, m, d - 7 * n + 4),
        "month" | "months" => midnight(y, m - n, d - 15)..midnight(y, m - n, d + 16),
        "year" | "years" => midnight(y - n, m - 6, d)..midnight(y - n, m + 6, d),
        _ => return None,
    })
}

/// Local midnight starting that day; months and days out of range carry over.
fn midnight(year: i32, month: i32, day: i32) -> i64 {
    // SAFETY: `tm` is plain data, and the pointer is to a live local.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        (tm.tm_year, tm.tm_mon, tm.tm_mday) = (year - 1900, month - 1, day);
        tm.tm_isdst = -1;
        libc::mktime(&mut tm)
    }
}

/// When a file is from, for date words: the date in its name if it has a plausible one (a copy
/// or sync resets the modification time, not the name), else when it was modified.
// shortcut: EXIF and video capture dates aren't read; they are in the `info` passage's text if
// photos without a date in the name need them.
pub fn of_file(path: &Path, mtime: i64) -> i64 {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    // Nothing is from after its last change (two days of slack for time zones).
    in_name(&name, mtime.saturating_add(2 * 86_400)).unwrap_or(mtime)
}

/// The first `YYYYMMDD` or `YYYY-MM-DD` (also `_` or `.`) in `name` from 1990 to `latest`, in
/// unix seconds: noon UTC, the same day almost everywhere, except for Pixel's `PXL_` names,
/// which give the UTC time too.
fn in_name(name: &str, latest: i64) -> Option<i64> {
    let b = name.as_bytes();
    let number = |at: usize, len: usize| -> Option<u32> {
        let s = name.get(at..at + len)?;
        s.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse())?
            .ok()
    };
    let starts = (0..b.len()).filter(|&i| i == 0 || !b[i - 1].is_ascii_digit());
    starts.into_iter().find_map(|i| {
        let y = i64::from(number(i, 4)?);
        let (month, day, end) = match b.get(i + 4)? {
            sep @ (b'-' | b'_' | b'.') if b.get(i + 7) == Some(sep) => (i + 5, i + 8, i + 10),
            _ => (i + 4, i + 6, i + 8),
        };
        let (month, day) = (number(month, 2)?, number(day, 2)?);
        if y < 1990
            || day == 0
            || day > days_in_month(y, month)
            || b.get(end).is_some_and(u8::is_ascii_digit)
        {
            return None;
        }
        let clock = number(end + 1, 6)
            .filter(|_| name.starts_with("PXL_"))
            .map_or(12 * 3600, |t| {
                t / 10_000 * 3600 + t / 100 % 100 * 60 + t % 100
            });
        let at = days_from_civil(y, month, day) * 86_400 + i64::from(clock);
        (at <= latest).then_some(at)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Noon of a local day, as "now".
    fn noon(y: i32, m: i32, d: i32) -> i64 {
        midnight(y, m, d) + 12 * 3600
    }

    fn date(s: &str) -> (i32, i32, i32) {
        let mut parts = s.split('-').map(|p| p.parse().unwrap());
        let mut next = || parts.next().unwrap();
        (next(), next(), next())
    }

    /// `query` asked at noon on `today` leaves `words` and means [from, to).
    #[track_caller]
    fn means(today: &str, query: &str, words: &str, from: &str, to: &str) {
        let (y, m, d) = date(today);
        let at = |s| {
            let (y, m, d) = date(s);
            midnight(y, m, d)
        };
        let got = phrase(query, noon(y, m, d));
        assert_eq!(got, Some((at(from)..at(to), words.to_string())), "{query}");
    }

    #[test]
    fn date_phrases_mean_their_days() {
        // A Sunday.
        let now = "2026-11-29";
        let check = |query, words, from, to| means(now, query, words, from, to);
        check(
            "invoice from last spring",
            "invoice",
            "2026-03-01",
            "2026-06-01",
        );
        check("notes from yesterday", "notes", "2026-11-28", "2026-11-29");
        check("notes from today", "notes", "2026-11-29", "2026-11-30");
        check(
            "photos from March 2025",
            "photos",
            "2025-03-01",
            "2025-04-01",
        );
        check(
            "receipt from two weeks ago",
            "receipt",
            "2026-11-12",
            "2026-11-19",
        );
        check("trip in 2024", "trip", "2024-01-01", "2025-01-01");
        check(
            "Photos From MARCH, 2025 at the beach",
            "Photos at the beach",
            "2025-03-01",
            "2025-04-01",
        );
        check("call 3 days ago", "call", "2026-11-26", "2026-11-27");
        check("bill a month ago", "bill", "2026-10-14", "2026-11-14");
        check("bill 2 years ago", "bill", "2024-05-29", "2025-05-29");
        check("x from this week", "x", "2026-11-23", "2026-11-30");
        check("x from last week", "x", "2026-11-16", "2026-11-23");
        check("x from this month", "x", "2026-11-01", "2026-12-01");
        check("x from last month", "x", "2026-10-01", "2026-11-01");
        check("x from this year", "x", "2026-01-01", "2027-01-01");
        check("x during last year", "x", "2025-01-01", "2026-01-01");
        check("x from last summer", "x", "2026-06-01", "2026-09-01");
        // Fall isn't over yet, and this winter hasn't begun.
        check("x from last fall", "x", "2025-09-01", "2025-12-01");
        check("x from this autumn", "x", "2026-09-01", "2026-12-01");
        check("x from last winter", "x", "2025-12-01", "2026-03-01");
        check("x from this winter", "x", "2026-12-01", "2027-03-01");
        check("x in summer 2024", "x", "2024-06-01", "2024-09-01");
        check("x in winter 2024", "x", "2024-12-01", "2025-03-01");
        check("x from last November", "x", "2025-11-01", "2025-12-01");
        check("x from last march", "x", "2026-03-01", "2026-04-01");
        check("x from March", "x", "2026-03-01", "2026-04-01");
        check("x from December", "x", "2025-12-01", "2026-01-01");
        // Nothing but the date: the words stay, to have something to search for.
        check(
            "from last month",
            "from last month",
            "2026-10-01",
            "2026-11-01",
        );
    }

    #[test]
    fn date_phrases_cross_months_and_years() {
        let check = means;
        check(
            "2027-01-01",
            "x from yesterday",
            "x",
            "2026-12-31",
            "2027-01-01",
        );
        check(
            "2027-01-01",
            "x from last week",
            "x",
            "2026-12-21",
            "2026-12-28",
        );
        check(
            "2027-01-10",
            "x from last month",
            "x",
            "2026-12-01",
            "2027-01-01",
        );
        check(
            "2027-01-10",
            "x from last year",
            "x",
            "2026-01-01",
            "2027-01-01",
        );
        check(
            "2027-01-10",
            "x from December",
            "x",
            "2026-12-01",
            "2027-01-01",
        );
        check(
            "2027-01-10",
            "x two months ago",
            "x",
            "2026-10-26",
            "2026-11-26",
        );
        // The winter running now isn't "last winter" yet.
        check(
            "2027-01-10",
            "x from last winter",
            "x",
            "2025-12-01",
            "2026-03-01",
        );
        check(
            "2027-01-10",
            "x from this winter",
            "x",
            "2026-12-01",
            "2027-03-01",
        );
        check(
            "2027-03-01",
            "x from last winter",
            "x",
            "2026-12-01",
            "2027-03-01",
        );
        check(
            "2026-03-01",
            "x from yesterday",
            "x",
            "2026-02-28",
            "2026-03-01",
        );
        check(
            "2028-03-01",
            "x from yesterday",
            "x",
            "2028-02-29",
            "2028-03-01",
        );
    }

    #[test]
    fn words_that_only_look_like_dates_stay_words() {
        for query in [
            "spring boot tutorial",
            "march madness bracket",
            "may report",
            "yesterday lyrics",
            "lyrics to yesterday",
            "tax 2024 checklist",
            "invoice 2024",
            "photos March 2025",
            "last spring",
            "i know what you did last summer",
            "first and last month deposit",
            "how much power did we use last month",
            "two weeks notice",
            "a long time ago",
            "bug in spring",
            "highlights from march madness",
            "the may report in may report form",
            "check in today's standup",
            "notes from yesterday's call",
            "in last place",
            "story in 1984",
            "plans in 2030",
            "drive from 2024km",
            "from",
            "",
        ] {
            assert_eq!(phrase(query, noon(2026, 11, 29)), None, "{query}");
        }
    }

    #[test]
    fn a_plausible_date_in_the_name_beats_the_modification_time() {
        let copied = noon(2026, 11, 29);
        let day = |y, m, d| days_from_civil(y, m, d) * 86_400;
        let of = |name: &str| of_file(Path::new(name), copied);
        assert_eq!(of("/p/PXL_20250314_013000123.jpg"), day(2025, 3, 14) + 5400);
        for name in [
            "IMG_20250314_180000.jpg",
            "IMG-20250314-WA0003.jpg",
            "Screenshot_20250314-091500.png",
            "Screenshot From 2025-03-14 09-15-00.png",
            "notes_2025_03_14.md",
            "2025.03.14 minutes.txt",
            "scan20250314.pdf",
        ] {
            assert_eq!(of(name), day(2025, 3, 14) + 12 * 3600, "{name}");
        }
        for name in [
            "tax_2024_checklist.md",
            "budget_2025-03.csv",
            "2025-02-30.txt",
            "2025-03_14.txt",
            "serial 120250314.txt",
            "order 202503141.txt",
            "born 1985-01-02.txt",
            // Named for a day after it was last changed.
            "renewal 2027-06-01.pdf",
            "é2025.txt",
        ] {
            assert_eq!(of(name), copied, "{name}");
        }
        // Folders don't count.
        assert_eq!(of("/2025-03-14/a.jpg"), copied);
    }
}
