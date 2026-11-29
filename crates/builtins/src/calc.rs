//! Built-in calculator, base converter, and unit converter backed by `fend-core`.

use std::borrow::Cow;
use std::time::{Duration, Instant};

use fend_core::SpanKind;
use where_gemma_plugin::{Action, Item, Preview, Provider, SecondaryAction};

/// Hard wall-clock cap per evaluation so pathological inputs never stall the UI thread.
const TIMEOUT: Duration = Duration::from_millis(10);
const MAX_RESULT_LEN: usize = 80;

pub struct Calculator;

impl Provider for Calculator {
    fn id(&self) -> &str {
        "calc"
    }

    fn name(&self) -> &str {
        "Calculator"
    }

    fn prefixes(&self) -> Vec<&str> {
        vec!["=", ":calc"]
    }

    fn query(&self, query: &str, scoped: bool) -> Vec<Item> {
        let Some((answer, detail, raw)) = evaluate(query, scoped) else {
            return Vec::new();
        };
        vec![Item {
            id: "result".into(),
            title: answer.clone(),
            subtitle: detail.clone(),
            icon: "calculator".into(),
            verb: "Copy".into(),
            priority: 100,
            preview: Some(Preview::Hero {
                value: answer.clone(),
                detail,
            }),
            action: Action::Copy {
                text: answer.clone(),
            },
            secondary: Some(SecondaryAction {
                verb: "Copy equation".into(),
                action: Action::Copy {
                    text: format!("{raw} = {answer}"),
                },
            }),
            extra_actions: Vec::new(),
        }]
    }
}

struct Timeout(Instant);

impl fend_core::Interrupt for Timeout {
    fn should_interrupt(&self) -> bool {
        Instant::now() >= self.0
    }
}

/// Evaluates `input` and returns `(answer, detail, normalized_expr)`.
pub fn evaluate(input: &str, scoped: bool) -> Option<(String, String, String)> {
    let raw = input.trim();
    if raw.is_empty() {
        return None;
    }
    if !scoped && (!raw.bytes().any(|b| b.is_ascii_digit()) || looks_like_date(raw)) {
        return None;
    }

    // `fend-core` echoes bare `0x...`/`0b...`/`0o...` literals back unchanged unless asked for decimal.
    let expr = if is_bare_radix(raw) {
        Cow::Owned(format!("{raw} to decimal"))
    } else {
        Cow::Borrowed(raw)
    };

    let mut ctx = fend_core::Context::new();
    ctx.disable_rng();
    let res =
        fend_core::evaluate_with_interrupt(&expr, &mut ctx, &Timeout(Instant::now() + TIMEOUT))
            .ok()?;

    if res.output_is_empty() || !is_numeric_output(&res) {
        return None;
    }

    let main = res.get_main_result().trim();
    if main.is_empty()
        || main.len() > MAX_RESULT_LEN
        || main.bytes().any(|b| b < b' ')
        || main.contains("NaN")
        || main.contains("Infinity")
    {
        return None;
    }

    let (approx, clean) = match main.strip_prefix("approx. ") {
        Some(s) => (true, s),
        None => (false, main),
    };
    if !scoped && normalize(clean) == normalize(raw) {
        return None;
    }

    let detail = if approx {
        format!("≈ {raw}")
    } else {
        raw.to_string()
    };
    Some((clean.to_string(), detail, raw.to_string()))
}

fn is_numeric_output(res: &fend_core::FendResult) -> bool {
    let mut has_number = false;
    for span in res.get_main_result_spans() {
        match span.kind() {
            SpanKind::Number => has_number = true,
            SpanKind::Ident | SpanKind::Whitespace => {}
            _ => return false,
        }
    }
    has_number
}

fn is_bare_radix(s: &str) -> bool {
    let s = s.strip_prefix(['+', '-']).unwrap_or(s);
    let (radix, rest) = if let Some(r) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        (16, r)
    } else if let Some(r) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
        (2, r)
    } else if let Some(r) = s.strip_prefix("0o").or_else(|| s.strip_prefix("0O")) {
        (8, r)
    } else {
        return false;
    };
    let mut has_digit = false;
    for b in rest.bytes() {
        if b == b'_' {
            continue;
        }
        if !char::from(b).is_digit(radix) {
            return false;
        }
        has_digit = true;
    }
    has_digit
}

fn looks_like_date(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 3
        && parts[0].len() == 4
        && parts[0].bytes().all(|b| b.is_ascii_digit())
        && (1..=2).contains(&parts[1].len())
        && parts[1].bytes().all(|b| b.is_ascii_digit())
        && (1..=2).contains(&parts[2].len())
        && parts[2].bytes().all(|b| b.is_ascii_digit())
}

fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, ',' | '_' | '°'))
        .flat_map(char::to_lowercase)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ans(q: &str, scoped: bool) -> Option<String> {
        evaluate(q, scoped).map(|(a, ..)| a)
    }

    #[test]
    fn arithmetic_precedence_and_float_cleanup() {
        assert_eq!(ans("1280 * 1.75", false).as_deref(), Some("2240"));
        assert_eq!(ans("1,280 * 1.75", false).as_deref(), Some("2240"));
        assert_eq!(ans("1_000_000 / 8", false).as_deref(), Some("125000"));
        assert_eq!(ans("0.1 + 0.2", false).as_deref(), Some("0.3"));
        assert_eq!(ans("2 + 3 * 4", false).as_deref(), Some("14"));
        assert_eq!(ans("(2 + 3) * 4", false).as_deref(), Some("20"));
        assert_eq!(ans("2^3^2", false).as_deref(), Some("512"));
        assert_eq!(ans("2(3 + 4)", false).as_deref(), Some("14"));
        assert_eq!(ans("10 mod 3", false).as_deref(), Some("1"));
        assert_eq!(ans("sqrt(144)", false).as_deref(), Some("12"));

        let (answer, detail, raw) = evaluate("2pi", false).unwrap();
        assert!(
            !answer.starts_with("approx. "),
            "unexpected prefix: {answer}"
        );
        assert!(answer.starts_with("6.283185307"));
        assert_eq!(detail, "≈ 2pi");
        assert_eq!(raw, "2pi");

        assert_eq!(ans("1 / 0", false), None);
    }

    #[test]
    fn percentages_and_bases() {
        assert_eq!(ans("18% of 240", false).as_deref(), Some("43.2"));
        assert_eq!(ans("0x1a00", false).as_deref(), Some("6656"));
        assert_eq!(ans("-0x10", false).as_deref(), Some("-16"));
        assert_eq!(ans("0b1010_0101", false).as_deref(), Some("165"));
        assert_eq!(ans("0o755", false).as_deref(), Some("493"));
        assert_eq!(ans("255 to hex", false).as_deref(), Some("ff"));
        assert_eq!(ans("0xff to bin", false).as_deref(), Some("11111111"));
        assert_eq!(ans("0x10 in dec", false).as_deref(), Some("16"));
    }

    #[test]
    fn unit_conversions() {
        assert_eq!(ans("42 lb to kg", false).as_deref(), Some("19.05087954 kg"));
        assert_eq!(ans("72 F to C", false).as_deref(), Some("22.2222222222 °C"));
        assert_eq!(ans("-40 °C to °F", false).as_deref(), Some("-40 °F"));
        assert_eq!(ans("12 inches to cm", false).as_deref(), Some("30.48 cm"));
        assert_eq!(ans("25.4 mm in inches", false).as_deref(), Some("1 inch"));
        assert_eq!(ans("1 GiB to MiB", false).as_deref(), Some("1024 MiB"));
        assert_eq!(ans("1.5 h to min", false).as_deref(), Some("90 mins"));
        assert_eq!(ans("6 foot 4 in cm", false).as_deref(), Some("193.04 cm"));
        assert_eq!(ans("10 kg to km", false), None);
    }

    #[test]
    fn unscoped_rejects_plain_numbers_quantities_dates_and_words() {
        for q in [
            "2025",
            "-5",
            "1,000",
            "1_000",
            "10kg",
            "3d",
            "3pm",
            "4C",
            "100%",
            "pi",
            "e",
            "c",
            "true",
            "today",
            "version",
            "trans",
            "earth",
            "2025-04-02",
            "tax 2024",
            "meeting at 3pm",
        ] {
            assert_eq!(ans(q, false), None, "{q}");
        }
    }

    #[test]
    fn scoped_non_values_and_timeout_guards() {
        assert!(ans("pi", true).unwrap().starts_with("3.141592653"));
        assert_eq!(ans("2025-04-02", true).as_deref(), Some("2019"));
        assert_eq!(ans("2025", true).as_deref(), Some("2025"));

        for non_value in ["sin", "sqrt", "hex", "exact"] {
            assert_eq!(ans(non_value, true), None, "{non_value}");
        }

        let start = Instant::now();
        assert_eq!(ans("9^9^9", true), None);
        assert_eq!(ans("100000!", true), None);
        assert!(
            start.elapsed() < Duration::from_millis(250),
            "timeout took too long: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn query_item_keeps_clean_copy_and_equation() {
        let items = Calculator.query("2pi", false);
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert!(!item.title.starts_with("approx. "));
        assert_eq!(item.subtitle, "≈ 2pi");
        assert_eq!(
            item.preview,
            Some(Preview::Hero {
                value: item.title.clone(),
                detail: "≈ 2pi".into(),
            })
        );
        assert_eq!(
            item.action,
            Action::Copy {
                text: item.title.clone(),
            }
        );
        assert_eq!(
            item.secondary,
            Some(SecondaryAction {
                verb: "Copy equation".into(),
                action: Action::Copy {
                    text: format!("2pi = {}", item.title),
                },
            })
        );
    }
}
