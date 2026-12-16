//! ZIP, 7z and RAR archives. Page 1 lists every member, so a name inside
//! an archive is found even when its content is not read; then each member
//! the app can read follows with its own reader, its file name heading its
//! first page (the same layout as EYP packages and e-mails). Archives inside
//! an archive are listed, not opened. A member can be written out again by
//! its page (`member_for_page`, `extract_member`) to open it.
//!
//! ZIP and 7z are read in-process by pure-Rust crates (`zip`, MIT;
//! `sevenz-rust2`, Apache-2.0). RAR is read by the `tar.exe` (bsdtar,
//! libarchive, BSD) that ships with Windows 10 1803 and later: libarchive
//! has its own RAR 4/5 reader, so no unrar code (whose licence forbids
//! reuse in archivers) is bundled.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};

use super::{renumber, Carried, MAX_CARRIED_FILE_BYTES};
use super::super::{check_cancel, read_bounded, unique, Extractor, OcrSetup};
use crate::model::{FileKind, PageText, TextSource};
use crate::ocr::Cancelled;

/// Archives are streamed member by member, so they may be bigger than the
/// other containers.
const MAX_ARCHIVE_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Unpacked bytes read from one archive, all members together.
const MAX_ARCHIVE_UNPACKED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Members whose content is read; later ones are only listed.
const MAX_ARCHIVE_MEMBERS_READ: usize = 2000;
/// Names on the listing page.
const MAX_LISTED_MEMBERS: usize = 20_000;
/// A RAR that takes longer than this to unpack is given up.
const RAR_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Whether a member's content is read: a kind the app reads, and not a
/// container (archives, e-mails and EYP packages are not opened inside
/// another container; they stay on the listing page).
pub(super) fn readable_member(name: &str) -> bool {
    let path = Path::new(name);
    match FileKind::from_path(path) {
        None | Some(FileKind::Archive) | Some(FileKind::Email) => false,
        Some(FileKind::Official) => !name.to_ascii_lowercase().ends_with(".eyp"),
        Some(_) => true,
    }
}

fn is_dir_name(name: &str) -> bool {
    name.ends_with('/') || name.ends_with('\\')
}

/// Page 1: one member path per line.
fn listing_page(names: &[String]) -> PageText {
    let mut text: Vec<&str> = names.iter().take(MAX_LISTED_MEMBERS).map(String::as_str).collect();
    let more;
    if names.len() > MAX_LISTED_MEMBERS {
        more = format!("(+{})", names.len() - MAX_LISTED_MEMBERS);
        text.push(&more);
    }
    PageText::new(0, text.join("\n"), TextSource::Native, None)
}

/// Tracks the read limits of one archive.
pub(super) struct Budget {
    read: usize,
    bytes: u64,
}

impl Budget {
    pub(super) fn new() -> Self {
        Self { read: 0, bytes: 0 }
    }

    /// Bytes the next member may have, or `None` once the archive's limits
    /// are spent.
    pub(super) fn next(&self) -> Option<usize> {
        if self.read >= MAX_ARCHIVE_MEMBERS_READ || self.bytes >= MAX_ARCHIVE_UNPACKED_BYTES {
            return None;
        }
        Some(MAX_CARRIED_FILE_BYTES.min((MAX_ARCHIVE_UNPACKED_BYTES - self.bytes) as usize))
    }

    pub(super) fn spend(&mut self, bytes: usize) {
        self.read += 1;
        self.bytes += bytes as u64;
    }
}

