//! Preserve source text and document boundaries. The chunker adds line ranges.
use std::{
    fmt::Write,
    io::{BufReader, Cursor, Read},
    path::Path,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use calamine::{Data, DataRef, DataType, Reader as _, SheetType, Xlsx};
use quick_xml::{Reader, escape::resolve_predefined_entity, events::Event};
use zip::ZipArchive;

// Compressed file size alone says little about the memory needed for parsing.
const MAX_XML: u64 = 128 * 1024 * 1024;
const MAX_TEXT: usize = 64 * 1024 * 1024;

#[derive(Debug)]
pub struct Section {
    pub location: String,
    pub text: String,
}

/// Parse the same bytes used for the index fingerprint, without reopening the file.
pub fn read_bytes(path: &Path, bytes: &[u8]) -> Result<Vec<Section>> {
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    // Some third-party readers panic on malformed document internals.
    std::panic::catch_unwind(|| match ext.as_str() {
        "pdf" => pdf(bytes).context("could not read PDF"),
        "docx" => docx(bytes).context("could not read DOCX"),
        "xlsx" => xlsx(bytes).context("could not read XLSX"),
        _ => {
            ensure!(!bytes.contains(&0), "binary file contains a NUL byte");
            let text = std::str::from_utf8(bytes).context("expected UTF-8 text")?;
            Ok(vec![Section {
                location: String::new(),
                text: text.trim_start_matches('\u{feff}').to_owned(),
            }])
        }
    })
    .map_err(|_| anyhow!("document parser failed on invalid or unsupported input"))?
}

// Do not accept blank cells, layout markers or a BOM as a searchable document.
fn visible(text: &str) -> bool {
    text.chars().any(|c| {
        !c.is_whitespace() && !c.is_control() && !matches!(c, '\u{feff}' | '\u{200b}' | '\u{00ad}')
    })
}

// A single PDF page can expand past the whole document budget. Stop writing
// at the limit instead of allocating the entire page before checking it.
struct PageText {
    text: String,
    remaining: usize,
    overflow: bool,
}

impl Write for PageText {
    fn write_str(&mut self, value: &str) -> std::fmt::Result {
        if value.len() > self.remaining {
            self.overflow = true;
            return Err(std::fmt::Error);
        }
        self.remaining -= value.len();
        self.text.push_str(value);
        Ok(())
    }
}

impl<'a> pdf_extract::ConvertToFmt for &'a mut PageText {
    type Writer = &'a mut PageText;
    fn convert(self) -> Self::Writer {
        self
    }
}

fn pdf(bytes: &[u8]) -> Result<Vec<Section>> {
    let mut doc = pdf_extract::Document::load_mem(bytes)?;
    if doc.is_encrypted() {
        doc.decrypt("").context("password-protected PDF")?;
    }
    let mut sections = Vec::new();
    let mut page = PageText {
        text: String::new(),
        remaining: MAX_TEXT,
        overflow: false,
    };
    // extract_text_by_pages silently truncates at the first page error.
    for number in doc.get_pages().into_keys() {
        page.text.clear();
        let mut out = pdf_extract::PlainTextOutput::new(&mut page);
        let result = pdf_extract::output_doc_page(&doc, &mut out, number);
        ensure!(!page.overflow, "PDF text exceeds 64 MiB");
        result.with_context(|| format!("failed to read page {number}"))?;
        if visible(&page.text) {
            sections.push(Section {
                location: format!("page {number}"),
                text: std::mem::take(&mut page.text),
            });
        }
    }
    ensure!(
        !sections.is_empty(),
        "PDF has no extractable text. Scans require OCR."
    );
    Ok(sections)
}

// Only Word content parts are eligible. Never follow hyperlinks, open
// embedded files, or pull in comments, settings, styles or custom XML.
fn word_part(name: &str) -> Option<(&'static str, String)> {
    let stem = name.strip_prefix("word/")?.strip_suffix(".xml")?;
    match stem {
        "footnotes" => return Some(("footnotes", stem.into())),
        "endnotes" => return Some(("endnotes", stem.into())),
        _ => {}
    }
    for (prefix, root) in [("header", "hdr"), ("footer", "ftr")] {
        if let Some(number) = stem.strip_prefix(prefix)
            && number.len() <= 10
            && number.bytes().all(|c| c.is_ascii_digit())
        {
            return Some((root, format!("{prefix} {number}").trim_end().to_owned()));
        }
    }
    None
}

fn docx(bytes: &[u8]) -> Result<Vec<Section>> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))?;
    let mut parts = vec![(
        "word/document.xml".to_owned(),
        "document",
        "document body".to_owned(),
    )];
    for name in archive.file_names() {
        let name = name.context("invalid DOCX entry name")?;
        if let Some((root, location)) = word_part(&name) {
            parts.push((name.into_owned(), root, location));
        }
    }
    parts[1..].sort_unstable();
    let mut sections = Vec::new();
    let (mut xml_left, mut text_left) = (MAX_XML, MAX_TEXT);
    for (name, root, location) in parts {
        let part = archive
            .by_name(&name)
            .with_context(|| format!("missing {name}"))?;
        xml_left = xml_left
            .checked_sub(part.size())
            .context("DOCX XML exceeds 128 MiB")?;
        let size = part.size();
        let text = word_text(part.take(size + 1), root, size, text_left)
            .with_context(|| format!("cannot read DOCX {location}"))?;
        text_left -= text.len();
        if visible(&text) {
            sections.push(Section { location, text });
        }
    }
    ensure!(
        !sections.is_empty(),
        "DOCX has no extractable text. Check the document or run OCR on image-only pages."
    );
    Ok(sections)
}

