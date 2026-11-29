//! Inline query filters (`ext:`/`type:`, `in:`, `-ext:`/`-type:`, `-in:`, `last:`, `after:`, `before:`).

use std::ops::Range;
use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    pub exts: Vec<String>,
    pub paths: Vec<String>,
    pub not_exts: Vec<String>,
    pub not_paths: Vec<String>,
    pub after: Option<i64>,
    pub before: Option<i64>,
    /// Not a filter: files from these seconds rank higher. Plain date words (`dates`) set it.
    pub prefer: Option<Range<i64>>,
    /// Files from the `prefer` days come before all others: the date is all the query says.
    pub date_first: bool,
}

impl Filter {
    pub fn is_empty(&self) -> bool {
        self.exts.is_empty()
            && self.paths.is_empty()
            && self.not_exts.is_empty()
            && self.not_paths.is_empty()
            && self.after.is_none()
            && self.before.is_none()
    }

    /// Whether plain date words ask for this file's days (see `dates::of_file`).
    pub fn prefers(&self, path: &Path, mtime: i64) -> bool {
        let date = || crate::index::dates::of_file(path, mtime);
        self.prefer.as_ref().is_some_and(|p| p.contains(&date()))
    }

    /// What `prefer` adds to a file's score: past any meaning score when the date is all the query
    /// says, else enough to reorder near matches only.
    pub fn date_boost(&self) -> f32 {
        if self.date_first { 1.0 } else { 0.04 }
    }

    pub fn matches(&self, path: &Path, mtime: i64) -> bool {
        if !self.exts.is_empty() || !self.not_exts.is_empty() {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            if !self.exts.is_empty()
                && !ext
                    .as_ref()
                    .is_some_and(|e| self.exts.iter().any(|want| want == e))
            {
                return false;
            }
            if !self.not_exts.is_empty()
                && ext
                    .as_ref()
                    .is_some_and(|e| self.not_exts.iter().any(|bad| bad == e))
            {
                return false;
            }
        }
        if !self.paths.is_empty() || !self.not_paths.is_empty() {
            let lower = path.to_string_lossy().to_lowercase();
            if !self.paths.iter().all(|sub| lower.contains(sub.as_str())) {
                return false;
            }
            if self
                .not_paths
                .iter()
                .any(|sub| lower.contains(sub.as_str()))
            {
                return false;
            }
        }
        if let Some(after) = self.after
            && mtime < after
        {
            return false;
        }
        if let Some(before) = self.before
            && mtime >= before
        {
            return false;
        }
        true
    }
}

/// Parses recognized inline filters out of `input`, returning `(filter, remaining_words)`.
///
/// Recognized tokens (`ext:`, `type:`, `in:`, `last:`, `after:`, `before:`) are always stripped
/// from `remaining_words`—even while still incomplete—so mid-typing never pollutes FTS or
/// embeddings. Unrecognized tokens with colons (`std::io`, `12:30`, `foo:bar`) stay verbatim.
pub fn parse(input: &str, now_secs: i64) -> (Filter, String) {
    let (filter, words, _) = scan(input, now_secs);
    (filter, words)
}

/// Whether `input` contains at least one recognized filter prefix.
pub fn has_filter_syntax(input: &str) -> bool {
    scan(input, 0).2
}

fn scan(input: &str, now_secs: i64) -> (Filter, String, bool) {
    let mut filter = Filter::default();
    let mut words = Vec::new();
    let mut saw_filter = false;

    for tok in split_tokens(input) {
        if let Some((key, raw_val)) = tok.split_once(':')
            && is_filter_key(key)
        {
            saw_filter = true;
            let val = unquote(raw_val);
            apply_filter(&mut filter, key, val, now_secs);
        } else {
            words.push(tok);
        }
    }

    (filter, words.join(" "), saw_filter)
}

fn is_filter_key(key: &str) -> bool {
    if let Some(neg) = key.strip_prefix('-') {
        neg.eq_ignore_ascii_case("ext")
            || neg.eq_ignore_ascii_case("type")
            || neg.eq_ignore_ascii_case("in")
    } else {
        key.eq_ignore_ascii_case("ext")
            || key.eq_ignore_ascii_case("type")
            || key.eq_ignore_ascii_case("in")
            || key.eq_ignore_ascii_case("last")
            || key.eq_ignore_ascii_case("after")
            || key.eq_ignore_ascii_case("before")
    }
}

