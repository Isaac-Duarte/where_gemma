//! Built-in calculator, base converter, and everyday unit converter.

use where_gemma_plugin::{Action, Item, Preview, Provider, SecondaryAction};

pub struct Calculator;

impl Provider for Calculator {
    fn id(&self) -> &str {
        "calc"
    }

    fn name(&self) -> &str {
        "Calculator"
    }

    fn prefixes(&self) -> &[&str] {
        &["=", "calc:"]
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
        }]
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Num(f64),
    Radix(f64),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    LParen,
    RParen,
    Comma,
}

#[derive(Clone, Copy)]
struct Eval {
    val: f64,
    is_percent: bool,
    percent_raw: f64,
    meaningful: bool,
}

impl Eval {
    fn plain(val: f64, meaningful: bool) -> Self {
        Self {
            val,
            is_percent: false,
            percent_raw: 0.0,
            meaningful,
        }
    }
}

/// Evaluates `input` and returns `(answer, detail, normalized_expr)`.
pub fn evaluate(input: &str, scoped: bool) -> Option<(String, String, String)> {
    let raw = input.trim();
    if raw.is_empty() {
        return None;
    }
    if !scoped && looks_like_date(raw) {
        return None;
    }
    let tokens = tokenize(raw)?;
    if tokens.is_empty() {
        return None;
    }

    // 1. `<expr> to|in hex|bin|oct|dec`
    if tokens.len() >= 3
        && let (Some(kw), Some(base)) = (
            ident(&tokens[tokens.len() - 2]).filter(|w| is_conv_kw(w)),
            ident(&tokens[tokens.len() - 1]).and_then(Radix::parse),
        )
    {
        let _ = kw;
        let expr_toks = &tokens[..tokens.len() - 2];
        let val = parse_full(expr_toks)?;
        let answer = base.format(val.val)?;
        let detail = format!("{} -> {}", format_number(val.val)?, base.label());
        return Some((answer, detail, raw.to_string()));
    }

    // 2. `<expr> <from> to|in <to>`
    if tokens.len() >= 4
        && let (Some(from), true, Some(to)) = (
            ident(&tokens[tokens.len() - 3]).and_then(Unit::parse),
            ident(&tokens[tokens.len() - 2]).is_some_and(is_conv_kw),
            ident(&tokens[tokens.len() - 1]).and_then(Unit::parse),
        )
    {
        if from.kind() != to.kind() {
            return None;
        }
        let expr_toks = &tokens[..tokens.len() - 3];
        let val = parse_full(expr_toks)?;
        let converted = convert(val.val, from, to)?;
        let num = format_number(converted)?;
        let answer = if to.space_before_label() {
            format!("{num} {}", to.label())
        } else {
            format!("{num}{}", to.label())
        };
        let src_num = format_number(val.val)?;
        let detail = format!("{src_num} {} -> {}", from.label(), to.label());
        return Some((answer, detail, raw.to_string()));
    }

    // 3. Arithmetic expression.
    let res = parse_full(&tokens)?;
    if !scoped && !res.meaningful {
        return None;
    }
    let answer = format_number(res.val)?;
    Some((answer, raw.to_string(), raw.to_string()))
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

fn is_conv_kw(w: &str) -> bool {
    w == "to" || w == "in"
}

fn ident(t: &Tok) -> Option<&str> {
    match t {
        Tok::Ident(s) => Some(s.as_str()),
        _ => None,
    }
}

fn tokenize(s: &str) -> Option<Vec<Tok>> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let ch = s[i..].chars().next()?;
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if ch == '°' {
            i += ch.len_utf8();
            if i < bytes.len() && matches!(bytes[i], b'c' | b'C' | b'f' | b'F') {
                let unit = match bytes[i] {
                    b'c' | b'C' => "c",
                    _ => "f",
                };
                out.push(Tok::Ident(unit.into()));
                i += 1;
                continue;
            }
            return None;
        }
        if bytes[i] == b'0'
            && i + 2 < bytes.len()
            && matches!(bytes[i + 1], b'x' | b'X' | b'b' | b'B' | b'o' | b'O')
        {
            let radix = match bytes[i + 1] {
                b'x' | b'X' => 16,
                b'b' | b'B' => 2,
                _ => 8,
            };
            i += 2;
            let start = i;
            let mut clean = String::new();
            while i < bytes.len() {
                let b = bytes[i];
                if b == b'_' {
                    i += 1;
                    continue;
                }
                if char::from(b).is_digit(radix) {
                    clean.push(char::from(b));
                    i += 1;
                } else if char::from(b).is_ascii_alphanumeric() {
                    return None;
                } else {
                    break;
                }
            }
            if i == start || clean.is_empty() {
                return None;
            }
            let val = u64::from_str_radix(&clean, radix).ok()? as f64;
            out.push(Tok::Radix(val));
            continue;
        }
        if bytes[i].is_ascii_digit()
            || (bytes[i] == b'.' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit())
        {
            let mut clean = String::new();
            let mut seen_dot = false;
            if bytes[i] == b'.' {
                clean.push('.');
                seen_dot = true;
                i += 1;
            }
            let mut group_len = 0usize;
            while i < bytes.len() {
                let b = bytes[i];
                if b.is_ascii_digit() {
                    clean.push(char::from(b));
                    group_len += 1;
                    i += 1;
                } else if b == b'_' {
                    i += 1;
                } else if b == b','
                    && !seen_dot
                    && (1..=3).contains(&group_len)
                    && i + 3 < bytes.len()
                    && bytes[i + 1..i + 4].iter().all(u8::is_ascii_digit)
                    && !bytes.get(i + 4).is_some_and(u8::is_ascii_digit)
                {
                    group_len = 0;
                    i += 1;
                } else if b == b'.' && !seen_dot {
                    seen_dot = true;
                    clean.push('.');
                    i += 1;
                } else {
                    break;
                }
            }
            // Optional scientific exponent (`e+6`, `E-3`) when followed by digits.
            if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                let mut j = i + 1;
                if j < bytes.len() && matches!(bytes[j], b'+' | b'-') {
                    j += 1;
                }
                if j < bytes.len() && bytes[j].is_ascii_digit() {
                    clean.push_str(&s[i..j]);
                    i = j;
                    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                        if bytes[i] != b'_' {
                            clean.push(char::from(bytes[i]));
                        }
                        i += 1;
                    }
                }
            }
            let val: f64 = clean.parse().ok()?;
            out.push(Tok::Num(val));
            continue;
        }
        if bytes[i].is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(Tok::Ident(s[start..i].to_ascii_lowercase()));
            continue;
        }
        let tok = match bytes[i] {
            b'+' => Tok::Plus,
            b'-' => Tok::Minus,
            b'*' => Tok::Star,
            b'/' => Tok::Slash,
            b'%' => Tok::Percent,
            b'^' => Tok::Caret,
            b'(' => Tok::LParen,
            b')' => Tok::RParen,
            b',' => Tok::Comma,
            _ => return None,
        };
        out.push(tok);
        i += 1;
    }
    Some(out)
}