fn word_text(part: impl Read, root: &str, size: u64, limit: usize) -> Result<String> {
    let mut xml = Reader::from_reader(BufReader::new(part));
    xml.config_mut().expand_empty_elements = true;
    let mut buf = Vec::new();
    let mut text = String::new();
    let mut in_text = false;
    let mut complete = false;
    loop {
        match xml.read_event_into(&mut buf)? {
            Event::Start(tag) => match tag.local_name().as_ref() {
                "t" => in_text = true,
                // A Word drawing can carry both modern and fallback representations.
                // Keep the modern content and omit obsolete revisions.
                "Fallback" | "del" | "moveFrom" => {
                    xml.read_to_end_into(tag.name(), &mut Vec::new())?;
                }
                "noBreakHyphen" => text.push('\u{2011}'),
                "tab" | "ptab" => text.push('\t'),
                "br" | "cr" => text.push('\n'),
                _ => {}
            },
            Event::Text(t) if in_text => {
                let value = t.xml10_content();
                ensure!(
                    value.len() <= limit - text.len(),
                    "DOCX text exceeds 64 MiB"
                );
                text.push_str(&value);
            }
            Event::CData(t) if in_text => {
                let value = &*t;
                ensure!(
                    value.len() <= limit - text.len(),
                    "DOCX text exceeds 64 MiB"
                );
                text.push_str(value);
            }
            Event::GeneralRef(reference) if in_text => {
                if let Some(ch) = reference.resolve_char_ref()? {
                    text.push(ch);
                } else {
                    text.push_str(
                        resolve_predefined_entity(&reference).context("unknown XML entity")?,
                    );
                }
            }
            Event::End(tag) => match tag.local_name().as_ref() {
                "t" => in_text = false,
                "p" => text.push('\n'),
                // Keep cells from the same table row on one line.
                "tc" if text.ends_with('\n') => {
                    text.pop();
                    text.push('\t');
                }
                "tr" if text.ends_with('\t') => {
                    text.pop();
                    text.push('\n');
                }
                name if name == root => complete = true,
                _ => {}
            },
            Event::DocType(_) => bail!("unexpected DTD in Word document"),
            Event::Eof => break,
            _ => {}
        }
        ensure!(text.len() <= limit, "DOCX text exceeds 64 MiB");
        buf.clear();
    }
    ensure!(
        complete && xml.buffer_position() <= size,
        "incomplete or oversized DOCX part"
    );
    Ok(text)
}

