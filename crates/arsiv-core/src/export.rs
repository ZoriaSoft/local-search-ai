//! Search results to a spreadsheet: Excel (.xlsx) or CSV.
//!
//! The .xlsx writer is a small hand-written SpreadsheetML package (inline
//! strings, one sheet, a bold frozen header row with a filter) on top of the
//! `zip` crate the app already ships, so no spreadsheet library is needed.
//! CSV is UTF-8 with a BOM and `;` separators: that is what Excel expects
//! on Turkish Windows, where `,` is the decimal separator.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::engine::SearchHit;

/// Excel's own limit for one cell's text.
const MAX_CELL_CHARS: usize = 32_767;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    Xlsx,
    Csv,
}

impl ExportFormat {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "xlsx" => Some(Self::Xlsx),
            "csv" => Some(Self::Csv),
            _ => None,
        }
    }
}

/// The words of the file, in the UI language (the core has no translations).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportLabels {
    /// Worksheet name (Excel allows 31 characters, no `[]:*?/\`).
    pub sheet: String,
    /// Column titles, in `COLUMNS` order; missing ones fall back to English.
    pub headers: Vec<String>,
    /// File kind (`pdf`, `word`…) to its display name.
    pub kinds: HashMap<String, String>,
}

/// Column order of every export.
pub const COLUMNS: [&str; 10] =
    ["No", "File name", "Folder", "Kind", "Size (bytes)", "Modified", "Pages", "Matched page", "Excerpt", "Full path"];

/// One result row, already turned into cell values.
#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Text(String),
    Number(f64),
    /// Local wall-clock time as an Excel serial day number (shown as a date).
    Date(f64),
    Empty,
}

/// Unix seconds to Excel's serial date in local time (1900 date system).
pub fn excel_serial(unix: i64, offset_seconds: i64) -> f64 {
    (unix + offset_seconds) as f64 / 86_400.0 + 25_569.0
}

fn local_offset(unix: i64) -> i64 {
    use chrono::{Local, Offset, TimeZone};
    Local.timestamp_opt(unix, 0).single().map_or(0, |t| i64::from(t.offset().fix().local_minus_utc()))
}

fn local_text(unix: i64) -> String {
    use chrono::{Local, TimeZone};
    Local.timestamp_opt(unix, 0).single().map_or_else(String::new, |t| t.format("%d.%m.%Y %H:%M").to_string())
}

/// The cells of one hit; `rank` counts from 1.
pub fn row(rank: usize, hit: &SearchHit, labels: &ExportLabels) -> Vec<Cell> {
    let kind = hit.kind.as_str();
    let excerpt = hit
        .snippets
        .iter()
        .map(|s| s.text.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" … ");
    let page = hit.snippets.iter().find_map(|s| s.page).filter(|_| !hit.name_only);
    vec![
        Cell::Number(rank as f64),
        Cell::Text(hit.file_name.clone()),
        Cell::Text(hit.folder.clone()),
        Cell::Text(labels.kinds.get(kind).cloned().unwrap_or_else(|| kind.to_string())),
        Cell::Number(hit.size as f64),
        if hit.modified > 0 { Cell::Date(excel_serial(hit.modified, local_offset(hit.modified))) } else { Cell::Empty },
        Cell::Number(hit.page_count as f64),
        page.map_or(Cell::Empty, |p| Cell::Number((p + 1) as f64)),
        if excerpt.is_empty() { Cell::Empty } else { Cell::Text(excerpt) },
        Cell::Text(hit.path.clone()),
    ]
}

fn headers(labels: &ExportLabels) -> Vec<String> {
    COLUMNS
        .iter()
        .enumerate()
        .map(|(i, fallback)| labels.headers.get(i).filter(|h| !h.trim().is_empty()).cloned().unwrap_or_else(|| fallback.to_string()))
        .collect()
}