/// Removes a scratch directory however the read ends.
struct ScratchDir(PathBuf);

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Extractor {
    pub(crate) fn archive(&self, path: &Path, ocr: &OcrSetup, cancel: &AtomicBool) -> Result<Vec<PageText>> {
        check_cancel(cancel)?;
        let size = std::fs::metadata(path).with_context(|| format!("Cannot read {}", path.display()))?.len();
        if size > MAX_ARCHIVE_FILE_BYTES {
            bail!("Archive exceeds the {} MiB input limit", MAX_ARCHIVE_FILE_BYTES / (1024 * 1024));
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        let pages = match ext.as_str() {
            "zip" => self.zip_archive(path, ocr, cancel)?,
            "7z" => self.seven_zip(path, ocr, cancel)?,
            "rar" => self.rar(path, ocr, cancel)?,
            _ => bail!("Unsupported archive type"),
        };
        Ok(renumber(pages))
    }

    /// Reads one member's bytes as a carried file and appends its pages.
    fn append_member(&self, pages: &mut Vec<PageText>, name: String, bytes: Vec<u8>, ocr: &OcrSetup, cancel: &AtomicBool) -> Result<()> {
        self.append_carried(pages, vec![Carried { name, bytes }], ocr, cancel)
    }

    fn zip_archive(&self, path: &Path, ocr: &OcrSetup, cancel: &AtomicBool) -> Result<Vec<PageText>> {
        let file = std::fs::File::open(path)?;
        let mut archive = zip::ZipArchive::new(std::io::BufReader::new(file)).context("Not a valid ZIP archive")?;
        let names: Vec<(usize, String)> = (0..archive.len())
            .filter_map(|i| Some((i, archive.name_for_index(i)?.ok()?.into_owned())))
            .collect();
        let listed: Vec<String> = names.iter().map(|(_, name)| name.clone()).filter(|n| !is_dir_name(n)).collect();
        let mut pages = vec![listing_page(&listed)];
        let mut budget = Budget::new();
        for (index, name) in &names {
            let index = *index;
            if is_dir_name(name) || !readable_member(name) {
                continue;
            }
            check_cancel(cancel)?;
            let Some(limit) = budget.next() else { break };
            let member = match archive.by_index(index) {
                Ok(member) => member,
                Err(error) => {
                    pages.push(PageText::failed(0, format!("{name}: {error}")));
                    continue;
                }
            };
            if member.encrypted() {
                pages.push(PageText::failed(0, format!("{name}: encrypted (password protected) member")));
                continue;
            }
            match read_bounded(member, limit, Some(cancel)) {
                Ok(bytes) => {
                    budget.spend(bytes.len());
                    self.append_member(&mut pages, name.clone(), bytes, ocr, cancel)?;
                }
                Err(error) if crate::ocr::is_cancelled(&error) => return Err(error),
                Err(error) => pages.push(PageText::failed(0, format!("{name}: {error:#}"))),
            }
        }
        Ok(pages)
    }

    fn seven_zip(&self, path: &Path, ocr: &OcrSetup, cancel: &AtomicBool) -> Result<Vec<PageText>> {
        use sevenz_rust2::{ArchiveReader, EntryDecision, Password};
        let mut reader = ArchiveReader::open(path, Password::empty()).map_err(|error| match error {
            sevenz_rust2::Error::PasswordRequired | sevenz_rust2::Error::MaybeBadPassword(_) => {
                anyhow!("Encrypted (password protected) 7z archive")
            }
            other => anyhow!("Not a readable 7z archive: {other}"),
        })?;
        let names: Vec<String> = reader
            .archive()
            .files
            .iter()
            .filter(|entry| !entry.is_directory())
            .map(|entry| entry.name().to_string())
            .collect();
        let mut pages = vec![listing_page(&names)];
        let mut budget = Budget::new();
        let mut stop: Option<anyhow::Error> = None;
        let walked = reader.for_each_entries_with_decision(|entry, data| {
            if entry.is_directory() || !readable_member(entry.name()) {
                return Ok(EntryDecision::Continue);
            }
            if cancel.load(Ordering::Relaxed) {
                stop = Some(Cancelled.into());
                return Ok(EntryDecision::Stop);
            }
            let Some(limit) = budget.next() else { return Ok(EntryDecision::Stop) };
            let name = entry.name().to_string();
            match read_bounded(data, limit, Some(cancel)) {
                Ok(bytes) => {
                    budget.spend(bytes.len());
                    if let Err(error) = self.append_member(&mut pages, name, bytes, ocr, cancel) {
                        stop = Some(error);
                        return Ok(EntryDecision::Stop);
                    }
                }
                Err(error) if crate::ocr::is_cancelled(&error) => {
                    stop = Some(error);
                    return Ok(EntryDecision::Stop);
                }
                // An oversized member: the rest of its block still decodes.
                Err(error) => pages.push(PageText::failed(0, format!("{name}: {error:#}"))),
            }
            Ok(EntryDecision::Continue)
        });
        if let Some(error) = stop {
            return Err(error);
        }
        if let Err(error) = walked {
            // A damaged or encrypted block: what was read stays, the rest
            // is one failed page.
            pages.push(PageText::failed(0, format!("7z: {error}")));
        }
        Ok(pages)
    }

    /// RAR through Windows' own `tar.exe`: the archive is unpacked into a
    /// scratch folder (after its listed sizes are checked), each file is read
    /// from there, and the folder is removed.
    fn rar(&self, path: &Path, ocr: &OcrSetup, cancel: &AtomicBool) -> Result<Vec<PageText>> {
        let tar = bsdtar().ok_or_else(|| anyhow!("RAR support unavailable: tar.exe not found"))?;
        let listing = run_tar(&tar, &["-tvf"], path, None, &[], cancel)?;
        let unpacked: u64 = String::from_utf8_lossy(&listing)
            .lines()
            .filter_map(|line| line.split_whitespace().nth(4)?.parse::<u64>().ok())
            .sum();
        std::fs::create_dir_all(&self.scratch)?;
        let dir = ScratchDir(self.scratch.join(format!("rar-{}-{}", std::process::id(), unique())));
        std::fs::create_dir_all(&dir.0)?;
        let mut pages = Vec::new();
        if unpacked > MAX_ARCHIVE_UNPACKED_BYTES {
            pages.push(PageText::failed(0, format!("RAR unpacks to more than the {} MiB limit", MAX_ARCHIVE_UNPACKED_BYTES / (1024 * 1024))));
        } else if let Err(error) = run_tar(&tar, &["-xf"], path, Some(&dir.0), &[], cancel) {
            if crate::ocr::is_cancelled(&error) {
                return Err(error);
            }
            // Partly unpacked (a damaged or encrypted member): read what is
            // there and report the rest.
            pages.push(PageText::failed(0, format!("RAR: {error:#}")));
        }
        let mut members: Vec<(String, PathBuf)> = Vec::new();
        for entry in walkdir::WalkDir::new(&dir.0).follow_links(false).sort_by_file_name() {
            let Ok(entry) = entry else { continue };
            // Links are never followed out of the scratch folder.
            if !entry.file_type().is_file() {
                continue;
            }
            let Ok(relative) = entry.path().strip_prefix(&dir.0) else { continue };
            members.push((relative.to_string_lossy().replace('\\', "/"), entry.path().to_path_buf()));
        }
        let names: Vec<String> = members.iter().map(|(name, _)| name.clone()).collect();
        if names.is_empty() && !pages.is_empty() {
            return Err(anyhow!("{}", pages[0].error.clone().unwrap_or_default()));
        }
        pages.insert(0, listing_page(&names));
        let mut budget = Budget::new();
        for (name, file) in members {
            if !readable_member(&name) {
                continue;
            }
            check_cancel(cancel)?;
            let Some(limit) = budget.next() else { break };
            let read = std::fs::File::open(&file).map_err(anyhow::Error::from).and_then(|f| read_bounded(f, limit, Some(cancel)));
            match read {
                Ok(bytes) => {
                    let _ = std::fs::remove_file(&file);
                    budget.spend(bytes.len());
                    self.append_member(&mut pages, name, bytes, ocr, cancel)?;
                }
                Err(error) if crate::ocr::is_cancelled(&error) => return Err(error),
                Err(error) => pages.push(PageText::failed(0, format!("{name}: {error:#}"))),
            }
        }
        Ok(pages)
    }
}

/// The member of an archive that page `page` of its stored pages came
/// from. Members are read in the order of the listing on page 1, each one's
/// first page headed by its file name (or, when it could not be read, an
/// error that starts with its name); its later pages follow. `None` for the
/// listing itself.
pub(crate) fn member_for_page(pages: &[PageText], page: usize) -> Option<String> {
    if page == 0 || page >= pages.len() {
        return None;
    }
    let listing: Vec<&str> = pages[0].text.lines().collect();
    let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
    for (at, name) in listing.iter().enumerate() {
        if is_dir_name(name) || !readable_member(name) {
            continue;
        }
        by_name.entry(name).or_default().push(at);
        let base = super::file_name_of(name);
        if base != *name {
            by_name.entry(base).or_default().push(at);
        }
    }
    let mut next = 0;
    let mut current = None;
    for read in &pages[1..=page] {
        let head = match &read.error {
            Some(error) => error.split_once(": ").map(|(name, _)| name),
            None => Some(read.text.split_once("\n\n").map_or(read.text.as_str(), |(name, _)| name)),
        };
        let found = head.and_then(|head| by_name.get(head)).and_then(|list| list.iter().copied().find(|&at| at >= next));
        if let Some(at) = found {
            current = Some(at);
            next = at + 1;
        }
    }
    current.map(|at| listing[at].to_string())
}

/// A file name Windows accepts, for a member name from inside an archive.
fn safe_file_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') { '_' } else { c })
        .collect();
    let clean = clean.trim_end_matches(['.', ' ']).trim();
    if clean.is_empty() { "dosya".into() } else { clean.to_string() }
}

