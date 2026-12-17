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

fn pdf(bytes: &[u8]) -> Result<Vec<Section>> {
    let mut doc = pdf_extract::Document::load_mem(bytes)?;
    if doc.is_encrypted() {
        doc.decrypt("").context("password-protected PDF")?;
    }
    let mut sections = Vec::new();
    let mut total = 0;
    // extract_text_by_pages silently truncates at the first page error.
    for number in doc.get_pages().into_keys() {
        let mut text = String::new();
        let mut out = pdf_extract::PlainTextOutput::new(&mut text);
        pdf_extract::output_doc_page(&doc, &mut out, number)
            .with_context(|| format!("failed to read page {number}"))?;
        total += text.len();
        ensure!(total <= MAX_TEXT, "PDF text exceeds 64 MiB");
        if !text.trim().is_empty() {
            sections.push(Section {
                location: format!("page {number}"),
                text,
            });
        }
    }
    ensure!(
        !sections.is_empty(),
        "PDF has no extractable text. Scans require OCR."
    );
    Ok(sections)
}

fn docx(bytes: &[u8]) -> Result<Vec<Section>> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))?;
    let body = archive
        .by_name("word/document.xml")
        .context("missing word/document.xml")?;
    ensure!(body.size() <= MAX_XML, "DOCX body exceeds 128 MiB");
    let mut xml = Reader::from_reader(BufReader::new(body.take(MAX_XML + 1)));
    xml.config_mut().expand_empty_elements = true;
    let mut buf = Vec::new();
    let mut text = String::new();
    let mut in_text = false;
    let mut complete = false;
    loop {
        match xml.read_event_into(&mut buf)? {
            Event::Start(tag) => match tag.local_name().as_ref() {
                b"t" => in_text = true,
                b"tab" => text.push('\t'),
                b"br" | b"cr" => text.push('\n'),
                _ => {}
            },
            Event::Text(t) if in_text => text.push_str(&t.xml_content()?),
            Event::CData(t) if in_text => text.push_str(&t.decode()?),
            Event::GeneralRef(reference) if in_text => {
                if let Some(ch) = reference.resolve_char_ref()? {
                    text.push(ch);
                } else {
                    text.push_str(
                        resolve_predefined_entity(&reference.decode()?)
                            .context("unknown XML entity")?,
                    );
                }
            }
            Event::End(tag) => match tag.local_name().as_ref() {
                b"t" => in_text = false,
                b"p" => text.push('\n'),
                // Keep cells from the same table row on one line.
                b"tc" if text.ends_with('\n') => {
                    text.pop();
                    text.push('\t');
                }
                b"tr" if text.ends_with('\t') => {
                    text.pop();
                    text.push('\n');
                }
                b"document" => complete = true,
                _ => {}
            },
            Event::DocType(_) => bail!("unexpected DTD in Word document"),
            Event::Eof => break,
            _ => {}
        }
        ensure!(text.len() <= MAX_TEXT, "DOCX text exceeds 64 MiB");
        buf.clear();
    }
    ensure!(
        complete && xml.buffer_position() <= MAX_XML,
        "incomplete or oversized DOCX body"
    );
    Ok(vec![Section {
        location: "document body".into(),
        text,
    }])
}

fn xlsx(bytes: &[u8]) -> Result<Vec<Section>> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))?;
    let mut budget = MAX_XML;
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        if entry.name().ends_with(".xml") || entry.name().ends_with(".rels") {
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
            if value.is_empty() {
                continue;
            }
            let (row, column) = cell.get_position();
            if let Some(last) = last_row {
                text.push(if last == row { '\t' } else { '\n' });
            }
            push_column(&mut text, column);
            write!(text, "{}=", row + 1)?;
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
