//! Outlook data files (.pst). Page 1 lists the folders with their item
//! counts; then each item (e-mail, appointment, contact …) is a page laid
//! out like an MSG: its folder, the "From:", "To:", "Cc:", "Date:" and
//! "Subject:" lines, a blank line and the body; its attachments follow,
//! each read with its own reader.
//!
//! Read in-process by `outlook-pst` (Microsoft, MIT) from a read-only
//! handle, so a mailbox that Outlook has open is read as it is on disk and
//! never changed. OST caches of Outlook 2013 and later use a page format
//! the crate does not read, so only .pst files are opened.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;

use anyhow::{bail, Context, Result};
use outlook_pst::ltp::prop_context::PropertyValue;
use outlook_pst::messaging::attachment::{AnsiAttachment, Attachment as _, AttachmentData, UnicodeAttachment};
use outlook_pst::messaging::message::{AnsiMessage, Message, UnicodeMessage};
use outlook_pst::messaging::store::{AnsiStore, EntryId, Store, UnicodeStore};
use outlook_pst::ndb::node_id::NodeId;
use outlook_pst::{AnsiPstFile, PstReader, UnicodePstFile};

use super::archives::{readable_member, Budget};
use super::super::{check_cancel, Extractor, OcrSetup};
use super::{html_to_text, renumber, rtf_to_text, Carried};
use crate::model::{PageText, TextSource};

/// Items read from one mailbox; the rest are counted on a failed page.
const MAX_MAILBOX_ITEMS: usize = 20_000;
/// Item text kept from one mailbox (attachments are bounded by `Budget`).
const MAX_MAILBOX_TEXT_BYTES: usize = 256 * 1024 * 1024;

impl Extractor {
    pub(crate) fn mailbox(&self, path: &Path, ocr: &OcrSetup, cancel: &AtomicBool) -> Result<Vec<PageText>> {
        check_cancel(cancel)?;
        // A complex binary format read by a young crate: a malformed file
        // fails alone instead of taking the indexing run with it.
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.read_mailbox(path, ocr, cancel))) {
            Ok(result) => result.map(renumber),
            Err(_) => bail!("Outlook data file reader panicked on malformed input"),
        }
    }

    fn read_mailbox(&self, path: &Path, ocr: &OcrSetup, cancel: &AtomicBool) -> Result<Vec<PageText>> {
        let mailbox = Mailbox::open(path)?;
        let folders = mailbox.folders(cancel)?;
        let listing: Vec<String> = folders.iter().map(|f| format!("{} ({})", f.path, f.items.len())).collect();
        let mut pages = vec![PageText::new(0, listing.join("\n"), TextSource::Native, None)];
        let total: usize = folders.iter().map(|f| f.items.len()).sum();
        let mut budget = Budget::new();
        let mut items = 0usize;
        let mut text_bytes = 0usize;
        'folders: for folder in &folders {
            for entry in &folder.items {
                check_cancel(cancel)?;
                if items >= MAX_MAILBOX_ITEMS || text_bytes >= MAX_MAILBOX_TEXT_BYTES {
                    pages.push(PageText::failed(0, format!("{} more items not read: the mailbox exceeds the read limit", total - items)));
                    break 'folders;
                }
                items += 1;
                let mut want = |a: AttachmentInfo<'_>| readable_member(a.name) && budget.next().is_some_and(|limit| a.size <= limit as u64);
                let item = match mailbox.item(entry, &folder.path, &mut want) {
                    Ok(item) => item,
                    Err(error) => {
                        pages.push(PageText::failed(0, format!("{}: an item could not be read: {error:#}", folder.path)));
                        continue;
                    }
                };
                text_bytes += item.text.len();
                pages.push(PageText::new(0, item.text, TextSource::Native, None));
                let mut carried = Vec::new();
                for attachment in item.attachments {
                    match attachment {
                        MailAttachment::Message { name, text } => {
                            text_bytes += text.len();
                            pages.push(PageText::new(0, format!("{name}\n\n{text}"), TextSource::Native, None));
                        }
                        MailAttachment::File { name, bytes } => match budget.next() {
                            Some(limit) if bytes.len() <= limit => {
                                budget.spend(bytes.len());
                                carried.push(Carried { name, bytes });
                            }
                            _ => pages.push(PageText::failed(0, format!("{name}: attachment exceeds the size limit"))),
                        },
                        MailAttachment::Failed { name, error } => pages.push(PageText::failed(0, format!("{name}: {error}"))),
                    }
                }
                self.append_carried(&mut pages, carried, ocr, cancel)?;
            }
        }
        Ok(pages)
    }
}

