//! Markup and notebooks: HTML/XHTML/SVG/FB2 by a small stripper, RTF, Jupyter.

use std::borrow::Cow;
use std::path::Path;

use quick_xml::escape::resolve_html5_entity;

use super::{Piece, chunk, read_capped, read_text};

/// Notebooks carry base64 outputs, so they get a bigger cap than plain text.
const MAX_NOTEBOOK_BYTES: u64 = 64 << 20;

/// Visible text of HTML: tags dropped, `script`/`style` (and FB2 `binary`) skipped,
/// block ends become newlines, whitespace collapsed, entities decoded.
/// shortcut: a `>` inside a quoted attribute ends the tag early; use a real tokenizer if pages show junk.
pub fn html_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        push_collapsed(&mut out, &rest[..lt]);
        rest = &rest[lt + 1..];
        if let Some(comment) = rest.strip_prefix("!--") {
            rest = comment.find("-->").map_or("", |i| &comment[i + 3..]);
            continue;
        }
        let Some(gt) = rest.find('>') else {
            rest = "";
            break;
        };
        let tag = &rest[..gt];
        rest = &rest[gt + 1..];
        let name = tag
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let opening = !tag.starts_with('/') && !tag.ends_with('/');
        if opening && matches!(name.as_str(), "script" | "style" | "binary") {
            let close = format!("</{name}");
            rest = rest
                .to_ascii_lowercase()
                .find(&close)
                .map_or("", |i| &rest[i..]);
            continue;
        }
        if matches!(
            name.as_str(),
            "p" | "div"
                | "br"
                | "li"
                | "tr"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "title"
                | "section"
                | "article"
                | "blockquote"
                | "pre"
                | "table"
                | "dt"
                | "dd"
                | "empty-line"
                | "text"
                | "desc"
        ) {
            out.push('\n');
        } else if matches!(name.as_str(), "td" | "th") {
            out.push('\t');
        }
    }
    push_collapsed(&mut out, rest);
    out
}

fn push_collapsed(out: &mut String, raw: &str) {
    for c in decode_entities(raw).chars() {
        if !c.is_whitespace() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with([' ', '\n', '\t']) {
            out.push(' ');
        }
    }
}