/// Writes `hits` to `dest` (replacing it) through a temporary file, so a
/// failed export never leaves half a spreadsheet behind.
pub fn write(dest: &Path, format: ExportFormat, hits: &[SearchHit], labels: &ExportLabels) -> Result<()> {
    let rows: Vec<Vec<Cell>> = hits.iter().enumerate().map(|(i, hit)| row(i + 1, hit, labels)).collect();
    let dates: Vec<Vec<String>> = hits.iter().map(|h| vec![if h.modified > 0 { local_text(h.modified) } else { String::new() }]).collect();
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut temp = tempfile_in(parent)?;
    match format {
        ExportFormat::Csv => write_csv(&mut temp.1, &headers(labels), &rows, &dates)?,
        ExportFormat::Xlsx => write_xlsx(&mut temp.1, &sheet_name(&labels.sheet), &headers(labels), &rows)?,
    }
    temp.1.flush()?;
    drop(temp.1);
    if dest.exists() {
        std::fs::remove_file(dest).with_context(|| format!("replace {}", dest.display()))?;
    }
    std::fs::rename(&temp.0, dest).with_context(|| format!("write {}", dest.display()))?;
    Ok(())
}

fn tempfile_in(dir: &Path) -> Result<(std::path::PathBuf, std::fs::File)> {
    for attempt in 0..100u32 {
        let path = dir.join(format!(".zoria-arsiv-export-{}-{attempt}.tmp", std::process::id()));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("create {}", path.display())),
        }
    }
    anyhow::bail!("no temporary file name left in {}", dir.display())
}

/// One CSV field: quoted when it holds `;`, a quote or a line break; a
/// leading `=+-@` is prefixed with `'` so Excel never runs it as a formula.
fn csv_field(text: &str) -> String {
    let mut value = text.to_string();
    if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        value.insert(0, '\'');
    }
    if value.contains([';', '"', '\n', '\r', ',']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value
    }
}

fn write_csv(out: &mut impl Write, headers: &[String], rows: &[Vec<Cell>], dates: &[Vec<String>]) -> Result<()> {
    out.write_all(b"\xEF\xBB\xBF")?;
    let line = |cells: Vec<String>| cells.join(";") + "\r\n";
    out.write_all(line(headers.iter().map(|h| csv_field(h)).collect()).as_bytes())?;
    for (row, date) in rows.iter().zip(dates) {
        let cells = row
            .iter()
            .map(|cell| match cell {
                Cell::Text(text) => csv_field(text),
                Cell::Number(n) => format_number(*n),
                Cell::Date(_) => date.first().cloned().unwrap_or_default(),
                Cell::Empty => String::new(),
            })
            .collect();
        out.write_all(line(cells).as_bytes())?;
    }
    Ok(())
}

fn format_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 { format!("{}", n as i64) } else { format!("{n}") }
}

fn sheet_name(name: &str) -> String {
    let clean: String = name.chars().filter(|c| !matches!(c, '[' | ']' | ':' | '*' | '?' | '/' | '\\')).take(31).collect();
    if clean.trim().is_empty() { "Results".into() } else { clean }
}

/// XML text: escaped, without characters XML 1.0 forbids, cut at Excel's
/// cell limit.
fn xml_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars().take(MAX_CELL_CHARS) {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' | '\n' | '\r' => out.push(ch),
            c if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' => {}
            c => out.push(c),
        }
    }
    out
}

fn column_letter(mut index: usize) -> String {
    let mut name = Vec::new();
    loop {
        name.push(b'A' + (index % 26) as u8);
        if index < 26 {
            break;
        }
        index = index / 26 - 1;
    }
    name.reverse();
    String::from_utf8(name).unwrap_or_default()
}

const WIDTHS: [f64; 10] = [7.0, 40.0, 50.0, 12.0, 14.0, 17.0, 8.0, 10.0, 80.0, 70.0];

