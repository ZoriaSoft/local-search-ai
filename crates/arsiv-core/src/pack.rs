//! Shareable index packs (`.zarsiv`): one folder's catalog records (file
//! list, page text, OCR results, chunk vectors, known failures) with every
//! path stored relative to the folder.
//!
//! A shared folder read once on one computer can then be added on another
//! computer from the pack instead of being read again: the records are
//! re-rooted at the folder's path there (a mapped drive letter and a
//! `\\server\share` path both work), and the normal scan that follows
//! only reads files whose size or modification time differ from the
//! pack's. The search index is rebuilt from the catalog afterwards.
//!
//! A pack is a plain SQLite file. It is written in the app's local scratch
//! directory and only then copied next to its final name and renamed, so a
//! half-written pack is never visible in a shared folder.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::Serialize;

use crate::engine::EngineError;
use crate::model::FileKind;

/// File extension of index packs.
pub const PACK_EXTENSION: &str = "zarsiv";
/// Name a pack gets when saved into the folder it describes; a computer
/// adding that folder finds it there and offers to use it.
pub const PACK_FILE_NAME: &str = "Zoria Arşiv dizini.zarsiv";
/// Bump on any change to the pack schema below; older builds refuse newer
/// packs (`pack_unsupported`) instead of misreading them.
/// 1: files, pages, chunks, failures, meta.
/// 2: `files.author/title/meta_read` (no SMB re-read on rebuild) and
///    `pages.words` (instant OCR match boxes on scanned previews).
pub const PACK_FORMAT: i64 = 2;

pub(crate) const PACK_SCHEMA: &str = "
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE files(
  rel TEXT PRIMARY KEY, kind TEXT NOT NULL, size INTEGER NOT NULL, modified INTEGER NOT NULL,
  modified_subsec INTEGER, page_count INTEGER NOT NULL, ocr_pages INTEGER NOT NULL,
  low_confidence_pages INTEGER NOT NULL, failed_pages INTEGER NOT NULL, indexed_at INTEGER NOT NULL,
  content_hash TEXT, embedded INTEGER NOT NULL, ocr_lang TEXT,
  author TEXT, title TEXT, meta_read INTEGER NOT NULL DEFAULT 0);
CREATE TABLE pages(
  rel TEXT NOT NULL, idx INTEGER NOT NULL, text TEXT NOT NULL, source TEXT NOT NULL,
  confidence REAL, error TEXT, chars INTEGER, words BLOB, PRIMARY KEY(rel, idx));
CREATE TABLE chunks(
  rel TEXT NOT NULL, idx INTEGER NOT NULL, page INTEGER NOT NULL, vector BLOB NOT NULL,
  PRIMARY KEY(rel, idx));
CREATE TABLE failures(
  rel TEXT PRIMARY KEY, size INTEGER NOT NULL, modified INTEGER NOT NULL, modified_subsec INTEGER,
  error TEXT NOT NULL, at INTEGER NOT NULL, version INTEGER NOT NULL);";

/// What the UI shows about a pack before it is used.
#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PackInfo {
    /// Where the pack file is.
    pub path: String,
    /// Unix seconds the pack was made.
    pub created_at: i64,
    /// Unix seconds the folder's last complete scan finished on the computer
    /// that made the pack; files changed after it are read again anyway.
    pub last_scan_at: Option<i64>,
    /// Modification time (Unix seconds) of the oldest and newest file in
    /// the pack: the period the documents cover.
    pub oldest_modified: Option<i64>,
    pub newest_modified: Option<i64>,
    /// Files that could not be read there (kept so they are not retried
    /// needlessly; passing network errors are retried anyway).
    pub failure_count: i64,
    /// Computer that made it, when known.
    pub computer: Option<String>,
    /// The folder's path on that computer.
    pub source_folder: String,
    /// Files read (searchable) in the pack.
    pub file_count: i64,
    /// Pack file size in bytes.
    pub size_bytes: u64,
    pub app_version: String,
}

/// Values written into a pack's `meta` table.
pub(crate) struct PackMeta<'a> {
    pub app_version: &'a str,
    pub ocr_language: &'a str,
    pub vector_id: &'a str,
    pub extract_version: i64,
}

pub(crate) fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// This computer's name (Windows `COMPUTERNAME`, elsewhere `HOSTNAME`).
pub(crate) fn computer_name() -> Option<String> {
    ["COMPUTERNAME", "HOSTNAME"]
        .iter()
        .find_map(|key| std::env::var(key).ok())
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
}

/// `root` with exactly one trailing separator, the prefix every file key of
/// the folder starts with (`C:\` stays `C:\`, `C:\Arşiv` becomes `C:\Arşiv\`).
pub(crate) fn folder_prefix(root: &str) -> String {
    if root.ends_with(std::path::MAIN_SEPARATOR) || root.ends_with('/') {
        root.to_string()
    } else {
        format!("{root}{}", std::path::MAIN_SEPARATOR)
    }
}