fn decode_entities(s: &str) -> Cow<'_, str> {
    if !s.contains('&') {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        match rest.find(';').filter(|&i| i <= 32) {
            Some(i) if entity(&rest[..i], &mut out) => rest = &rest[i + 1..],
            _ => out.push('&'), // a bare `&`, as in "AT&T"
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Appends the entity named `name` (`amp`, `#8217`, `#x2019`); false if unknown.
pub fn entity(name: &str, out: &mut String) -> bool {
    if let Some(num) = name.strip_prefix('#') {
        let code = match num.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => num.parse().ok(),
        };
        let Some(c) = code.and_then(char::from_u32) else {
            return false;
        };
        out.push(c);
    } else {
        let Some(s) = resolve_html5_entity(name) else {
            return false;
        };
        out.push_str(s);
    }
    true
}

pub fn rtf(path: &Path) -> anyhow::Result<Vec<Piece>> {
    Ok(chunk(&rtf_text(&read_text(path)?), "L"))
}

/// Text of an RTF document: control words dropped, `\par` and friends become newlines,
/// `\'hh` (Windows-1252) and `\uN` (minus its `\ucN` fallback) decoded, and tables,
/// pictures, metadata and `\*` destinations skipped.
/// shortcut: assumes `\ansicpg1252` and drops astral `\u` surrogate pairs; honour other code pages if files need it.
fn rtf_text(rtf: &str) -> String {
    let mut out = String::new();
    let mut groups = vec![(false, 1)]; // per group: (skipped destination, \uc fallback length)
    let mut fallback = 0; // fallback chars still to drop after a \u
    let mut chars = rtf.chars().peekable();
    while let Some(c) = chars.next() {
        let top = groups.len() - 1;
        let (skip, uc) = groups[top];
        let mut put = |c: char| {
            if fallback > 0 {
                fallback -= 1;
            } else if !skip {
                out.push(c);
            }
        };
        match c {
            '{' => groups.push((skip, uc)),
            '}' if top > 0 => {
                groups.pop();
            }
            '\r' | '\n' | '}' => {}
            '\\' => match chars.next() {
                Some('\'') => {
                    let hex: String = chars.by_ref().take(2).collect();
                    if let Ok(b) = u8::from_str_radix(&hex, 16) {
                        let byte = [b];
                        let (s, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(&byte);
                        s.chars().for_each(put);
                    }
                }
                Some('*') => groups[top].0 = true,
                Some('~') => put(' '),
                Some('_') => put('-'),
                Some('\r' | '\n') => put('\n'),
                Some(c) if c.is_ascii_alphabetic() => {
                    let mut word = c.to_string();
                    while let Some(c) = chars.next_if(char::is_ascii_alphabetic) {
                        word.push(c);
                    }
                    let mut num = chars.next_if_eq(&'-').map(String::from).unwrap_or_default();
                    while let Some(c) = chars.next_if(char::is_ascii_digit) {
                        num.push(c);
                    }
                    chars.next_if_eq(&' ');
                    let n: i64 = num.parse().unwrap_or(0);
                    match word.as_str() {
                        "par" | "line" | "sect" | "page" | "row" => put('\n'),
                        "tab" | "cell" => put('\t'),
                        "u" => {
                            put(char::from_u32(n.rem_euclid(65536) as u32).unwrap_or(' '));
                            fallback = uc;
                        }
                        "uc" => groups[top].1 = n.max(0) as usize,
                        "fonttbl" | "colortbl" | "stylesheet" | "info" | "pict" | "object"
                        | "listtable" | "listoverridetable" | "rsidtbl" | "generator"
                        | "themedata" | "colorschememapping" | "datastore" | "latentstyles"
                        | "xmlnstbl" => groups[top].0 = true,
                        _ => {}
                    }
                }
                Some('-') | None => {}
                Some(c) => put(c), // \\ \{ \}
            },
            c => put(c),
        }
    }
    out
}

/// Cell sources (markdown and code), `loc` = cell number; outputs are skipped.
pub fn ipynb(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let nb: serde_json::Value = serde_json::from_slice(&read_capped(path, MAX_NOTEBOOK_BYTES)?)?;
    let mut out = Vec::new();
    for (i, cell) in nb["cells"].as_array().into_iter().flatten().enumerate() {
        let src = match &cell["source"] {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Array(lines) => lines.iter().filter_map(|l| l.as_str()).collect(),
            _ => continue,
        };
        out.extend(chunk(&src, &format!("cell {}", i + 1)));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str, body: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("wg-{}-{name}", std::process::id()));
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn html_drops_tags_scripts_and_decodes() {
        let html = "<html><head><title>Trip &amp; plans</title><style>p{color:red}</style>\
            <script>if (a < b) alert('x')</script></head><body><!-- hi > there -->\
            <p>Caf&eacute;\n   at&nbsp;noon&#x21;</p><p>AT&T<br>done</p></body></html>";
        assert_eq!(
            html_text(html),
            "\nTrip & plans\n\nCafé at noon!\n\nAT&T\ndone\n"
        );
    }

    #[test]
    fn rtf_text() {
        let p = temp(
            "t.rtf",
            r"{\rtf1\ansi{\fonttbl\f0\fswiss Helvetica;}\f0\pard Invoice {\b overdue} notice\par Caf\'e9 \u8364? 5\par}",
        );
        assert_eq!(
            rtf(&p).unwrap()[0].text,
            "Invoice overdue notice\nCafé € 5\n"
        );
    }

    #[test]
    fn ipynb_cells() {
        let p = temp(
            "t.ipynb",
            r##"{"cells":[{"cell_type":"markdown","source":["# Churn model\n","notes"]},
                {"cell_type":"code","source":"fit()","outputs":[{"data":{"image/png":"AAAA"}}]}]}"##,
        );
        let s = ipynb(&p).unwrap();
        assert_eq!(
            (s[0].loc.as_str(), s[0].text.as_str()),
            ("cell 1", "# Churn model\nnotes\n")
        );
        assert_eq!(
            (s[1].loc.as_str(), s[1].text.as_str()),
            ("cell 2", "fit()\n")
        );
    }
}
