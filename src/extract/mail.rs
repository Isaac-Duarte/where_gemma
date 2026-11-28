//! Email: single messages (.eml) and mailboxes (.mbox) through mail-parser.

use std::io::BufReader;
use std::path::Path;

use anyhow::Context as _;
use mail_parser::mailbox::mbox::MessageIterator;
use mail_parser::{Message, MessageParser};

use super::{MAX_PIECES, Piece, chunk, read_capped};

/// Attachments inflate a message; anything past this is skipped.
const MAX_MESSAGE_BYTES: u64 = 32 << 20;

pub fn eml(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let raw = read_capped(path, MAX_MESSAGE_BYTES)?;
    let msg = MessageParser::default()
        .parse(&raw)
        .context("not an email")?;
    Ok(chunk(&message_text(&msg), "L"))
}

/// Streams the mailbox, one message at a time; `loc` = message number.
pub fn mbox(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let mut out = Vec::new();
    let file = BufReader::new(std::fs::File::open(path)?);
    for (i, m) in MessageIterator::new(file).enumerate() {
        if let Some(msg) = MessageParser::default().parse(m?.contents()) {
            out.extend(chunk(&message_text(&msg), &format!("msg {}", i + 1)));
        }
        if out.len() >= MAX_PIECES {
            break;
        }
    }
    Ok(out)
}

/// Subject, sender and date first, then the text bodies (HTML parts converted).
fn message_text(msg: &Message) -> String {
    let from = msg
        .from()
        .and_then(|f| f.first())
        .map(|m| match (m.name(), m.address()) {
            (Some(n), Some(a)) => format!("{n} <{a}>"),
            (n, a) => n.or(a).unwrap_or_default().to_string(),
        })
        .unwrap_or_default();
    let date = msg.date().map(|d| d.to_rfc3339()).unwrap_or_default();
    let subject = msg.subject().unwrap_or_default();
    let mut text: String = [("Subject", subject), ("From", &from), ("Date", &date)]
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{k}: {v}\n"))
        .collect();
    text.push('\n');
    for body in msg.text_bodies() {
        text.push_str(&body);
        text.push('\n');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIL: &str = "From: Ada Lovelace <ada@example.com>\r\nSubject: Engine notes\r\n\
        Date: Sat, 20 Nov 2021 14:22:01 -0800\r\nContent-Type: text/html\r\n\r\n\
        <p>The analytical engine weaves patterns.</p>\r\n";

    #[test]
    fn eml_and_mbox() {
        let dir = std::env::temp_dir();
        let eml_path = dir.join(format!("wg-{}-t.eml", std::process::id()));
        std::fs::write(&eml_path, MAIL).unwrap();
        let text = &eml(&eml_path).unwrap()[0].text;
        assert!(text.starts_with("Subject: Engine notes\nFrom: Ada Lovelace <ada@example.com>\nDate: 2021-11-20T14:22:01-08:00"), "{text}");
        assert!(text.contains("analytical engine weaves"), "{text}");

        let mbox_path = dir.join(format!("wg-{}-t.mbox", std::process::id()));
        let one = |s: &str| {
            format!(
                "From ada@example.com Sat Nov 20 14:22:01 2021\n{}\n",
                MAIL.replace("Engine notes", s)
            )
        };
        std::fs::write(&mbox_path, one("First") + &one("Second")).unwrap();
        let s = mbox(&mbox_path).unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s[1].loc, "msg 2");
        assert!(s[1].text.starts_with("Subject: Second"));
    }
}
