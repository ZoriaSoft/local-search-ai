//! Data types shared by extraction, indexing and the Tauri boundary.
//! Field names serialize as camelCase to match docs/API.md.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileKind {
    Pdf,
    Image,
    Word,
    Excel,
    Text,
    /// `.log` files: plain text like `Text`, but a kind of its own because
    /// logs can be huge and noisy; new folders leave it off.
    Log,
    /// Slides: `.pptx`, `.ppt`, `.odp` (one page per slide).
    Presentation,
    /// Saved e-mails (`.eml`, Outlook `.msg`) with their attachments.
    Email,
    /// Turkish official documents: UYAP `.udf`, e-Yazışma `.eyp` packages.
    Official,
    /// Archives (`.zip`, `.rar`, `.7z`): a listing of their members, then
    /// each member the app reads with its own reader.
    Archive,
}

impl FileKind {
    /// Every kind, in the order the UI lists them.
    pub const ALL: [FileKind; 10] = [
        FileKind::Pdf,
        FileKind::Image,
        FileKind::Word,
        FileKind::Excel,
        FileKind::Presentation,
        FileKind::Official,
        FileKind::Email,
        FileKind::Archive,
        FileKind::Text,
        FileKind::Log,
    ];

    /// The default selection: every kind except `Log`. A folder with no
    /// stored selection indexes these (so folders added before `Log` existed
    /// keep exactly what they had).
    pub const DEFAULT: [FileKind; 9] = [
        FileKind::Pdf,
        FileKind::Image,
        FileKind::Word,
        FileKind::Excel,
        FileKind::Presentation,
        FileKind::Official,
        FileKind::Email,
        FileKind::Archive,
        FileKind::Text,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            FileKind::Pdf => "pdf",
            FileKind::Image => "image",
            FileKind::Word => "word",
            FileKind::Excel => "excel",
            FileKind::Text => "text",
            FileKind::Log => "log",
            FileKind::Presentation => "presentation",
            FileKind::Email => "email",
            FileKind::Official => "official",
            FileKind::Archive => "archive",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pdf" => Some(FileKind::Pdf),
            "image" => Some(FileKind::Image),
            "word" => Some(FileKind::Word),
            "excel" => Some(FileKind::Excel),
            "text" => Some(FileKind::Text),
            "log" => Some(FileKind::Log),
            "presentation" => Some(FileKind::Presentation),
            "email" => Some(FileKind::Email),
            "official" => Some(FileKind::Official),
            "archive" => Some(FileKind::Archive),
            _ => None,
        }
    }

    /// Supported extensions. Word/PowerPoint 97-2003 (.doc/.ppt) are read with
    /// the pure-Rust `undoc` crate, Outlook .msg with `msg_parser`.
    pub fn from_path(path: &std::path::Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "pdf" => Some(FileKind::Pdf),
            "png" | "jpg" | "jpeg" | "tif" | "tiff" | "bmp" => Some(FileKind::Image),
            "docx" | "doc" | "odt" | "rtf" => Some(FileKind::Word),
            "xlsx" | "xlsm" | "xls" | "ods" => Some(FileKind::Excel),
            "pptx" | "ppt" | "odp" => Some(FileKind::Presentation),
            "udf" | "eyp" => Some(FileKind::Official),
            "eml" | "msg" | "pst" => Some(FileKind::Email),
            "zip" | "rar" | "7z" => Some(FileKind::Archive),
            "txt" | "csv" | "md" | "json" | "xml" | "html" | "htm" => Some(FileKind::Text),
            "log" => Some(FileKind::Log),
            _ => None,
        }
    }
}

/// A word on a page image, as fractions (0..1) of the page's width and
/// height, so it scales with any rendered size of the page.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WordBox {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextSource {
    TextLayer,
    Ocr,
    Native,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageText {
    pub index: usize,
    pub text: String,
    pub source: TextSource,
    /// Mean OCR word confidence 0..1, only for OCR pages.
    pub confidence: Option<f32>,
    /// Set when this page could not be read (render or OCR failure); the
    /// page then carries empty text and the rest of the document still counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl PageText {
    pub fn new(index: usize, text: String, source: TextSource, confidence: Option<f32>) -> Self {
        Self { index, text, source, confidence, error: None }
    }

    /// A page that could not be read; kept so page numbering stays intact.
    pub fn failed(index: usize, error: String) -> Self {
        Self { index, text: String::new(), source: TextSource::Ocr, confidence: None, error: Some(error) }
    }

    pub fn is_failed(&self) -> bool {
        self.error.is_some()
    }
}