fn apply_filter(filter: &mut Filter, key: &str, val: &str, now_secs: i64) {
    let (neg, k) = match key.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, key),
    };
    if k.eq_ignore_ascii_case("ext") || k.eq_ignore_ascii_case("type") {
        let target = if neg {
            &mut filter.not_exts
        } else {
            &mut filter.exts
        };
        for ext in val.split(',') {
            let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
            if !ext.is_empty() && !target.contains(&ext) {
                target.push(ext);
            }
        }
    } else if k.eq_ignore_ascii_case("in") {
        let p = val.trim().to_lowercase();
        if !p.is_empty() {
            let target = if neg {
                &mut filter.not_paths
            } else {
                &mut filter.paths
            };
            if !target.contains(&p) {
                target.push(p);
            }
        }
    } else if !neg && k.eq_ignore_ascii_case("last") {
        if let Some(delta) = parse_last(val) {
            let bound = now_secs.saturating_sub(delta);
            filter.after = Some(filter.after.map_or(bound, |prev| prev.max(bound)));
        }
    } else if !neg && k.eq_ignore_ascii_case("after") {
        if let Some(ts) = parse_date(val) {
            filter.after = Some(filter.after.map_or(ts, |prev| prev.max(ts)));
        }
    } else if !neg
        && k.eq_ignore_ascii_case("before")
        && let Some(ts) = parse_date(val)
    {
        filter.before = Some(filter.before.map_or(ts, |prev| prev.min(ts)));
    }
}

fn unquote(s: &str) -> &str {
    let s = s.strip_prefix('"').unwrap_or(s);
    s.strip_suffix('"').unwrap_or(s)
}

/// Splits whitespace-delimited tokens while keeping `"..."` spans intact (including unclosed
/// trailing quotes so `in:"My No` strips cleanly while the user is still typing).
fn split_tokens(input: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && input[i..].chars().next().is_some_and(char::is_whitespace) {
            i += input[i..].chars().next().map_or(1, char::len_utf8);
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        let mut quoted = false;
        while i < bytes.len() {
            let ch = input[i..].chars().next().unwrap();
            if ch == '"' {
                quoted = !quoted;
                i += 1;
            } else if ch.is_whitespace() && !quoted {
                break;
            } else {
                i += ch.len_utf8();
            }
        }
        out.push(&input[start..i]);
    }
    out
}

pub fn is_valid_last(s: &str) -> bool {
    parse_last(s).is_some()
}

fn parse_last(s: &str) -> Option<i64> {
    let s = s.trim();
    if !s.is_ascii() || s.len() < 2 {
        return None;
    }
    let (num, unit) = s.split_at(s.len() - 1);
    let n: i64 = num.parse().ok().filter(|&n| n > 0)?;
    let mult: i64 = match unit.to_ascii_lowercase().as_str() {
        "h" => 3_600,
        "d" => 86_400,
        "w" => 7 * 86_400,
        "m" => 30 * 86_400,
        "y" => 365 * 86_400,
        _ => return None,
    };
    n.checked_mul(mult)
}