/// Comma list of kinds for the `instr` filter in pack SQL.
pub(crate) fn kind_list(kinds: &[FileKind]) -> String {
    let names: Vec<&str> = kinds.iter().map(|k| k.as_str()).collect();
    format!(",{},", names.join(","))
}

/// A unique scratch file name next to `dir`.
pub(crate) fn scratch_file(dir: &Path, stem: &str) -> PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    dir.join(format!("{stem}-{}-{nanos}.{PACK_EXTENSION}", std::process::id()))
}

/// Removes a file on drop unless `keep` was called (scratch packs).
pub(crate) struct TempFile(pub(crate) Option<PathBuf>);

impl TempFile {
    pub(crate) fn path(&self) -> &Path {
        self.0.as_deref().expect("temp file path")
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(path.with_extension(format!("{PACK_EXTENSION}-journal")));
        }
    }
}

/// Writes the pack of one folder to `dest`. Reads `catalog_db` through its
/// own connection in one read transaction (a consistent snapshot while the
/// app keeps indexing and searching).
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_pack(
    catalog_db: &Path,
    scratch: &Path,
    folder_id: i64,
    root: &str,
    kinds: &[FileKind],
    meta: &PackMeta,
    dest: &Path,
) -> Result<PackInfo> {
    std::fs::create_dir_all(scratch)?;
    let local = TempFile(Some(scratch_file(scratch, "pack-out")));
    {
        let mut db = Connection::open(local.path())?;
        db.execute_batch(PACK_SCHEMA)?;
        db.execute("ATTACH DATABASE ?1 AS src", [catalog_db.to_string_lossy()])?;
        let tx = db.transaction()?;
        // Keys of this folder start with `root` plus separator(s); the
        // relative part is stored with `/` on every platform.
        let rel = "replace(ltrim(substr(f.path, length(?1)+1), '/\\'), ?2, '/')";
        let under = "f.folder_id=?3 AND substr(f.path, 1, length(?1))=?1 AND instr(?4, ','||f.kind||',')>0";
        let sep = std::path::MAIN_SEPARATOR.to_string();
        let kinds = kind_list(kinds);
        let args = params![root, sep, folder_id, kinds];
        let file_count = tx.execute(
            &format!(
                "INSERT OR IGNORE INTO main.files
                 SELECT {rel}, f.kind, f.size, f.modified, f.modified_subsec, f.page_count, f.ocr_pages,
                        f.low_confidence_pages, f.failed_pages, f.indexed_at, f.content_hash, f.embedded, f.ocr_lang,
                        f.author, f.title, f.meta_read
                   FROM src.files f WHERE {under}"
            ),
            args,
        )? as i64;
        tx.execute(
            &format!(
                "INSERT OR IGNORE INTO main.pages
                 SELECT {rel}, p.idx, p.text, p.source, p.confidence, p.error, p.chars, p.words
                   FROM src.pages p JOIN src.files f ON f.path=p.path WHERE {under}"
            ),
            args,
        )?;
        tx.execute(
            &format!(
                "INSERT OR IGNORE INTO main.chunks
                 SELECT {rel}, c.idx, c.page, c.vector
                   FROM src.chunks c JOIN src.files f ON f.path=c.path WHERE {under}"
            ),
            args,
        )?;
        // Failures carry no kind column: keep those under the folder whose
        // extension is still a selected kind.
        {
            let sql = format!(
                "SELECT f.path, {rel}, f.size, f.modified, f.modified_subsec, f.error, f.at, f.version
                   FROM src.failures f WHERE f.folder_id=?3 AND substr(f.path, 1, length(?1))=?1 AND ?4 IS NOT NULL"
            );
            let mut select = tx.prepare(&sql)?;
            let mut insert = tx.prepare("INSERT OR IGNORE INTO main.failures VALUES (?1,?2,?3,?4,?5,?6,?7)")?;
            let mut rows = select.query(args)?;
            while let Some(row) = rows.next()? {
                let path: String = row.get(0)?;
                let selected = FileKind::from_path(Path::new(&path)).is_some_and(|kind| kinds.contains(&format!(",{},", kind.as_str())));
                if selected {
                    insert.execute(params![
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, i64>(7)?,
                    ])?;
                }
            }
        }
        let created = now();
        let computer = computer_name();
        let (oldest, newest): (Option<i64>, Option<i64>) =
            tx.query_row("SELECT min(modified), max(modified) FROM main.files", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let failure_count: i64 = tx.query_row("SELECT count(*) FROM main.failures", [], |r| r.get(0))?;
        let last_scan: Option<i64> = tx
            .query_row("SELECT last_scan FROM src.folders WHERE id=?1", [folder_id], |r| r.get(0))
            .optional()?
            .flatten();
        let text = |v: Option<i64>| v.map(|v| v.to_string()).unwrap_or_default();
        let entries: [(&str, String); 13] = [
            ("format", PACK_FORMAT.to_string()),
            ("app_version", meta.app_version.to_string()),
            ("created_at", created.to_string()),
            ("computer", computer.unwrap_or_default()),
            ("source_folder", root.to_string()),
            ("file_count", file_count.to_string()),
            ("ocr_language", meta.ocr_language.to_string()),
            ("vector_id", meta.vector_id.to_string()),
            ("extract_version", meta.extract_version.to_string()),
            ("last_scan_at", text(last_scan)),
            ("oldest_modified", text(oldest)),
            ("newest_modified", text(newest)),
            ("failure_count", failure_count.to_string()),
        ];
        for (key, value) in entries {
            tx.execute("INSERT INTO main.meta(key, value) VALUES (?1, ?2)", params![key, value])?;
        }
        tx.commit()?;
        db.execute("DETACH DATABASE src", [])?;
        db.close().map_err(|(_, e)| anyhow!(e))?;
    }
    // Copy next to the destination under a temporary name, then rename: a
    // reader on another computer never opens a half-copied pack.
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let partial = TempFile(Some(scratch_file(parent, ".zoria-arsiv-yaziliyor")));
    std::fs::copy(local.path(), partial.path())
        .map_err(|e| EngineError::new("pack_write", format!("{}: {e}", dest.display())))?;
    std::fs::rename(partial.path(), dest)
        .map_err(|e| EngineError::new("pack_write", format!("{}: {e}", dest.display())))?;
    let mut partial = partial;
    partial.0 = None; // renamed away
    read_pack_info(dest)
}

/// Opens a pack read-only and returns what the UI shows about it.
/// `pack_invalid`: not a pack; `pack_unsupported`: made by a newer build.
pub fn read_pack_info(path: &Path) -> Result<PackInfo> {
    let invalid = |detail: String| EngineError::new("pack_invalid", format!("{}: {detail}", path.display()));
    let size_bytes = std::fs::metadata(path).map_err(|e| invalid(e.to_string()))?.len();
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|e| invalid(e.to_string()))?;
    let get = |key: &str| -> Result<Option<String>> {
        db.query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
            .optional()
            .map_err(|e| invalid(e.to_string()))
    };
    let format: i64 = get("format")?
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| invalid("no format".into()))?;
    if format < 1 {
        return Err(invalid(format!("invalid format {format}")));
    }
    if format > PACK_FORMAT {
        return Err(EngineError::new("pack_unsupported", format!("pack format {format}, this build reads {PACK_FORMAT}")));
    }
    Ok(PackInfo {
        path: crate::catalog::display_path(path),
        created_at: get("created_at")?.and_then(|v| v.parse().ok()).unwrap_or(0),
        last_scan_at: get("last_scan_at")?.and_then(|v| v.parse().ok()),
        oldest_modified: get("oldest_modified")?.and_then(|v| v.parse().ok()),
        newest_modified: get("newest_modified")?.and_then(|v| v.parse().ok()),
        failure_count: get("failure_count")?.and_then(|v| v.parse().ok()).unwrap_or(0),
        computer: get("computer")?.filter(|v| !v.is_empty()),
        source_folder: get("source_folder")?.unwrap_or_default(),
        file_count: get("file_count")?.and_then(|v| v.parse().ok()).unwrap_or(0),
        size_bytes,
        app_version: get("app_version")?.unwrap_or_default(),
    })
}