#[derive(Clone, Debug)]
pub struct ExtractedDocument {
    pub kind: FileKind,
    pub pages: Vec<PageText>,
    /// Tesseract language its OCR pages were read with (`None` when no page
    /// went through OCR). A file read with another language than the
    /// current setting is read again (see `Catalog::is_current`).
    pub ocr_language: Option<String>,
    /// Properties the file itself records (PDF info, Office core
    /// properties); searched with `yazar:` and `konu:`.
    pub meta: DocMeta,
}

/// Document properties kept in the catalog next to the pages.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocMeta {
    pub author: Option<String>,
    pub title: Option<String>,
}

impl DocMeta {
    pub fn is_empty(&self) -> bool {
        self.author.is_none() && self.title.is_none()
    }

    /// Trimmed, length-capped, and `None` for blank values.
    pub fn new(author: Option<&str>, title: Option<&str>) -> Self {
        let clean = |value: Option<&str>| {
            value
                .map(|v| v.trim().chars().take(500).collect::<String>())
                .filter(|v| !v.is_empty())
        };
        Self { author: clean(author), title: clean(title) }
    }
}

impl ExtractedDocument {
    pub fn new(kind: FileKind, pages: Vec<PageText>) -> Self {
        Self { kind, pages, ocr_language: None, meta: DocMeta::default() }
    }

    /// Pages whose text came from OCR (failed pages produced no text).
    pub fn ocr_pages(&self) -> usize {
        self.pages.iter().filter(|p| p.source == TextSource::Ocr && !p.is_failed()).count()
    }

    pub fn failed_pages(&self) -> usize {
        self.pages.iter().filter(|p| p.is_failed()).count()
    }

    pub fn low_confidence_pages(&self, floor: f32) -> usize {
        self.pages
            .iter()
            .filter(|p| is_low_confidence(p, floor))
            .count()
    }
}

/// OCR pages under the confidence floor. Failed pages are reported as failed,
/// not as low-confidence.
pub fn is_low_confidence(page: &PageText, floor: f32) -> bool {
    page.source == TextSource::Ocr && !page.is_failed() && page.confidence.map_or(true, |c| c < floor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_pages_are_neither_ocr_text_nor_low_confidence() {
        let document = ExtractedDocument {
            kind: FileKind::Pdf,
            pages: vec![
                PageText::new(0, "metin".into(), TextSource::Ocr, Some(0.3)),
                PageText::failed(1, "render failed".into()),
                PageText::new(2, "katman".into(), TextSource::TextLayer, None),
            ],
            ocr_language: None,
            meta: DocMeta::default(),
        };
        assert_eq!(document.ocr_pages(), 1);
        assert_eq!(document.failed_pages(), 1);
        assert_eq!(document.low_confidence_pages(0.6), 1);
        assert!(!is_low_confidence(&document.pages[1], 0.6));
    }

    #[test]
    fn plain_text_extensions_and_logs_have_their_kinds() {
        let kind = |name: &str| FileKind::from_path(std::path::Path::new(name));
        for name in ["a.txt", "b.CSV", "c.md", "d.json", "e.Xml"] {
            assert_eq!(kind(name), Some(FileKind::Text), "{name}");
        }
        assert_eq!(kind("app.log"), Some(FileKind::Log));
        assert_eq!(kind("APP.LOG"), Some(FileKind::Log));
        assert_eq!(kind("x.dot"), None);
        assert_eq!(kind("x.pps"), None);
        for (name, expected) in [
            ("a.odt", FileKind::Word),
            ("a.RTF", FileKind::Word),
            ("a.xls", FileKind::Excel),
            ("a.ods", FileKind::Excel),
            ("a.pptx", FileKind::Presentation),
            ("a.odp", FileKind::Presentation),
            ("a.udf", FileKind::Official),
            ("a.EYP", FileKind::Official),
            ("a.eml", FileKind::Email),
            ("a.doc", FileKind::Word),
            ("a.DOC", FileKind::Word),
            ("a.ppt", FileKind::Presentation),
            ("a.msg", FileKind::Email),
            ("a.MSG", FileKind::Email),
            ("posta.pst", FileKind::Email),
            ("a.html", FileKind::Text),
            ("a.htm", FileKind::Text),
            ("a.zip", FileKind::Archive),
            ("a.RAR", FileKind::Archive),
            ("a.7z", FileKind::Archive),
        ] {
            assert_eq!(kind(name), Some(expected), "{name}");
        }
        for k in FileKind::ALL {
            assert_eq!(FileKind::parse(k.as_str()), Some(k));
        }
        assert_eq!(FileKind::parse("log"), Some(FileKind::Log));
        assert_eq!(FileKind::Log.as_str(), "log");
        assert!(!FileKind::DEFAULT.contains(&FileKind::Log), "logs are opt-in");
        assert!(FileKind::DEFAULT.iter().all(|k| FileKind::ALL.contains(k)));
    }
}