/// Parses `YYYY`, `YYYY-MM`, or `YYYY-MM-DD` as midnight UTC unix seconds.
fn parse_date(s: &str) -> Option<i64> {
    let s = s.trim();
    let parts: Vec<&str> = s.split('-').collect();
    if !(1..=3).contains(&parts.len()) {
        return None;
    }
    if parts[0].len() != 4 || !parts[0].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year: i64 = parts[0].parse().ok()?;
    let month: u32 = match parts.get(1) {
        Some(m) => {
            if !(1..=2).contains(&m.len()) || !m.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            m.parse().ok()?
        }
        None => 1,
    };
    if !(1..=12).contains(&month) {
        return None;
    }
    let day: u32 = match parts.get(2) {
        Some(d) => {
            if !(1..=2).contains(&d.len()) || !d.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            d.parse().ok()?
        }
        None => 1,
    };
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400)
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub(crate) fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(y) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 (Howard Hinnant's civil-from-days inverse).
pub(crate) fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(m);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_filters_quotes_and_preserves_non_filter_colons() {
        let now = 1_700_000_000;
        let (f, words) = parse(
            r#"invoice ext:.PDF,MD in:"My Notes" last:7d std::io 12:30 foo:bar"#,
            now,
        );
        assert_eq!(f.exts, ["pdf", "md"]);
        assert_eq!(f.paths, ["my notes"]);
        assert_eq!(f.after, Some(now - 7 * 86_400));
        assert_eq!(f.before, None);
        assert_eq!(words, "invoice std::io 12:30 foo:bar");
        assert!(has_filter_syntax("in:docs"));
        assert!(!has_filter_syntax("std::io 12:30"));
    }

    #[test]
    fn incomplete_filter_tokens_are_stripped_and_ignored() {
        let (f, words) = parse(r#"budget ext: last:7 after:2025- in:""#, 1_700_000_000);
        assert!(f.is_empty());
        assert_eq!(words, "budget");
        assert!(has_filter_syntax("budget ext:"));

        let (f, words) = parse(r#"budget in:"My No"#, 1_700_000_000);
        assert_eq!(f.paths, ["my no"]);
        assert_eq!(words, "budget");
    }

    #[test]
    fn dates_and_leap_years_validate_cleanly() {
        assert_eq!(parse_date("1970-01-01"), Some(0));
        assert_eq!(parse_date("2024"), parse_date("2024-01-01"));
        assert_eq!(parse_date("2024-03"), parse_date("2024-03-01"));
        assert!(parse_date("2024-02-29").is_some());
        assert!(parse_date("2000-02-29").is_some());
        assert_eq!(parse_date("1900-02-29"), None);
        assert_eq!(parse_date("2025-02-29"), None);
        assert_eq!(parse_date("2025-13-01"), None);
        assert_eq!(parse_date("2025-04-31"), None);

        let (f, words) = parse("after:2024-01-01 before:2025 type:rs", 0);
        assert_eq!(words, "");
        assert_eq!(f.exts, ["rs"]);
        assert_eq!(f.after, parse_date("2024-01-01"));
        assert_eq!(f.before, parse_date("2025-01-01"));
    }

    #[test]
    fn matches_exts_paths_and_mtime_bounds() {
        let now = 1_700_000_000;
        let (f, _) = parse(
            "ext:pdf,md in:docs/2025 after:2023-01-01 before:2025-01-01",
            now,
        );
        let d_2023_06 = parse_date("2023-06-01").unwrap();
        let d_2025_01 = parse_date("2025-01-01").unwrap();

        assert!(f.matches(Path::new("/home/u/Docs/2025/Report.PDF"), d_2023_06));
        assert!(!f.matches(Path::new("/home/u/Docs/2025/Report.txt"), d_2023_06));
        assert!(!f.matches(Path::new("/home/u/Other/Report.pdf"), d_2023_06));
        // `before` is exclusive, `after` is inclusive.
        assert!(f.matches(
            Path::new("/home/u/Docs/2025/a.md"),
            parse_date("2023-01-01").unwrap()
        ));
        assert!(!f.matches(Path::new("/home/u/Docs/2025/a.md"), d_2025_01));
    }

    #[test]
    fn negative_filters_exclude_extensions_and_paths_without_polluting_words() {
        let (f, words) = parse(
            r#"invoice -EXT:.csv,tmp -type:bak -in:"My Archive" -foo:bar -last:7d"#,
            1_000,
        );
        assert_eq!(f.not_exts, ["csv", "tmp", "bak"]);
        assert_eq!(f.not_paths, ["my archive"]);
        assert_eq!(words, "invoice -foo:bar -last:7d");
        assert!(has_filter_syntax("invoice -ext:"));
        assert!(!has_filter_syntax("invoice -foo:bar"));

        assert!(f.matches(Path::new("/home/u/Invoices/a.pdf"), 10));
        assert!(f.matches(Path::new("/home/u/Invoices/README"), 10));
        assert!(!f.matches(Path::new("/home/u/Invoices/a.csv"), 10));
        assert!(!f.matches(Path::new("/home/u/My Archive/a.pdf"), 10));

        // Combined positive and negative filters.
        let (combo, _) = parse("ext:pdf,csv -ext:csv in:docs -in:archive", 0);
        assert!(combo.matches(Path::new("/docs/new.pdf"), 0));
        assert!(!combo.matches(Path::new("/docs/table.csv"), 0));
        assert!(!combo.matches(Path::new("/docs/archive/old.pdf"), 0));

        // Incomplete negative filters still strip cleanly.
        let (incomplete, words) = parse("budget -ext: -in:\"Ar", 0);
        assert_eq!(words, "budget");
        assert_eq!(incomplete.not_paths, ["ar"]);
        assert!(incomplete.not_exts.is_empty());

        assert!(is_valid_last("7d"));
        assert!(!is_valid_last("7"));
    }
}