/// An open PST/OST, read-only: `UnicodePstFile::open` would also open the
/// file for writing (which Outlook, holding it, refuses), so the reader is
/// built from a read handle.
struct Mailbox {
    store: Pst,
}

enum Pst {
    Unicode(Rc<UnicodeStore>),
    Ansi(Rc<AnsiStore>),
}

/// A folder (its path under the mailbox root) and its items.
struct MailFolder {
    pub path: String,
    pub items: Vec<EntryId>,
}

/// One item: headers and body as text, then its attachments.
struct MailItem {
    pub text: String,
    pub attachments: Vec<MailAttachment>,
}

enum MailAttachment {
    File { name: String, bytes: Vec<u8> },
    /// An attached e-mail, as its text (its own attachments are not read).
    Message { name: String, text: String },
    Failed { name: String, error: String },
}

/// An attachment before its content is read: what `want` decides on.
struct AttachmentInfo<'a> {
    pub name: &'a str,
    pub size: u64,
}

const PR_SUBJECT: u16 = 0x0037;
const PR_CLIENT_SUBMIT_TIME: u16 = 0x0039;
const PR_SENT_REPRESENTING_NAME: u16 = 0x0042;
const PR_SENDER_NAME: u16 = 0x0C1A;
const PR_SENDER_EMAIL_ADDRESS: u16 = 0x0C1F;
const PR_DISPLAY_CC: u16 = 0x0E03;
const PR_DISPLAY_TO: u16 = 0x0E04;
const PR_MESSAGE_DELIVERY_TIME: u16 = 0x0E06;
const PR_ATTACH_SIZE: u16 = 0x0E20;
const PR_BODY: u16 = 0x1000;
const PR_RTF_COMPRESSED: u16 = 0x1009;
const PR_HTML: u16 = 0x1013;
const PR_DISPLAY_NAME: u16 = 0x3001;
const PR_CREATION_TIME: u16 = 0x3007;
const PR_ATTACH_FILENAME: u16 = 0x3704;
const PR_ATTACH_METHOD: u16 = 0x3705;
const PR_ATTACH_LONG_FILENAME: u16 = 0x3707;
const PR_ATTACH_CONTENT_ID: u16 = 0x3712;
const PR_INTERNET_CPID: u16 = 0x3FDE;
const PR_MESSAGE_CODEPAGE: u16 = 0x3FFD;
const PR_SENDER_SMTP_ADDRESS: u16 = 0x5D01;
/// Attachment methods ([MS-OXCMSG] PidTagAttachMethod).
const ATTACH_EMBEDDED_MSG: i32 = 5;
const ATTACH_OLE: i32 = 6;

/// Folders deeper than this are not walked (a damaged hierarchy can loop).
const MAX_FOLDER_DEPTH: usize = 64;
const MAX_FOLDERS: usize = 10_000;

impl Mailbox {
    fn open(path: &Path) -> Result<Self> {
        let reader = || -> Result<Box<dyn PstReader>> { Ok(Box::new(BufReader::new(File::open(path)?))) };
        let store = match UnicodePstFile::read_from(reader()?) {
            Ok(file) => Pst::Unicode(UnicodeStore::read(Rc::new(file)).context("Not a readable Outlook data file")?),
            Err(_) => {
                let file = AnsiPstFile::read_from(reader()?).context("Not a readable Outlook data file")?;
                Pst::Ansi(AnsiStore::read(Rc::new(file)).context("Not a readable Outlook data file")?)
            }
        };
        Ok(Self { store })
    }