fn parse_full(tokens: &[Tok]) -> Option<Eval> {
    if tokens.is_empty() {
        return None;
    }
    let mut p = Parser { tokens, pos: 0 };
    let val = p.parse_add()?;
    (p.pos == tokens.len() && val.val.is_finite()).then_some(val)
}

struct Parser<'a> {
    tokens: &'a [Tok],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Tok> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&'a Tok> {
        let t = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(t)
    }

    fn parse_add(&mut self) -> Option<Eval> {
        let mut lhs = self.parse_mul()?;
        while let Some(op) = self.peek().cloned() {
            match op {
                Tok::Plus | Tok::Minus => {
                    self.pos += 1;
                    let rhs = self.parse_mul()?;
                    let val = match (op, !lhs.is_percent && rhs.is_percent) {
                        (Tok::Plus, true) => lhs.val * (1.0 + rhs.percent_raw / 100.0),
                        (Tok::Minus, true) => lhs.val * (1.0 - rhs.percent_raw / 100.0),
                        (Tok::Plus, false) => lhs.val + rhs.val,
                        (Tok::Minus, false) => lhs.val - rhs.val,
                        _ => unreachable!(),
                    };
                    lhs = Eval::plain(val, true);
                }
                _ => break,
            }
        }
        Some(lhs)
    }

    fn starts_implicit_factor(&self) -> bool {
        matches!(self.peek(), Some(Tok::LParen | Tok::Ident(_)))
    }

    fn starts_factor(&self) -> bool {
        matches!(
            self.peek(),
            Some(Tok::Num(_) | Tok::Radix(_) | Tok::LParen | Tok::Ident(_))
        )
    }

    fn parse_mul(&mut self) -> Option<Eval> {
        let mut lhs = self.parse_unary()?;
        loop {
            match self.peek().cloned() {
                Some(Tok::Star) => {
                    self.pos += 1;
                    let rhs = self.parse_unary()?;
                    lhs = Eval::plain(lhs.val * rhs.val, true);
                }
                Some(Tok::Slash) => {
                    self.pos += 1;
                    let rhs = self.parse_unary()?;
                    if rhs.val == 0.0 {
                        return None;
                    }
                    lhs = Eval::plain(lhs.val / rhs.val, true);
                }
                Some(Tok::Percent) => {
                    self.pos += 1;
                    let rhs = self.parse_unary()?;
                    if rhs.val == 0.0 {
                        return None;
                    }
                    lhs = Eval::plain(lhs.val % rhs.val, true);
                }
                _ if self.starts_implicit_factor() => {
                    let rhs = self.parse_unary()?;
                    lhs = Eval::plain(lhs.val * rhs.val, true);
                }
                _ => break,
            }
        }
        Some(lhs)
    }

    fn parse_unary(&mut self) -> Option<Eval> {
        match self.peek() {
            Some(Tok::Plus) => {
                self.pos += 1;
                self.parse_unary()
            }
            Some(Tok::Minus) => {
                self.pos += 1;
                let inner = self.parse_unary()?;
                Some(Eval {
                    val: -inner.val,
                    is_percent: inner.is_percent,
                    percent_raw: -inner.percent_raw,
                    // A standalone negative integer like `-5` isn't a calculation when unscoped.
                    meaningful: inner.meaningful,
                })
            }
            _ => self.parse_power(),
        }
    }

    fn parse_power(&mut self) -> Option<Eval> {
        let base = self.parse_postfix()?;
        if matches!(self.peek(), Some(Tok::Caret)) {
            self.pos += 1;
            let exp = self.parse_unary()?;
            return Some(Eval::plain(base.val.powf(exp.val), true));
        }
        Some(base)
    }

    fn parse_postfix(&mut self) -> Option<Eval> {
        let mut expr = self.parse_primary()?;
        if matches!(self.peek(), Some(Tok::Percent)) {
            let after = self.tokens.get(self.pos + 1);
            if matches!(after, Some(Tok::Ident(w)) if w == "of") {
                self.pos += 2;
                let target = self.parse_mul()?;
                return Some(Eval::plain((expr.val / 100.0) * target.val, true));
            }
            // Only treat `%` as binary modulo when an operand follows directly.
            let next_is_factor = Parser {
                tokens: self.tokens,
                pos: self.pos + 1,
            }
            .starts_factor();
            if !next_is_factor {
                self.pos += 1;
                expr = Eval {
                    val: expr.val / 100.0,
                    is_percent: true,
                    percent_raw: expr.val,
                    meaningful: true,
                };
            }
        }
        Some(expr)
    }

    fn parse_primary(&mut self) -> Option<Eval> {
        match self.next()?.clone() {
            Tok::Num(v) => Some(Eval::plain(v, false)),
            Tok::Radix(v) => Some(Eval::plain(v, true)),
            Tok::LParen => {
                let inner = self.parse_add()?;
                matches!(self.next(), Some(Tok::RParen)).then_some(inner)
            }
            Tok::Ident(name) => {
                if matches!(self.peek(), Some(Tok::LParen)) {
                    self.pos += 1;
                    let mut args = vec![self.parse_add()?.val];
                    while matches!(self.peek(), Some(Tok::Comma)) {
                        self.pos += 1;
                        args.push(self.parse_add()?.val);
                    }
                    if !matches!(self.next(), Some(Tok::RParen)) {
                        return None;
                    }
                    let val = apply_func(&name, &args)?;
                    Some(Eval::plain(val, true))
                } else {
                    let val = match name.as_str() {
                        "pi" => std::f64::consts::PI,
                        "tau" => std::f64::consts::TAU,
                        "e" => std::f64::consts::E,
                        _ => return None,
                    };
                    Some(Eval::plain(val, false))
                }
            }
            _ => None,
        }
    }
}