fn write_xlsx(out: &mut (impl Write + std::io::Seek), sheet: &str, headers: &[String], rows: &[Vec<Cell>]) -> Result<()> {
    let mut zip = zip::ZipWriter::new(out);
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut put = |name: &str, body: &str| -> Result<()> {
        zip.start_file(name, options)?;
        zip.write_all(body.as_bytes())?;
        Ok(())
    };
    put("[Content_Types].xml", concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">"#,
        r#"<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>"#,
        r#"<Default Extension="xml" ContentType="application/xml"/>"#,
        r#"<Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>"#,
        r#"<Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>"#,
        r#"<Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>"#,
        r#"</Types>"#))?;
    put("_rels/.rels", concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>"#,
        r#"</Relationships>"#))?;
    put("xl/_rels/workbook.xml.rels", concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>"#,
        r#"<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>"#,
        r#"</Relationships>"#))?;
    let last_row = rows.len() + 1;
    let last_col = column_letter(headers.len().max(1) - 1);
    put("xl/workbook.xml", &format!(
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
            r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">"#,
            r#"<sheets><sheet name="{sheet}" sheetId="1" r:id="rId1"/></sheets>"#,
            r#"<definedNames><definedName name="_xlnm._FilterDatabase" localSheetId="0" hidden="1">'{quoted}'!$A$1:${col}${row}</definedName></definedNames>"#,
            r#"</workbook>"#
        ),
        sheet = xml_text(sheet),
        quoted = xml_text(&sheet.replace('\'', "''")),
        col = last_col,
        row = last_row,
    ))?;
    // Styles: 0 default, 1 bold header, 2 date "dd.mm.yyyy hh:mm", 3 thousands.
    put("xl/styles.xml", concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
        r#"<numFmts count="1"><numFmt numFmtId="164" formatCode="dd\.mm\.yyyy\ hh:mm"/></numFmts>"#,
        r#"<fonts count="2"><font><sz val="11"/><name val="Calibri"/></font><font><b/><sz val="11"/><name val="Calibri"/></font></fonts>"#,
        r#"<fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>"#,
        r#"<borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>"#,
        r#"<cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>"#,
        r#"<cellXfs count="4"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>"#,
        r#"<xf numFmtId="0" fontId="1" fillId="0" borderId="0" xfId="0" applyFont="1"/>"#,
        r#"<xf numFmtId="164" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>"#,
        r#"<xf numFmtId="3" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/></cellXfs>"#,
        r#"<cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles>"#,
        r#"</styleSheet>"#))?;
    zip.start_file("xl/worksheets/sheet1.xml", options)?;
    let mut sheet_xml = String::with_capacity(1 << 16);
    sheet_xml.push_str(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#);
    sheet_xml.push_str(r#"<sheetViews><sheetView workbookViewId="0"><pane ySplit="1" topLeftCell="A2" activePane="bottomLeft" state="frozen"/></sheetView></sheetViews><cols>"#);
    for (i, width) in WIDTHS.iter().enumerate().take(headers.len()) {
        sheet_xml.push_str(&format!(r#"<col min="{n}" max="{n}" width="{width}" customWidth="1"/>"#, n = i + 1));
    }
    sheet_xml.push_str("</cols><sheetData><row r=\"1\">");
    for (i, title) in headers.iter().enumerate() {
        sheet_xml.push_str(&format!(r#"<c r="{}1" t="inlineStr" s="1"><is><t xml:space="preserve">{}</t></is></c>"#, column_letter(i), xml_text(title)));
    }
    sheet_xml.push_str("</row>");
    for (r, row) in rows.iter().enumerate() {
        let line = r + 2;
        sheet_xml.push_str(&format!("<row r=\"{line}\">"));
        for (c, cell) in row.iter().enumerate() {
            let at = format!("{}{line}", column_letter(c));
            match cell {
                Cell::Text(text) => sheet_xml.push_str(&format!(r#"<c r="{at}" t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#, xml_text(text))),
                Cell::Number(n) => {
                    let style = if c == 4 { r#" s="3""# } else { "" };
                    sheet_xml.push_str(&format!(r#"<c r="{at}"{style}><v>{}</v></c>"#, format_number(*n)))
                }
                Cell::Date(serial) => sheet_xml.push_str(&format!(r#"<c r="{at}" s="2"><v>{serial:.6}</v></c>"#)),
                Cell::Empty => {}
            }
        }
        sheet_xml.push_str("</row>");
        if sheet_xml.len() > 1 << 20 {
            zip.write_all(sheet_xml.as_bytes())?;
            sheet_xml.clear();
        }
    }
    sheet_xml.push_str(&format!(r#"</sheetData><autoFilter ref="A1:{last_col}{last_row}"/></worksheet>"#));
    zip.write_all(sheet_xml.as_bytes())?;
    zip.finish()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Snippet;
    use crate::model::FileKind;
    use calamine::{open_workbook, Data, Reader, Xlsx};

    fn hit(path: &str, name: &str, snippet: &str) -> SearchHit {
        SearchHit {
            path: path.into(),
            file_name: name.into(),
            folder: "C:\\Arşiv".into(),
            kind: FileKind::Pdf,
            size: 123_456,
            modified: 1_710_237_600,
            page_count: 3,
            low_confidence_pages: 0,
            ocr_pages: 0,
            failed_pages: 0,
            semantic_only: false,
            name_only: false,
            hit_count: 1,
            matched_pages: 1,
            score: 1.0,
            snippets: vec![Snippet { page: Some(1), text: snippet.into(), highlights: vec![] }],
        }
    }

    fn labels() -> ExportLabels {
        ExportLabels {
            sheet: "Sonuçlar".into(),
            headers: vec!["Sıra".into(), "Dosya adı".into()],
            kinds: HashMap::from([("pdf".into(), "PDF belgesi".into())]),
        }
    }

    #[test]
    fn xlsx_round_trips_through_a_reader() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("sonuç.xlsx");
        let hits = vec![hit("C:\\Arşiv\\kira.pdf", "kira.pdf", "kira <sözleşmesi> & ek"), hit("C:\\Arşiv\\b.pdf", "=SUM(A1)", "ğüşıöç")];
        write(&dest, ExportFormat::Xlsx, &hits, &labels()).unwrap();
        let mut book: Xlsx<_> = open_workbook(&dest).unwrap();
        assert_eq!(book.sheet_names(), vec!["Sonuçlar".to_string()]);
        let range = book.worksheet_range("Sonuçlar").unwrap();
        assert_eq!(range.get_size(), (3, 10));
        assert_eq!(range.get_value((0, 0)), Some(&Data::String("Sıra".into())));
        assert_eq!(range.get_value((0, 2)), Some(&Data::String("Folder".into())));
        assert_eq!(range.get_value((1, 1)), Some(&Data::String("kira.pdf".into())));
        assert_eq!(range.get_value((1, 3)), Some(&Data::String("PDF belgesi".into())));
        assert_eq!(range.get_value((1, 4)), Some(&Data::Float(123_456.0)));
        assert_eq!(range.get_value((1, 7)), Some(&Data::Float(2.0)));
        assert_eq!(range.get_value((1, 8)), Some(&Data::String("kira <sözleşmesi> & ek".into())));
        // A formula-looking name stays text in xlsx (inline string).
        assert_eq!(range.get_value((2, 1)), Some(&Data::String("=SUM(A1)".into())));
        assert!(matches!(range.get_value((1, 5)), Some(Data::DateTime(_))));
        assert!(!dir.path().read_dir().unwrap().any(|e| e.unwrap().file_name().to_string_lossy().ends_with(".tmp")));
    }

    #[test]
    fn csv_is_excel_friendly() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("a.csv");
        let hits = vec![hit("C:\\x;y.pdf", "x;y.pdf", "\"tırnak\"\nsatır"), hit("C:\\b.pdf", "=cmd", "-")];
        write(&dest, ExportFormat::Csv, &hits, &labels()).unwrap();
        let bytes = std::fs::read(&dest).unwrap();
        assert!(bytes.starts_with(b"\xEF\xBB\xBF"));
        let text = String::from_utf8(bytes[3..].to_vec()).unwrap();
        let lines: Vec<&str> = text.split("\r\n").collect();
        assert!(lines[0].starts_with("Sıra;Dosya adı;Folder;Kind;"));
        assert!(lines[1].starts_with("1;\"x;y.pdf\";C:\\Arşiv;PDF belgesi;123456;"));
        assert!(text.contains("\"\"\"tırnak\"\" satır\""), "{text}");
        assert!(lines[2].starts_with("2;'=cmd;"));
    }

    #[test]
    fn replaces_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("a.csv");
        std::fs::write(&dest, "eski").unwrap();
        write(&dest, ExportFormat::Csv, &[hit("C:\\a.pdf", "a.pdf", "yeni")], &labels()).unwrap();
        assert!(std::fs::read_to_string(&dest).unwrap().contains("yeni"));
    }

    #[test]
    fn helpers() {
        assert_eq!(column_letter(0), "A");
        assert_eq!(column_letter(25), "Z");
        assert_eq!(column_letter(26), "AA");
        assert_eq!(sheet_name("a/b:c*?"), "abc");
        assert_eq!(xml_text("a\u{1}b<"), "ab&lt;");
        assert_eq!(excel_serial(0, 0), 25_569.0);
        assert_eq!(ExportFormat::parse("XLSX"), Some(ExportFormat::Xlsx));
    }
}