fn xlsx(bytes: &[u8]) -> Result<Vec<Section>> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))?;
    let mut budget = MAX_XML;
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        let name = entry.name().context("invalid XLSX entry name")?;
        if name.ends_with(".xml") || name.ends_with(".rels") {
            budget = budget
                .checked_sub(entry.size())
                .context("XLSX XML exceeds 128 MiB")?;
        }
    }
    let mut workbook = Xlsx::new(archive.into_inner())?;
    let mut sections = Vec::new();
    let mut total = 0;
    for sheet in workbook.sheets_metadata().to_vec() {
        if sheet.typ != SheetType::WorkSheet {
            continue;
        }
        // Streaming avoids allocating a dense rectangle for sparse worksheets.
        let mut cells = workbook
            .worksheet_cells_reader(&sheet.name)
            .with_context(|| format!("cannot read sheet {}", sheet.name))?;
        let mut text = String::new();
        let mut last_row = None;
        while let Some(cell) = cells.next_cell()? {
            let value = cell.get_value();
            if value.is_empty() || value.get_string().is_some_and(|s| !visible(s)) {
                continue;
            }
            let (row, column) = cell.get_position();
            if let Some(last) = last_row {
                text.push(if last == row { '\t' } else { '\n' });
            }
            push_column(&mut text, column);
            write!(text, "{}=", row + 1)?;
            if let Some(s) = value.get_string() {
                ensure!(
                    total + text.len() + s.len() <= MAX_TEXT,
                    "XLSX text exceeds 64 MiB"
                );
            }
            push_cell(&mut text, value)?;
            ensure!(total + text.len() <= MAX_TEXT, "XLSX text exceeds 64 MiB");
            last_row = Some(row);
        }
        if !text.is_empty() {
            total += text.len();
            sections.push(Section {
                location: format!("sheet {}", sheet.name),
                text,
            });
        }
    }
    ensure!(
        !sections.is_empty(),
        "XLSX has no extractable cell values. Check the worksheets or recalculate and save the workbook to cache formula results."
    );
    Ok(sections)
}

fn push_cell(text: &mut String, value: &DataRef<'_>) -> std::fmt::Result {
    if let Some(s) = value.get_string() {
        text.push_str(s);
    } else if let Some(date) = value.get_datetime().filter(|d| d.is_datetime()) {
        // Excel stores dates as serial numbers, which lose their meaning in plain text.
        let (y, m, d, h, min, s, ms) = date.to_ymd_hms_milli();
        if date.as_f64() >= 1.0 {
            write!(text, "{y:04}-{m:02}-{d:02}")?;
        }
        if date.as_f64() < 1.0 || (h, min, s, ms) != (0, 0, 0, 0) {
            if date.as_f64() >= 1.0 {
                text.push(' ');
            }
            write!(text, "{h:02}:{min:02}:{s:02}.{ms:03}")?;
        }
    } else {
        write!(text, "{}", Data::from(value.clone()))?;
    }
    Ok(())
}