/// Copies at most the archive's unpack limit from `reader` into `target`.
fn copy_bounded(reader: impl Read, target: &Path) -> Result<()> {
    let mut out = std::fs::File::create(target)?;
    let copied = std::io::copy(&mut reader.take(MAX_ARCHIVE_UNPACKED_BYTES + 1), &mut out)?;
    if copied > MAX_ARCHIVE_UNPACKED_BYTES {
        drop(out);
        let _ = std::fs::remove_file(target);
        bail!("The file is larger than the {} MiB limit", MAX_ARCHIVE_UNPACKED_BYTES / (1024 * 1024));
    }
    Ok(())
}

/// Writes `member` of `archive` (its path as the listing gives it) into
/// `dest_dir` under its own file name and returns the new file, so it can be
/// opened in its own program.
pub(crate) fn extract_member(archive: &Path, member: &str, dest_dir: &Path) -> Result<PathBuf> {
    let ext = archive.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    std::fs::create_dir_all(dest_dir)?;
    let target = dest_dir.join(safe_file_name(super::file_name_of(member)));
    match ext.as_str() {
        "zip" => {
            let file = std::fs::File::open(archive)?;
            let mut zip = zip::ZipArchive::new(std::io::BufReader::new(file)).context("Not a valid ZIP archive")?;
            let index = (0..zip.len())
                .find(|&i| matches!(zip.name_for_index(i), Some(Ok(name)) if name == member))
                .ok_or_else(|| anyhow!("{member} is not in the archive"))?;
            let entry = zip.by_index(index)?;
            if entry.encrypted() {
                bail!("{member}: encrypted (password protected) member");
            }
            copy_bounded(entry, &target)?;
        }
        "7z" => {
            use sevenz_rust2::{ArchiveReader, EntryDecision, Password};
            let mut reader = ArchiveReader::open(archive, Password::empty()).map_err(|e| anyhow!("Not a readable 7z archive: {e}"))?;
            let mut copied: Option<Result<()>> = None;
            reader
                .for_each_entries_with_decision(|entry, data| {
                    if entry.is_directory() || entry.name() != member {
                        return Ok(EntryDecision::Continue);
                    }
                    copied = Some(copy_bounded(data, &target));
                    Ok(EntryDecision::Stop)
                })
                .map_err(|e| anyhow!("7z: {e}"))?;
            copied.ok_or_else(|| anyhow!("{member} is not in the archive"))??;
        }
        "rar" => {
            let tar = bsdtar().ok_or_else(|| anyhow!("RAR support unavailable: tar.exe not found"))?;
            let unpack = ScratchDir(dest_dir.join(format!(".rar-{}", unique())));
            std::fs::create_dir_all(&unpack.0)?;
            run_tar(&tar, &["-xf"], archive, Some(&unpack.0), &[member], &AtomicBool::new(false))?;
            let unpacked = unpack.0.join(member.replace('/', std::path::MAIN_SEPARATOR_STR));
            if !unpacked.is_file() {
                bail!("{member} is not in the archive");
            }
            std::fs::rename(&unpacked, &target)?;
        }
        _ => bail!("Unsupported archive type"),
    }
    Ok(target)
}