/// The pack saved inside `folder` under [`PACK_FILE_NAME`], if it is a
/// readable pack this build understands.
pub fn find_in_folder(folder: &Path) -> Option<PackInfo> {
    let candidate = folder.join(PACK_FILE_NAME);
    candidate.is_file().then(|| read_pack_info(&candidate).ok()).flatten()
}

/// Copies a pack (often on a network share) into the local scratch
/// directory, so the import reads a stable local file. Removed on drop.
pub(crate) struct LocalPack(TempFile);

impl LocalPack {
    pub(crate) fn copy(pack: &Path, scratch: &Path) -> Result<Self> {
        std::fs::create_dir_all(scratch)?;
        let local = TempFile(Some(scratch_file(scratch, "pack-in")));
        std::fs::copy(pack, local.path())
            .with_context(|| format!("copy {}", pack.display()))
            .map_err(|e| EngineError::new("pack_invalid", format!("{e:#}")))?;
        Ok(Self(local))
    }

    pub(crate) fn path(&self) -> &Path {
        self.0.path()
    }

    /// `vector_id` stored in the pack (`None` for packs without one).
    pub(crate) fn meta(&self, key: &str) -> Result<Option<String>> {
        let db = Connection::open_with_flags(self.path(), OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        Ok(db.query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0)).optional()?)
    }
}