fn apply_func(name: &str, args: &[f64]) -> Option<f64> {
    let res = match (name, args) {
        ("sqrt", [x]) if *x >= 0.0 => x.sqrt(),
        ("abs", [x]) => x.abs(),
        ("sin", [x]) => x.sin(),
        ("cos", [x]) => x.cos(),
        ("tan", [x]) => x.tan(),
        ("ln", [x]) if *x > 0.0 => x.ln(),
        ("log10", [x]) if *x > 0.0 => x.log10(),
        ("log2", [x]) if *x > 0.0 => x.log2(),
        ("floor", [x]) => x.floor(),
        ("ceil", [x]) => x.ceil(),
        ("round", [x]) => x.round(),
        ("min", xs) if !xs.is_empty() => xs.iter().copied().fold(f64::INFINITY, f64::min),
        ("max", xs) if !xs.is_empty() => xs.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        _ => return None,
    };
    res.is_finite().then_some(res)
}

#[derive(Clone, Copy)]
enum Radix {
    Hex,
    Bin,
    Oct,
    Dec,
}

impl Radix {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "hex" => Some(Self::Hex),
            "bin" => Some(Self::Bin),
            "oct" => Some(Self::Oct),
            "dec" => Some(Self::Dec),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Hex => "hex",
            Self::Bin => "bin",
            Self::Oct => "oct",
            Self::Dec => "dec",
        }
    }

    fn format(self, v: f64) -> Option<String> {
        if matches!(self, Self::Dec) {
            return format_number(v);
        }
        if !v.is_finite() || v.fract() != 0.0 || v.abs() > i64::MAX as f64 {
            return None;
        }
        let n = v as i64;
        let sign = if n < 0 { "-" } else { "" };
        let mag = n.unsigned_abs();
        Some(match self {
            Self::Hex => format!("{sign}0x{mag:x}"),
            Self::Bin => format!("{sign}0b{mag:b}"),
            Self::Oct => format!("{sign}0o{mag:o}"),
            Self::Dec => unreachable!(),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Length,
    Mass,
    Temp,
    Data,
    Time,
}

#[derive(Clone, Copy)]
enum Unit {
    // Length (factor in meters)
    Mm,
    Cm,
    M,
    Km,
    In,
    Ft,
    Yd,
    Mi,
    // Mass (factor in grams)
    Mg,
    G,
    Kg,
    Oz,
    Lb,
    // Temperature
    C,
    F,
    K,
    // Data (factor in bytes)
    B,
    Kb,
    Mb,
    Gb,
    Tb,
    Kib,
    Mib,
    Gib,
    Tib,
    // Time (factor in seconds)
    Ms,
    S,
    Min,
    H,
    D,
}

impl Unit {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "mm" => Self::Mm,
            "cm" => Self::Cm,
            "m" | "meter" | "meters" => Self::M,
            "km" => Self::Km,
            "in" | "inch" | "inches" => Self::In,
            "ft" | "foot" | "feet" => Self::Ft,
            "yd" | "yard" | "yards" => Self::Yd,
            "mi" | "mile" | "miles" => Self::Mi,
            "mg" => Self::Mg,
            "g" | "gram" | "grams" => Self::G,
            "kg" => Self::Kg,
            "oz" | "ounce" | "ounces" => Self::Oz,
            "lb" | "lbs" | "pound" | "pounds" => Self::Lb,
            "c" | "celsius" => Self::C,
            "f" | "fahrenheit" => Self::F,
            "k" | "kelvin" => Self::K,
            "b" | "byte" | "bytes" => Self::B,
            "kb" => Self::Kb,
            "mb" => Self::Mb,
            "gb" => Self::Gb,
            "tb" => Self::Tb,
            "kib" => Self::Kib,
            "mib" => Self::Mib,
            "gib" => Self::Gib,
            "tib" => Self::Tib,
            "ms" => Self::Ms,
            "s" | "sec" | "secs" | "second" | "seconds" => Self::S,
            "min" | "mins" | "minute" | "minutes" => Self::Min,
            "h" | "hr" | "hrs" | "hour" | "hours" => Self::H,
            "d" | "day" | "days" => Self::D,
            _ => return None,
        })
    }

    fn kind(self) -> Kind {
        match self {
            Self::Mm
            | Self::Cm
            | Self::M
            | Self::Km
            | Self::In
            | Self::Ft
            | Self::Yd
            | Self::Mi => Kind::Length,
            Self::Mg | Self::G | Self::Kg | Self::Oz | Self::Lb => Kind::Mass,
            Self::C | Self::F | Self::K => Kind::Temp,
            Self::B
            | Self::Kb
            | Self::Mb
            | Self::Gb
            | Self::Tb
            | Self::Kib
            | Self::Mib
            | Self::Gib
            | Self::Tib => Kind::Data,
            Self::Ms | Self::S | Self::Min | Self::H | Self::D => Kind::Time,
        }
    }

    fn factor(self) -> f64 {
        match self {
            Self::Mm => 0.001,
            Self::Cm => 0.01,
            Self::M => 1.0,
            Self::Km => 1000.0,
            Self::In => 0.0254,
            Self::Ft => 0.3048,
            Self::Yd => 0.9144,
            Self::Mi => 1609.344,
            Self::Mg => 0.001,
            Self::G => 1.0,
            Self::Kg => 1000.0,
            Self::Oz => 28.349_523_125,
            Self::Lb => 453.592_37,
            Self::B => 1.0,
            Self::Kb => 1e3,
            Self::Mb => 1e6,
            Self::Gb => 1e9,
            Self::Tb => 1e12,
            Self::Kib => 1024.0,
            Self::Mib => 1024.0 * 1024.0,
            Self::Gib => 1024.0 * 1024.0 * 1024.0,
            Self::Tib => 1024.0 * 1024.0 * 1024.0 * 1024.0,
            Self::Ms => 0.001,
            Self::S => 1.0,
            Self::Min => 60.0,
            Self::H => 3600.0,
            Self::D => 86_400.0,
            Self::C | Self::F | Self::K => 1.0,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Mm => "mm",
            Self::Cm => "cm",
            Self::M => "m",
            Self::Km => "km",
            Self::In => "in",
            Self::Ft => "ft",
            Self::Yd => "yd",
            Self::Mi => "mi",
            Self::Mg => "mg",
            Self::G => "g",
            Self::Kg => "kg",
            Self::Oz => "oz",
            Self::Lb => "lb",
            Self::C => "°C",
            Self::F => "°F",
            Self::K => "K",
            Self::B => "B",
            Self::Kb => "KB",
            Self::Mb => "MB",
            Self::Gb => "GB",
            Self::Tb => "TB",
            Self::Kib => "KiB",
            Self::Mib => "MiB",
            Self::Gib => "GiB",
            Self::Tib => "TiB",
            Self::Ms => "ms",
            Self::S => "s",
            Self::Min => "min",
            Self::H => "h",
            Self::D => "d",
        }
    }

    fn space_before_label(self) -> bool {
        let _ = self;
        true
    }
}

