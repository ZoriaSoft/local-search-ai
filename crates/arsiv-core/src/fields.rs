//! What field search (`ad:`, `klasör:`, `konu:`, `kimden:` …) looks in, for
//! one document. Everything comes from the path, the stored page text and
//! the document's own properties, so a rebuilt index gets the same fields
//! without reading any file again.

use crate::model::{ExtractedDocument, FileKind};

/// Lines read from the top of the first page for a "Konu:" line; official
/// letters put it within the first few dozen.
const SUBJECT_SCAN_LINES: usize = 60;
const MAX_FIELD_CHARS: usize = 1_000;
/// Item pages of a mailbox (.pst) whose headers are read; each value is
/// kept once, so this bounds the work on a big mailbox.
const MAX_MAILBOX_HEADER_PAGES: usize = 2_000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DocFields {
    pub name: String,
    pub folder: String,
    pub author: Vec<String>,
    pub title: Vec<String>,
    pub sender: Vec<String>,
    pub recipient: Vec<String>,
}

/// `C:\Arşiv\2024\kira.pdf` → (`C:\Arşiv\2024`, `kira.pdf`).
pub fn split_path(path: &str) -> (&str, &str) {
    match path.rfind(['\\', '/']) {
        Some(at) => (&path[..at], &path[at + 1..]),
        None => ("", path),
    }
}

fn clip(value: &str) -> String {
    value.trim().chars().take(MAX_FIELD_CHARS).collect()
}

fn push(list: &mut Vec<String>, value: &str) {
    let value = clip(value);
    if !value.is_empty() && !list.contains(&value) {
        list.push(value);
    }
}

/// `Konu : Kira artışı` → `Kira artışı` (any case, Turkish İ/ı aware).
fn subject_line(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let mut chars = trimmed.char_indices();
    let mut word = String::new();
    for (_, ch) in chars.by_ref().take(4) {
        word.push(ch);
    }
    if crate::turkish::ascii_fold(&crate::turkish::turkish_lower(&word)) != "konu" {
        return None;
    }
    let rest = trimmed[word.len()..].trim_start();
    let rest = rest.strip_prefix(':')?;
    let rest = rest.trim();
    (!rest.is_empty()).then_some(rest)
}

pub fn doc_fields(path: &str, document: &ExtractedDocument) -> DocFields {
    let (folder, name) = split_path(path);
    let mut fields = DocFields { name: name.to_string(), folder: folder.to_string(), ..DocFields::default() };
    if let Some(author) = &document.meta.author {
        push(&mut fields.author, author);
    }
    if let Some(title) = &document.meta.title {
        push(&mut fields.title, title);
    }
    let Some(first) = document.pages.iter().find(|p| !p.is_failed()) else {
        return fields;
    };
    if document.kind == FileKind::Email {
        // The extractor writes the headers first, then a blank line. A
        // mailbox lists its folders on page 1 and writes one such page per
        // item, each opening with its folder.
        let mailbox = name.to_lowercase().ends_with(".pst");
        let heads: Vec<&str> = if mailbox {
            document
                .pages
                .iter()
                .filter(|p| !p.is_failed() && p.text.starts_with("Folder: "))
                .take(MAX_MAILBOX_HEADER_PAGES)
                .map(|p| p.text.as_str())
                .collect()
        } else {
            vec![first.text.as_str()]
        };
        for head in heads {
            for line in head.lines().take_while(|l| !l.trim().is_empty()) {
                if let Some((label, value)) = line.split_once(':') {
                    match label.trim() {
                        "From" => push(&mut fields.sender, value),
                        "To" | "Cc" => push(&mut fields.recipient, value),
                        "Subject" => push(&mut fields.title, value),
                        _ => {}
                    }
                }
            }
        }
    }
    for line in first.text.lines().take(SUBJECT_SCAN_LINES) {
        if let Some(subject) = subject_line(line) {
            push(&mut fields.title, subject);
            break;
        }
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DocMeta, PageText, TextSource};

    fn document(kind: FileKind, text: &str) -> ExtractedDocument {
        ExtractedDocument::new(kind, vec![PageText::new(0, text.into(), TextSource::Native, None)])
    }

    #[test]
    fn email_headers_and_path() {
        let doc = document(
            FileKind::Email,
            "From: Ayşe Kaya <ayse@example.com>\nTo: Ali <ali@example.com>\nCc: Veli <veli@example.com>\nSubject: Kira artışı\n\nMerhaba\nTo: bu bir gövde satırı",
        );
        let fields = doc_fields(r"D:\Arşiv\Posta\ileti.eml", &doc);
        assert_eq!(fields.name, "ileti.eml");
        assert_eq!(fields.folder, r"D:\Arşiv\Posta");
        assert_eq!(fields.sender, ["Ayşe Kaya <ayse@example.com>"]);
        assert_eq!(fields.recipient, ["Ali <ali@example.com>", "Veli <veli@example.com>"]);
        assert_eq!(fields.title, ["Kira artışı"]);
    }

    #[test]
    fn official_letter_subject_and_properties() {
        let mut doc = document(FileKind::Pdf, "T.C.\nANKARA VALİLİĞİ\nSayı : E-123\nKONU : Bina bakım onarımı\n\nİlgi yazı");
        doc.meta = DocMeta { author: Some("Mehmet".into()), title: Some("Bakım".into()) };
        let fields = doc_fields("/arsiv/yazi.pdf", &doc);
        assert_eq!(fields.author, ["Mehmet"]);
        assert_eq!(fields.title, ["Bakım", "Bina bakım onarımı"]);
        assert!(fields.sender.is_empty());
        assert_eq!(subject_line("Konusu: yok"), None);
        assert_eq!(subject_line("konu:"), None);
    }
}