/// Windows' bsdtar (System32\tar.exe); elsewhere `bsdtar` on the PATH.
fn bsdtar() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let root = std::env::var_os("SystemRoot")?;
        let tar = Path::new(&root).join("System32").join("tar.exe");
        tar.is_file().then_some(tar)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("PATH")?
            .to_str()?
            .split(':')
            .map(|dir| Path::new(dir).join("bsdtar"))
            .find(|tar| tar.is_file())
    }
}

/// Runs tar on one archive and returns its standard output; cancellable.
fn run_tar(tar: &Path, args: &[&str], archive: &Path, into: Option<&Path>, members: &[&str], cancel: &AtomicBool) -> Result<Vec<u8>> {
    let mut command = Command::new(tar);
    command.args(args).arg(archive);
    if let Some(dir) = into {
        command.arg("-C").arg(dir);
    }
    command.args(members);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        command.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("tar could not be started")?;
    let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
    let stderr = child.stderr.take().ok_or_else(|| anyhow!("no stderr"))?;
    let out_reader = std::thread::spawn(move || read_capped(stdout, 64 * 1024 * 1024));
    let err_reader = std::thread::spawn(move || read_capped(stderr, 64 * 1024));
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Cancelled.into());
        }
        if started.elapsed() > RAR_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            bail!("RAR unpack timed out after {} s", RAR_TIMEOUT.as_secs());
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let stdout = out_reader.join().map_err(|_| anyhow!("tar output reader panicked"))?;
    let stderr = err_reader.join().map_err(|_| anyhow!("tar error reader panicked"))?;
    if !status.success() {
        let message = String::from_utf8_lossy(&stderr);
        let message = message.trim();
        if message.to_lowercase().contains("encrypt") || message.to_lowercase().contains("password") {
            bail!("Encrypted (password protected) RAR: {message}");
        }
        bail!("tar exited with {status}: {message}");
    }
    Ok(stdout)
}