fn convert(val: f64, from: Unit, to: Unit) -> Option<f64> {
    if from.kind() != to.kind() {
        return None;
    }
    let out = if from.kind() == Kind::Temp {
        let kelvin = match from {
            Unit::C => val + 273.15,
            Unit::F => (val - 32.0) * 5.0 / 9.0 + 273.15,
            Unit::K => val,
            _ => return None,
        };
        match to {
            Unit::C => kelvin - 273.15,
            Unit::F => (kelvin - 273.15) * 9.0 / 5.0 + 32.0,
            Unit::K => kelvin,
            _ => return None,
        }
    } else {
        val * from.factor() / to.factor()
    };
    out.is_finite().then_some(out)
}

fn format_number(v: f64) -> Option<String> {
    if !v.is_finite() {
        return None;
    }
    let v = if v == 0.0 || v.abs() < 1e-15 { 0.0 } else { v };
    if v == 0.0 {
        return Some("0".into());
    }
    if v.abs() >= 1e15 || v.abs() < 1e-9 {
        let s = format!("{v:.11e}");
        if let Some((mant, exp)) = s.split_once('e') {
            let mant = trim_decimal(mant);
            return Some(format!("{mant}e{exp}"));
        }
        return Some(s);
    }
    let mag = v.abs().log10().floor() as isize;
    let decimals = (11 - mag).clamp(0, 12) as usize;
    let raw = format!("{v:.decimals$}");
    Some(trim_decimal(&raw))
}