    fn store(&self) -> Rc<dyn Store> {
        match &self.store {
            Pst::Unicode(store) => store.clone(),
            Pst::Ansi(store) => store.clone(),
        }
    }

    /// Every folder under the mailbox root ("Inbox", "Inbox/Projeler" …),
    /// depth first, with the entry ids of its items.
    fn folders(&self, cancel: &AtomicBool) -> Result<Vec<MailFolder>> {
        let store = self.store();
        let root = store.properties().ipm_sub_tree_entry_id().context("Not a readable Outlook data file")?;
        let mut folders = Vec::new();
        let mut stack = vec![(root, String::new(), 0usize)];
        while let Some((entry, path, depth)) = stack.pop() {
            check_cancel(cancel)?;
            let Ok(folder) = store.open_folder(&entry) else { continue };
            if depth > 0 {
                let mut items = Vec::new();
                if let Some(contents) = folder.contents_table() {
                    for row in contents.rows_matrix() {
                        if let Ok(id) = store.properties().make_entry_id(NodeId::from(u32::from(row.id()))) {
                            items.push(id);
                        }
                    }
                }
                folders.push(MailFolder { path: path.clone(), items });
                if folders.len() >= MAX_FOLDERS {
                    break;
                }
            }
            if depth >= MAX_FOLDER_DEPTH {
                continue;
            }
            let Some(hierarchy) = folder.hierarchy_table() else { continue };
            let mut children = Vec::new();
            for row in hierarchy.rows_matrix() {
                let Ok(id) = store.properties().make_entry_id(NodeId::from(u32::from(row.id()))) else { continue };
                let name = store
                    .open_folder(&id)
                    .ok()
                    .and_then(|f| f.properties().display_name().ok())
                    .unwrap_or_default();
                let name = name.trim().replace('/', "∕");
                let child = if path.is_empty() { name } else { format!("{path}/{name}") };
                children.push((id, child, depth + 1));
            }
            // Popped in their own order.
            stack.extend(children.into_iter().rev());
        }
        Ok(folders)
    }

