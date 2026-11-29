//! Office documents: OOXML, ODF and EPUB through zip + quick-xml, spreadsheets
//! through calamine, legacy .doc/.ppt through antiword/catppt.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::process::Command;

use anyhow::Context as _;
use calamine::Reader as _;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use zip::ZipArchive;

use super::markup::{entity, html_text};
use super::{DECODE_LIMIT, MAX_PIECES, Piece, chunk, run_tool};

/// Zip-bomb guard: no single XML entry is inflated past this.
const MAX_ENTRY_BYTES: u64 = 32 << 20;
/// calamine loads a whole sheet into RAM.
const MAX_SHEET_FILE_BYTES: u64 = 20 << 20;

fn open(path: &Path) -> anyhow::Result<ZipArchive<File>> {
    Ok(ZipArchive::new(File::open(path)?)?)
}

fn entry(zip: &mut ZipArchive<File>, name: &str) -> anyhow::Result<String> {
    let f = zip.by_name(name)?;
    anyhow::ensure!(f.size() <= MAX_ENTRY_BYTES, "{name} too large");
    let mut bytes = Vec::new();
    f.take(MAX_ENTRY_BYTES).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn docx(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let xml = entry(&mut open(path)?, "word/document.xml")?;
    Ok(chunk(&xml_text(&xml), "L"))
}

pub fn pptx(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let mut zip = open(path)?;
    // shortcut: slide file numbers, not presentation.xml's order; differs only after slides are reordered.
    let mut slides: Vec<(usize, String)> = zip
        .file_names()
        .filter_map(|n| {
            let n = n.ok()?;
            let num = n.strip_prefix("ppt/slides/slide")?.strip_suffix(".xml")?;
            Some((num.parse().ok()?, n.to_string()))
        })
        .collect();
    slides.sort();
    let mut out = Vec::new();
    for (num, name) in slides {
        out.extend(chunk(
            &xml_text(&entry(&mut zip, &name)?),
            &format!("slide {num}"),
        ));
    }
    Ok(out)
}

/// odt as lines; odp split per `draw:page` into slides.
pub fn odf(path: &Path, slides: bool) -> anyhow::Result<Vec<Piece>> {
    let text = xml_text(&entry(&mut open(path)?, "content.xml")?);
    if !slides {
        return Ok(chunk(&text, "L"));
    }
    Ok(text
        .split('\x0c')
        .enumerate()
        .flat_map(|(i, t)| chunk(t, &format!("slide {}", i + 1)))
        .collect())
}

/// container.xml names the OPF; its spine lists the XHTML chapters in reading order.
pub fn epub(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let mut zip = open(path)?;
    let mut opf_path = None;
    elements(&entry(&mut zip, "META-INF/container.xml")?, |e| {
        if e.local_name().as_ref() == "rootfile" && opf_path.is_none() {
            opf_path = attr(e, "full-path");
        }
    });
    let opf_path = opf_path.context("epub without a rootfile")?;
    let (mut hrefs, mut spine) = (HashMap::new(), Vec::new());
    elements(&entry(&mut zip, &opf_path)?, |e| {
        match e.local_name().as_ref() {
            "item" => {
                if let (Some(id), Some(href)) = (attr(e, "id"), attr(e, "href")) {
                    hrefs.insert(id, href);
                }
            }
            "itemref" => spine.extend(attr(e, "idref")),
            _ => {}
        }
    });
    let dir = opf_path.rsplit_once('/').map_or("", |(d, _)| d);
    let mut out = Vec::new();
    for (i, id) in spine.iter().enumerate() {
        let Some(href) = hrefs.get(id) else { continue };
        let name = if dir.is_empty() {
            href.clone()
        } else {
            format!("{dir}/{href}")
        };
        // shortcut: hrefs with %-escapes or ../ aren't resolved and those chapters are skipped; fix if real books need it.
        let Ok(html) = entry(&mut zip, &name) else {
            continue;
        };
        out.extend(chunk(&html_text(&html), &format!("ch {}", i + 1)));
        if out.len() >= MAX_PIECES {
            break;
        }
    }
    Ok(out)
}

/// Member names only: the central directory is read, nothing is inflated.
pub fn zip_names(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let names: Vec<_> = open(path)?
        .file_names()
        .filter_map(Result::ok)
        .map(|n| n.into_owned())
        .collect();
    Ok(chunk(&names.join("\n"), "L"))
}

/// Every sheet as tab-separated rows, `loc` = sheet name.
pub fn sheets(path: &Path) -> anyhow::Result<Vec<Piece>> {
    anyhow::ensure!(
        std::fs::metadata(path)?.len() <= MAX_SHEET_FILE_BYTES,
        "too large"
    );
    let mut book = calamine::open_workbook_auto(path)?;
    let mut out = Vec::new();
    for name in book.sheet_names() {
        let Ok(range) = book.worksheet_range(&name) else {
            continue;
        };
        let mut text = String::new();
        for row in range.rows() {
            let cells: Vec<String> = row.iter().map(ToString::to_string).collect();
            text.push_str(cells.join("\t").trim_end());
            text.push('\n');
        }
        out.extend(chunk(&text, &name));
        if out.len() >= MAX_PIECES {
            break;
        }
    }
    Ok(out)
}

/// .doc / .ppt through the CLI `legacy_tool` found on PATH.
/// shortcut: antiword refuses very short documents and catppt finds no text in LibreOffice-written
/// .ppt (it reads PowerPoint's slide text records only); add a fallback if such files turn up.
pub fn legacy(tool: &str, path: &Path) -> anyhow::Result<Vec<Piece>> {
    let out = run_tool(Command::new(tool).arg(path), DECODE_LIMIT)?;
    anyhow::ensure!(out.status.success(), "{tool} failed");
    Ok(chunk(&String::from_utf8_lossy(&out.stdout), "L"))
}

/// Calls `f` on every start or empty element.
fn elements(xml: &str, mut f: impl FnMut(&BytesStart)) {
    let mut r = Reader::from_str(xml);
    loop {
        match r.read_event() {
            Ok(Event::Start(e) | Event::Empty(e)) => f(&e),
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
}

fn attr(e: &BytesStart, name: &str) -> Option<String> {
    Some(
        e.try_get_attribute(name)
            .ok()??
            .normalized_value(XmlVersion::Implicit1_0)
            .ok()?
            .into_owned(),
    )
}

/// Text content of OOXML/ODF XML. Paragraph ends and breaks become newlines, tabs
/// and ODF space runs are kept, entities decoded, and each `draw:page` ends in a form feed.
pub fn xml_text(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len() / 4);
    let mut r = Reader::from_str(xml);
    r.config_mut().check_end_names = false;
    loop {
        match r.read_event() {
            Ok(Event::Text(t)) => {
                let t = t.xml10_content();
                // Indentation between tags is noise; a lone " " run between words is not.
                if !t.trim().is_empty() {
                    out.push_str(&t);
                } else if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                    out.push(' ');
                }
            }
            Ok(Event::CData(t)) => out.push_str(&t.xml10_content()),
            Ok(Event::GeneralRef(e)) => {
                entity(&e, &mut out);
            }
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                "br" | "cr" | "line-break" => out.push('\n'),
                "tab" => out.push('\t'),
                "s" => {
                    let n = attr(&e, "text:c").and_then(|c| c.parse().ok()).unwrap_or(1);
                    out.extend(std::iter::repeat_n(' ', n.min(64)));
                }
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "p" | "h" | "br" => out.push('\n'),
                "page" => out.push('\x0c'),
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    /// A zip at a temp path holding `entries`.
    pub fn zip_file(name: &str, entries: &[(&str, &str)]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("wg-{}-{name}", std::process::id()));
        let mut w = zip::ZipWriter::new(File::create(&path).unwrap());
        for (n, body) in entries {
            w.start_file(*n, zip::write::SimpleFileOptions::default())
                .unwrap();
            w.write_all(body.as_bytes()).unwrap();
        }
        w.finish().unwrap();
        path
    }

    #[test]
    fn xml_entities_breaks_and_spaces() {
        let xml = concat!(
            r#"<w:p><w:r><w:t>a &amp;lt; b&#8217;s&#x21;</w:t><w:br w:type="page"/><w:t>next</w:t></w:r></w:p>"#,
            r#"<a:p><a:r><a:t>x</a:t></a:r><a:br><a:rPr/></a:br><a:r><a:t>y</a:t></a:r></a:p>"#,
            r#"<text:p>one<text:s text:c="3"/>two<text:tab/>three<text:line-break/>four</text:p>"#,
        );
        assert_eq!(
            xml_text(xml),
            "a &lt; b’s!\nnext\nx\ny\none   two\tthree\nfour\n"
        );
        let pretty = "<a:p>\n    <a:r><a:t>big</a:t></a:r><a:r><a:t xml:space=\"preserve\"> </a:t></a:r>\n    <a:r><a:t>deal</a:t></a:r>\n</a:p>";
        assert_eq!(xml_text(pretty), "big deal \n");
    }

    #[test]
    fn docx_pptx_and_odp() {
        let p = zip_file(
            "t.docx",
            &[(
                "word/document.xml",
                "<w:document><w:body><w:p><w:t>Quarterly budget</w:t></w:p></w:body></w:document>",
            )],
        );
        assert_eq!(docx(&p).unwrap()[0].text, "Quarterly budget\n");
        let p = zip_file(
            "t.pptx",
            &[
                (
                    "ppt/slides/slide2.xml",
                    "<p:sld><a:p><a:t>Second</a:t></a:p></p:sld>",
                ),
                (
                    "ppt/slides/slide1.xml",
                    "<p:sld><a:p><a:t>First</a:t></a:p></p:sld>",
                ),
            ],
        );
        let s = pptx(&p).unwrap();
        assert_eq!(
            (s[0].loc.as_str(), s[1].text.as_str()),
            ("slide 1", "Second\n")
        );
        let p = zip_file(
            "t.odp",
            &[(
                "content.xml",
                "<o><draw:page><text:p>Intro</text:p></draw:page><draw:page><text:p>Plan</text:p></draw:page></o>",
            )],
        );
        let s = odf(&p, true).unwrap();
        assert_eq!(
            (s[1].loc.as_str(), s[1].text.as_str()),
            ("slide 2", "Plan\n")
        );
    }

    #[test]
    fn epub_follows_the_spine() {
        let p = zip_file(
            "t.epub",
            &[
                (
                    "META-INF/container.xml",
                    r#"<container><rootfiles><rootfile full-path="OEBPS/book.opf"/></rootfiles></container>"#,
                ),
                (
                    "OEBPS/book.opf",
                    r#"<package><manifest><item id="a" href="one.xhtml"/><item id="b" href="two.xhtml"/></manifest><spine><itemref idref="b"/><itemref idref="a"/></spine></package>"#,
                ),
                (
                    "OEBPS/one.xhtml",
                    "<html><body><p>Chapter one</p></body></html>",
                ),
                (
                    "OEBPS/two.xhtml",
                    "<html><body><p>Prologue</p></body></html>",
                ),
            ],
        );
        let s = epub(&p).unwrap();
        assert_eq!((s[0].loc.as_str(), s[0].text.trim()), ("ch 1", "Prologue"));
        assert_eq!(s[1].text.trim(), "Chapter one");
    }

    #[test]
    fn sheets_keep_names_numbers_and_cell_order() {
        let p = zip_file(
            "t.ods",
            &[
                ("mimetype", "application/vnd.oasis.opendocument.spreadsheet"),
                ("META-INF/manifest.xml", "<manifest:manifest/>"),
                (
                    "content.xml",
                    concat!(
                        r#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" "#,
                        r#"xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">"#,
                        r#"<office:body><office:spreadsheet><table:table table:name="Budget"><table:table-row>"#,
                        r#"<table:table-cell office:value-type="string"><text:p>Rent</text:p></table:table-cell>"#,
                        r#"<table:table-cell office:value-type="float" office:value="1200"><text:p>1200</text:p></table:table-cell>"#,
                        r#"</table:table-row></table:table></office:spreadsheet></office:body></office:document-content>"#,
                    ),
                ),
            ],
        );
        let s = sheets(&p).unwrap();
        assert_eq!(
            (s[0].loc.as_str(), s[0].text.as_str()),
            ("Budget", "Rent\t1200\n")
        );
    }

    #[test]
    fn zip_lists_member_names() {
        let p = zip_file("t.zip", &[("taxes/2024/w2.pdf", ""), ("notes.txt", "x")]);
        assert_eq!(
            zip_names(&p).unwrap()[0].text,
            "taxes/2024/w2.pdf\nnotes.txt\n"
        );
    }
}