fn trim_decimal(s: &str) -> String {
    if !s.contains('.') {
        return s.to_string();
    }
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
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
        assert_eq!(ans("10 % 3", false).as_deref(), Some("1"));
        assert_eq!(
            ans("sqrt(144) + min(9, 4, 7)", false).as_deref(),
            Some("16")
        );
        assert_eq!(ans("2pi", false).as_deref(), Some("6.28318530718"));
        assert_eq!(ans("1 / 0", false), None);
    }

    #[test]
    fn percentages_and_bases() {
        assert_eq!(ans("18% of 240", false).as_deref(), Some("43.2"));
        assert_eq!(ans("200 + 15%", false).as_deref(), Some("230"));
        assert_eq!(ans("200 - 15%", false).as_deref(), Some("170"));
        assert_eq!(ans("0x1a00", false).as_deref(), Some("6656"));
        assert_eq!(ans("0b1010_0101", false).as_deref(), Some("165"));
        assert_eq!(ans("255 to hex", false).as_deref(), Some("0xff"));
        assert_eq!(ans("0xff to bin", false).as_deref(), Some("0b11111111"));
        assert_eq!(ans("0x10 in dec", false).as_deref(), Some("16"));
    }

    #[test]
    fn unit_conversions() {
        assert_eq!(ans("42 lb to kg", false).as_deref(), Some("19.05087954 kg"));
        assert_eq!(ans("72 f to c", false).as_deref(), Some("22.2222222222 °C"));
        assert_eq!(ans("-40 °C to °F", false).as_deref(), Some("-40 °F"));
        assert_eq!(ans("12 in to cm", false).as_deref(), Some("30.48 cm"));
        assert_eq!(ans("25.4 mm in in", false).as_deref(), Some("1 in"));
        assert_eq!(ans("1 gib to mib", false).as_deref(), Some("1024 MiB"));
        assert_eq!(ans("1.5 h to min", false).as_deref(), Some("90 min"));
        assert_eq!(ans("10 kg to km", false), None);
    }

    #[test]
    fn unscoped_rejects_plain_numbers_dates_and_words() {
        assert_eq!(ans("2025", false), None);
        assert_eq!(ans("-5", false), None);
        assert_eq!(ans("pi", false), None);
        assert_eq!(ans("2025-04-02", false), None);
        assert_eq!(ans("tax 2024", false), None);
        assert_eq!(ans("meeting at 3pm", false), None);
        // When explicitly scoped (`=` or `calc:`), plain values and hyphenated dates work.
        assert_eq!(ans("pi", true).as_deref(), Some("3.14159265359"));
        assert_eq!(ans("2025-04-02", true).as_deref(), Some("2019"));
        assert_eq!(ans("2025", true).as_deref(), Some("2025"));
    }
}