    /// One item, its file attachments read only when `want` says so (their
    /// name and declared size come from the attachment table, so a skipped
    /// attachment is never loaded).
    fn item(&self, entry: &EntryId, folder: &str, want: &mut dyn FnMut(AttachmentInfo<'_>) -> bool) -> Result<MailItem> {
        macro_rules! read {
            ($store:expr, $message:ty, $attachment:ty) => {{
                let message = <$message>::read($store.clone(), entry, None)?;
                let text = item_text(message.as_ref(), Some(folder));
                let mut attachments = Vec::new();
                if let Some(table) = message.attachment_table() {
                    let table = table.clone();
                    let columns = table.context().columns();
                    for row in table.rows_matrix() {
                        let Ok(values) = row.columns(table.context()) else { continue };
                        let column = |id: u16| {
                            let at = columns.iter().position(|c| c.prop_id() == id)?;
                            let value = values.get(at)?.as_ref()?;
                            table.read_column(value, columns[at].prop_type()).ok()
                        };
                        let code_page = None;
                        let name = [PR_ATTACH_LONG_FILENAME, PR_ATTACH_FILENAME, PR_DISPLAY_NAME]
                            .into_iter()
                            .filter_map(|id| column(id).and_then(|v| prop_text(&v, code_page)))
                            .map(|n| n.trim().to_string())
                            .find(|n| !n.is_empty())
                            .unwrap_or_else(|| format!("attachment-{}", attachments.len() + 1));
                        let method = column(PR_ATTACH_METHOD).and_then(|v| prop_int(&v));
                        if method == Some(ATTACH_OLE) {
                            continue;
                        }
                        let inline = column(PR_ATTACH_CONTENT_ID)
                            .and_then(|v| prop_text(&v, code_page))
                            .is_some_and(|cid| !cid.trim().is_empty());
                        let size = column(PR_ATTACH_SIZE).and_then(|v| prop_int(&v)).unwrap_or(0).max(0) as u64;
                        let embedded = method == Some(ATTACH_EMBEDDED_MSG);
                        if !embedded && (inline || !want(AttachmentInfo { name: &name, size })) {
                            continue;
                        }
                        let node = NodeId::from(u32::from(row.id()));
                        match <$attachment>::read(message.clone(), node, None) {
                            Ok(attachment) => match attachment.data() {
                                Some(AttachmentData::Binary(bytes)) => {
                                    attachments.push(MailAttachment::File { name, bytes: bytes.buffer().to_vec() })
                                }
                                Some(AttachmentData::Message(inner)) => {
                                    attachments.push(MailAttachment::Message { name, text: item_text(inner.as_ref(), None) })
                                }
                                None => {}
                            },
                            // Like an MSG: an attached message that cannot be read is named, not failed.
                            Err(_) if embedded => {
                                attachments.push(MailAttachment::Message { name, text: "(attached message)".into() })
                            }
                            Err(error) => attachments.push(MailAttachment::Failed { name, error: error.to_string() }),
                        }
                    }
                }
                MailItem { text, attachments }
            }};
        }
        Ok(match &self.store {
            Pst::Unicode(store) => read!(store, UnicodeMessage, UnicodeAttachment),
            Pst::Ansi(store) => read!(store, AnsiMessage, AnsiAttachment),
        })
    }
}

fn prop_int(value: &PropertyValue) -> Option<i32> {
    match value {
        PropertyValue::Integer32(value) => Some(*value),
        _ => None,
    }
}

/// 8-bit strings are in the item's code page; Turkish Windows (1254) when
/// it names none.
fn decode(bytes: &[u8], code_page: Option<u16>) -> String {
    let encoding = code_page.and_then(codepage::to_encoding).unwrap_or(encoding_rs::WINDOWS_1254);
    encoding.decode(bytes).0.into_owned()
}

fn prop_text(value: &PropertyValue, code_page: Option<u16>) -> Option<String> {
    let text = match value {
        PropertyValue::Unicode(value) => value.to_string(),
        PropertyValue::String8(value) => decode(value.buffer(), code_page),
        _ => return None,
    };
    Some(text.trim_end_matches('\0').to_string())
}

/// FILETIME (100 ns since 1601) as RFC 3339.
fn prop_time(value: &PropertyValue) -> Option<String> {
    let PropertyValue::Time(ticks) = value else { return None };
    let seconds = ticks.div_euclid(10_000_000) - 11_644_473_600;
    chrono::DateTime::from_timestamp(seconds, 0).map(|t| t.to_rfc3339())
}

/// The same layout as an MSG/EML page: "From:", "To:", "Cc:", "Date:",
/// "Subject:" lines (field search reads them), a blank line, the body.
/// A mailbox item also names its folder first.
fn item_text(message: &dyn Message, folder: Option<&str>) -> String {
    let properties = message.properties();
    let int = |id: u16| properties.get(id).and_then(prop_int).and_then(|v| u16::try_from(v).ok());
    let code_page = int(PR_MESSAGE_CODEPAGE).or_else(|| int(PR_INTERNET_CPID));
    let text = |id: u16| {
        properties
            .get(id)
            .and_then(|v| prop_text(v, code_page))
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
    };
    let mut lines = Vec::new();
    if let Some(folder) = folder {
        lines.push(format!("Folder: {folder}"));
    }
    let name = text(PR_SENDER_NAME).or_else(|| text(PR_SENT_REPRESENTING_NAME));
    // Exchange-internal senders carry an X.500 path, not an address.
    let email = text(PR_SENDER_SMTP_ADDRESS).or_else(|| text(PR_SENDER_EMAIL_ADDRESS)).filter(|e| !e.starts_with('/'));
    let from = match (name, email) {
        (Some(name), Some(email)) if !name.eq_ignore_ascii_case(&email) => format!("{name} <{email}>"),
        (Some(name), _) => name,
        (None, Some(email)) => email,
        (None, None) => String::new(),
    };
    if !from.is_empty() {
        lines.push(format!("From: {from}"));
    }
    for (label, id) in [("To", PR_DISPLAY_TO), ("Cc", PR_DISPLAY_CC)] {
        if let Some(value) = text(id) {
            lines.push(format!("{label}: {value}"));
        }
    }
    let date = [PR_MESSAGE_DELIVERY_TIME, PR_CLIENT_SUBMIT_TIME, PR_CREATION_TIME]
        .into_iter()
        .find_map(|id| properties.get(id).and_then(prop_time));
    if let Some(date) = date {
        lines.push(format!("Date: {date}"));
    }
    if let Some(subject) = text(PR_SUBJECT) {
        // A subject with a prefix ("RE: ") starts with 0x01 and the prefix length.
        let subject = if subject.starts_with('\u{1}') { subject.chars().skip(2).collect() } else { subject };
        if !subject.trim().is_empty() {
            lines.push(format!("Subject: {}", subject.trim()));
        }
    }
    let body = text(PR_BODY)
        .or_else(|| match properties.get(PR_HTML)? {
            PropertyValue::Binary(html) => Some(html_to_text(&decode(html.buffer(), int(PR_INTERNET_CPID).or(code_page)))),
            other => prop_text(other, code_page).map(|html| html_to_text(&html)),
        })
        .or_else(|| match properties.get(PR_RTF_COMPRESSED)? {
            PropertyValue::Binary(rtf) => compressed_rtf::decompress_rtf(rtf.buffer()).ok().map(|rtf| rtf_to_text(rtf.as_bytes())),
            _ => None,
        })
        .unwrap_or_default();
    format!("{}\n\n{}", lines.join("\n"), body.trim())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::model::FileKind;

    /// java-libpst's test mailbox (Apache-2.0): an appointment with two
    /// exception items, a contact and a distribution list.
    const MAILBOX: &[u8] = include_bytes!("../tests/fixtures/dist-list.pst");

    fn extractor(dir: &Path) -> Extractor {
        let ocr = crate::ocr::OcrConfig {
            binary: dir.join("missing-tesseract"),
            tessdata: dir.to_path_buf(),
            language: "tur".into(),
            timeout: Duration::from_secs(5),
            threads: 1,
        };
        Extractor::new(&dir.join("no-pdfium"), ocr, dir.join("scratch"), 1)
    }

    #[test]
    fn mailbox_items_are_pages_with_their_folder_and_headers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("posta.pst");
        std::fs::write(&path, MAILBOX).unwrap();
        let document = extractor(dir.path()).extract(&path).unwrap();
        assert_eq!(document.kind, FileKind::Email);
        let texts: Vec<String> =
            document.pages.iter().map(|p| p.error.clone().map_or_else(|| p.text.clone(), |e| format!("ERR {e}"))).collect();
        assert!(texts[0].lines().any(|l| l == "Inbox (0)") && texts[0].lines().any(|l| l == "Contacts (2)"), "{texts:?}");
        assert_eq!(
            texts[1],
            "Folder: Calendar\nFrom: Unknown\nDate: 2016-08-02T00:27:12+00:00\nSubject: Test appointment\n\nThis is a complete test"
        );
        // The appointment's exceptions are attached messages without content.
        assert_eq!(texts[2], "Untitled\n\n(attached message)");
        assert!(texts.iter().any(|t| t.starts_with("Folder: Contacts\n") && t.contains("Subject: contact name 1")), "{texts:?}");
        // The distribution list is an item the crate cannot open.
        assert!(texts.iter().any(|t| t.starts_with("ERR Contacts: an item could not be read")), "{texts:?}");
        let fields = crate::fields::doc_fields(&path.to_string_lossy(), &document);
        assert_eq!(fields.title, ["Test appointment", "contact name 1"]);
        assert_eq!(fields.sender, ["Unknown"]);
    }

    #[test]
    fn a_damaged_mailbox_fails_as_damaged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bozuk.pst");
        let mut bytes = MAILBOX[..4096].to_vec();
        bytes[0..4].copy_from_slice(b"XXXX");
        std::fs::write(&path, bytes).unwrap();
        let error = extractor(dir.path()).extract(&path).unwrap_err();
        assert_eq!(crate::catalog::failure_reason(&format!("{error:#}")), "damaged", "{error:#}");
    }
}