/// Reads a pipe to its end, keeping at most `cap` bytes (so the child never
/// blocks on a full pipe).
fn read_capped(mut reader: impl Read, cap: usize) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = cap.saturating_sub(kept.len());
                kept.extend_from_slice(&buffer[..n.min(room)]);
            }
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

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

    fn page_texts(pages: &[PageText]) -> Vec<String> {
        pages.iter().map(|p| p.error.clone().map_or_else(|| p.text.clone(), |e| format!("ERR {e}"))).collect()
    }

    #[test]
    fn zip_members_are_listed_and_read_with_their_own_reader() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("arsiv.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zip.add_directory("2024/", options).unwrap();
        zip.start_file("2024/kira-sözleşmesi.txt", options).unwrap();
        zip.write_all("Kira bedeli 12.03.2024 tarihinde ödenir.".as_bytes()).unwrap();
        zip.start_file("içindeki.zip", options).unwrap();
        zip.write_all(b"PK").unwrap();
        zip.start_file("resim.xyz", options).unwrap();
        zip.write_all(b"?").unwrap();
        zip.start_file("not.md", options).unwrap();
        zip.write_all("demirbaş listesi".as_bytes()).unwrap();
        zip.finish().unwrap();

        let document = extractor(dir.path()).extract(&path).unwrap();
        assert_eq!(document.kind, FileKind::Archive);
        let texts = page_texts(&document.pages);
        assert_eq!(texts[0], "2024/kira-sözleşmesi.txt\niçindeki.zip\nresim.xyz\nnot.md", "{texts:?}");
        assert!(texts[1].starts_with("kira-sözleşmesi.txt\n\n") && texts[1].contains("12.03.2024"), "{texts:?}");
        assert!(texts[2].starts_with("not.md\n\n") && texts[2].contains("demirbaş"), "{texts:?}");
        assert_eq!(texts.len(), 3, "nested archives and unknown kinds are only listed: {texts:?}");
        assert!(document.pages.iter().enumerate().all(|(i, p)| p.index == i));
        assert!(std::fs::read_dir(dir.path().join("scratch")).map_or(true, |mut d| d.next().is_none()), "scratch copies removed");
    }

    #[test]
    fn seven_zip_members_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("evrak")).unwrap();
        std::fs::write(src.join("evrak").join("teklif.txt"), "Teklif tutarı 4.500 TL").unwrap();
        std::fs::write(src.join("liste.csv"), "ad;tutar\nkalem;12").unwrap();
        let path = dir.path().join("paket.7z");
        sevenz_rust2::compress_to_path(&src, &path).unwrap();

        let document = extractor(dir.path()).extract(&path).unwrap();
        let texts = page_texts(&document.pages);
        assert!(texts[0].contains("evrak/teklif.txt") && texts[0].contains("liste.csv"), "{texts:?}");
        assert!(texts.iter().any(|t| t.starts_with("teklif.txt\n\n") && t.contains("4.500 TL")), "{texts:?}");
        assert!(texts.iter().any(|t| t.starts_with("liste.csv\n\n") && t.contains("kalem")), "{texts:?}");
    }

    /// `test_read_format_rar5_stored.rar` from libarchive's test suite
    /// (BSD-2-Clause): one stored member, helloworld.txt.
    const RAR5_STORED: &[u8] = include_bytes!("../tests/fixtures/rar5_stored.rar");
    /// `test_read_format_rar.rar` (RAR 4) from the same suite: two copies
    /// of test.txt and a symbolic link to it.
    const RAR4: &[u8] = include_bytes!("../tests/fixtures/rar4.rar");

    #[test]
    fn rar_members_are_read_through_bsdtar() {
        if bsdtar().is_none() {
            eprintln!("skipped: no bsdtar");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let rar5 = dir.path().join("a.rar");
        std::fs::write(&rar5, RAR5_STORED).unwrap();
        let document = extractor(dir.path()).extract(&rar5).unwrap();
        let texts = page_texts(&document.pages);
        assert_eq!(texts[0], "helloworld.txt", "{texts:?}");
        assert!(texts[1].starts_with("helloworld.txt\n\n") && texts[1].to_lowercase().contains("hello"), "{texts:?}");

        let rar4 = dir.path().join("b.rar");
        std::fs::write(&rar4, RAR4).unwrap();
        let document = extractor(dir.path()).extract(&rar4).unwrap();
        let texts = page_texts(&document.pages);
        assert!(texts[0].lines().any(|l| l == "test.txt") && texts[0].lines().any(|l| l == "testdir/test.txt"), "{texts:?}");
        assert!(texts.iter().skip(1).all(|t| t.starts_with("test.txt\n\n")), "{texts:?}");
        assert!(std::fs::read_dir(dir.path().join("scratch")).map_or(true, |mut d| d.next().is_none()), "scratch folder removed");
    }

    #[test]
    fn a_page_leads_back_to_its_member_which_can_be_written_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("arsiv.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        for (name, text) in [("2023/not.txt", "eski liste"), ("içindeki.zip", "PK"), ("2024/not.txt", "yeni liste"), ("tablo.csv", "a;b")] {
            zip.start_file(name, options).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        let document = extractor(dir.path()).extract(&path).unwrap();
        let members: Vec<Option<String>> = (0..document.pages.len()).map(|p| member_for_page(&document.pages, p)).collect();
        assert_eq!(
            members,
            [None, Some("2023/not.txt".into()), Some("2024/not.txt".into()), Some("tablo.csv".into())],
            "same file names in two folders keep their own member"
        );
        let out = dir.path().join("out");
        let file = extract_member(&path, "2024/not.txt", &out).unwrap();
        assert_eq!((file.file_name().unwrap().to_str().unwrap(), std::fs::read_to_string(&file).unwrap().as_str()), ("not.txt", "yeni liste"));
        assert!(extract_member(&path, "yok.txt", &dir.path().join("out2")).is_err());

        // A member's later pages, and one that could not be read.
        let pages = vec![
            PageText::new(0, "rapor.pdf\nbozuk.docx".into(), TextSource::Native, None),
            PageText::new(1, "rapor.pdf\n\nbirinci sayfa".into(), TextSource::Native, None),
            PageText::new(2, "ikinci sayfa".into(), TextSource::Native, None),
            PageText::failed(3, "bozuk.docx: Not a valid Word document".into()),
        ];
        let members: Vec<Option<String>> = (0..5).map(|p| member_for_page(&pages, p)).collect();
        assert_eq!(members, [None, Some("rapor.pdf".into()), Some("rapor.pdf".into()), Some("bozuk.docx".into()), None]);
        assert_eq!(safe_file_name("a:b?.txt "), "a_b_.txt");
    }

    #[test]
    fn seven_zip_and_rar_members_are_written_out() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("evrak")).unwrap();
        std::fs::write(src.join("evrak").join("teklif.txt"), "Teklif tutarı 4.500 TL").unwrap();
        let path = dir.path().join("paket.7z");
        sevenz_rust2::compress_to_path(&src, &path).unwrap();
        let file = extract_member(&path, "evrak/teklif.txt", &dir.path().join("out")).unwrap();
        assert_eq!(std::fs::read_to_string(file).unwrap(), "Teklif tutarı 4.500 TL");

        if bsdtar().is_none() {
            eprintln!("skipped RAR: no bsdtar");
            return;
        }
        let rar = dir.path().join("b.rar");
        std::fs::write(&rar, RAR4).unwrap();
        let document = extractor(dir.path()).extract(&rar).unwrap();
        let first = member_for_page(&document.pages, 1).unwrap();
        let second = member_for_page(&document.pages, 2).unwrap();
        assert_ne!(first, second, "two test.txt members stay apart");
        let out = dir.path().join("rar-out");
        let file = extract_member(&rar, &second, &out).unwrap();
        assert!(std::fs::read_to_string(&file).unwrap().to_lowercase().contains("test"), "{file:?}");
        let left: Vec<_> = std::fs::read_dir(&out).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, [std::ffi::OsString::from("test.txt")], "scratch folder removed");
    }

    #[test]
    fn a_damaged_archive_fails_as_damaged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bozuk.zip");
        std::fs::write(&path, b"not a zip at all").unwrap();
        let error = extractor(dir.path()).extract(&path).unwrap_err();
        assert_eq!(crate::catalog::failure_reason(&format!("{error:#}")), "damaged", "{error:#}");
    }
}