// Excel columns are zero-based in calamine (0 = A, 25 = Z, 26 = AA).
fn push_column(text: &mut String, column: u32) {
    if column >= 26 {
        push_column(text, column / 26 - 1);
    }
    text.push(char::from(b'A' + (column % 26) as u8));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_keeps_original_page_numbers_across_blank_pages() {
        let sections = read_bytes(
            Path::new("book.PDF"),
            include_bytes!("../tests/fixtures/handbook.pdf"),
        )
        .unwrap();
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].location, "page 1");
        assert!(sections[0].text.contains("Juniper"));
        assert_eq!(sections[1].location, "page 3");
        assert!(sections[1].text.contains("rollback"));
    }

    #[test]
    fn docx_preserves_unicode_entities_runs_breaks_and_tables() {
        let sections = read_bytes(
            Path::new("team.docx"),
            include_bytes!("../tests/fixtures/team.docx"),
        )
        .unwrap();
        assert_eq!(
            sections[0].text,
            "Design & QA\nPhase\t2\nCity\tSize\nZürich\t12\nFinal <review>.\n"
        );
    }

    #[test]
    fn xlsx_keeps_cell_addresses_and_sheet_names() {
        let sections = read_bytes(
            Path::new("plans.xlsx"),
            include_bytes!("../tests/fixtures/plans.xlsx"),
        )
        .unwrap();
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].location, "sheet Q1 Data");
        assert_eq!(
            sections[0].text,
            "A1=City\tB1=Headcount\nA2=Zürich\tB2=12\nAA42=true"
        );
        assert_eq!(sections[1].location, "sheet Q2");
        assert_eq!(sections[1].text, "B7=Berne\tC7=2025-04-15\tD7=09:30:00.000");
    }

    fn package(parts: &[(&str, &str)]) -> Result<Vec<u8>> {
        use std::io::Write as _;
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (path, xml) in parts {
            archive.start_file(*path, zip::write::SimpleFileOptions::default())?;
            archive.write_all(xml.as_bytes())?;
        }
        Ok(archive.finish()?.into_inner())
    }

    #[test]
    fn word_content_parts_are_bounded_and_keep_separate_locations() -> Result<()> {
        let doc = package(&[
            (
                "word/document.xml",
                r#"<w:document xmlns:w="urn:word" xmlns:mc="urn:mc"><w:body>
                <w:p><w:r><w:t>Current</w:t><w:noBreakHyphen/><w:t>plan</w:t></w:r>
                <w:del><w:r><w:t>obsolete</w:t></w:r></w:del></w:p>
                <mc:AlternateContent><mc:Choice><w:p><w:t>Shape</w:t></w:p></mc:Choice>
                <mc:Fallback><w:t>duplicate</w:t></mc:Fallback></mc:AlternateContent>
                </w:body></w:document>"#,
            ),
            ("word/header2.xml", "<hdr><p><t>Q2 &amp; Q3</t></p></hdr>"),
            (
                "word/footer1.xml",
                "<ftr><p><t><![CDATA[Footer <1>]]></t></p></ftr>",
            ),
            (
                "word/footnotes.xml",
                "<footnotes><p><t>Note</t></p></footnotes>",
            ),
            (
                "word/endnotes.xml",
                "<endnotes><p><t>End</t></p></endnotes>",
            ),
            ("word/comments.xml", "<comments><t>private</t></comments>"),
            ("word/header9.xml", "<hdr><p/></hdr>"),
        ])?;
        let sections = read_bytes(Path::new("office.DOCX"), &doc)?;
        let items: Vec<_> = sections
            .iter()
            .map(|s| (s.location.as_str(), s.text.trim()))
            .collect();
        assert_eq!(
            items,
            [
                ("document body", "Current‑plan\nShape"),
                ("endnotes", "End"),
                ("footer 1", "Footer <1>"),
                ("footnotes", "Note"),
                ("header 2", "Q2 & Q3"),
            ]
        );
        let data = b"<hdr><t>Header</t></hdr>";
        assert!(word_text(&data[..], "hdr", data.len() as u64, 5).is_err());
        Ok(())
    }

    #[test]
    fn empty_document_and_uncached_workbook_explain_how_to_recover() -> Result<()> {
        let doc = package(&[(
            "word/document.xml",
            "<document><body><p><t> &#x200B; </t></p></body></document>",
        )])?;
        let err = read_bytes(Path::new("blank.docx"), &doc).unwrap_err();
        assert!(format!("{err:#}").contains("OCR"));

        let book = package(&[
            (
                "_rels/.rels",
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
                <Relationship Id="root" Target="xl/workbook.xml"
                Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument"/>
                </Relationships>"#,
            ),
            (
                "xl/workbook.xml",
                r#"<workbook xmlns:r="urn:rel"><sheets><sheet name="Empty" r:id="r1"/></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<Relationships><Relationship Id="r1" Target="worksheets/sheet1.xml"
                Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet"/>
                </Relationships>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                r#"<worksheet><sheetData><row r="1">
                <c r="A1" t="inlineStr"><is><t>     </t></is></c>
                <c r="B1"><f>SUM(D1:D3)</f><v/></c></row></sheetData></worksheet>"#,
            ),
        ])?;
        let err = read_bytes(Path::new("blank.XLSX"), &book).unwrap_err();
        assert!(format!("{err:#}").contains("recalculate"), "{err:#}");
        Ok(())
    }

    #[test]
    fn blank_pdf_suggests_ocr_and_page_sink_enforces_limit() -> Result<()> {
        let mut document =
            pdf_extract::Document::load_mem(include_bytes!("../tests/fixtures/handbook.pdf"))?;
        document.delete_pages(&[1, 3]);
        let mut bytes = vec![];
        document.save_to(&mut bytes)?;
        let err = read_bytes(Path::new("blank.pdf"), &bytes).unwrap_err();
        assert!(format!("{err:#}").contains("OCR"), "{err:#}");
        let mut page = PageText {
            text: String::new(),
            remaining: 3,
            overflow: false,
        };
        page.write_str("abc")?;
        assert!(page.write_str("d").is_err() && page.overflow);
        assert_eq!(page.text, "abc");
        Ok(())
    }

    #[test]
    fn text_keeps_indentation_and_removes_utf8_bom() {
        for name in ["notes.md", "main.rs", "Makefile"] {
            let text = "\u{feff}  leading spaces\n\tΩ\n";
            let sections = read_bytes(Path::new(name), text.as_bytes()).unwrap();
            assert_eq!(sections[0].text, "  leading spaces\n\tΩ\n");
        }
    }

    #[test]
    fn rejects_invalid_documents_and_binary_text_inputs() {
        for name in ["bad.pdf", "bad.docx", "bad.xlsx", "bad.rs"] {
            assert!(read_bytes(Path::new(name), b"bad\0file").is_err());
        }
        assert!(read_bytes(Path::new("bad.md"), &[255]).is_err());
    }
}
