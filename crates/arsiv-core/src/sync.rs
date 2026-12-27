//! Intranet shared delta-index sync (`.zoria-index/`) and offline intranet
//! folder updates (`latest.json` + SHA-256).
//!
//! Designed for air-gapped corporate SMB shares with zero server setup:
//! - One designated computer ("Publisher") scans/OCRs/embeds the shared folder
//!   and publishes immutable `base-<rev>.zarsiv` / `delta-<rev>.zarsiv` files
//!   plus a small atomic `manifest.json` inside `<folder>/.zoria-index/`.
//! - Any number of team computers ("Subscriber") add the same folder in
//!   read-only follower mode: they never walk or OCR the share, only pull
//!   new deltas whenever `manifest.revision` advances.
//! - Because every base/delta file has a unique revision filename, readers on
//!   Windows SMB never collide with a publisher writing a new revision.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::engine::EngineError;
use crate::model::FileKind;
use crate::pack::{computer_name, kind_list, now, scratch_file, PackMeta, TempFile, PACK_EXTENSION, PACK_FORMAT, PACK_SCHEMA};

/// Hidden directory inside a shared folder where delta packs & manifest live.
pub const SHARED_INDEX_DIR: &str = ".zoria-index";
pub const MANIFEST_FILE: &str = "manifest.json";
pub const SYNC_FORMAT: u32 = 1;
/// Compact deltas into a fresh base once more than this many deltas exist.
pub const COMPACT_AFTER_DELTAS: usize = 20;
/// Never delete superseded base/delta files younger than this (readers may
/// still be copying them over a slow SMB link).
const PRUNE_GRACE: Duration = Duration::from_secs(10 * 60);

/// How a registered folder participates in intranet index sharing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FolderSyncMode {
    /// Independent local scanning (default).
    #[default]
    Local,
    /// Scans locally and automatically publishes base/delta packs to `.zoria-index/`.
    Publisher,
    /// Never scans/OCRs; pulls base/delta updates from `.zoria-index/manifest.json`.
    Subscriber,
}

impl FolderSyncMode {
    pub fn as_str(self) -> &'static str {
        match self {
            FolderSyncMode::Local => "local",
            FolderSyncMode::Publisher => "publisher",
            FolderSyncMode::Subscriber => "subscriber",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "local" => Some(FolderSyncMode::Local),
            "publisher" => Some(FolderSyncMode::Publisher),
            "subscriber" => Some(FolderSyncMode::Subscriber),
            _ => None,
        }
    }
}

/// One incremental delta pack listed inside [`SharedManifest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeltaEntry {
    pub revision: u64,
    pub file: String,
    pub created_at: i64,
    pub upserted: i64,
    pub deleted: i64,
    pub size_bytes: u64,
}

/// Top-level manifest written to `<folder>/.zoria-index/manifest.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedManifest {
    pub format: u32,
    pub pack_format: i64,
    pub revision: u64,
    pub base_revision: u64,
    pub base_file: String,
    pub deltas: Vec<DeltaEntry>,
    pub updated_at: i64,
    pub publisher: Option<String>,
    pub source_folder: String,
    pub file_count: i64,
    pub ocr_language: String,
    pub vector_id: String,
    pub extract_version: i64,
    pub app_version: String,
}

/// Outcome of a publish or subscriber sync operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncReport {
    pub mode: FolderSyncMode,
    pub revision: u64,
    pub upserted: usize,
    pub deleted: usize,
    pub compacted: bool,
    pub up_to_date: bool,
}

pub fn shared_dir(folder: &Path) -> PathBuf {
    folder.join(SHARED_INDEX_DIR)
}

pub fn base_file_name(revision: u64) -> String {
    format!("base-{revision:06}.{PACK_EXTENSION}")
}

pub fn delta_file_name(revision: u64) -> String {
    format!("delta-{revision:06}.{PACK_EXTENSION}")
}

/// Reads `<folder>/.zoria-index/manifest.json` if present.
pub fn read_manifest(folder: &Path) -> Result<Option<SharedManifest>> {
    let path = shared_dir(folder).join(MANIFEST_FILE);
    if !path.is_file() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| EngineError::new("pack_invalid", format!("{}: {e}", path.display())))?;
    let manifest: SharedManifest = serde_json::from_str(&raw)
        .map_err(|e| EngineError::new("pack_invalid", format!("{}: {e}", path.display())))?;
    if manifest.format > SYNC_FORMAT || manifest.pack_format > PACK_FORMAT {
        return Err(EngineError::new(
            "pack_unsupported",
            format!("sync format {} / pack format {} is newer than this build", manifest.format, manifest.pack_format),
        ));
    }
    Ok(Some(manifest))
}

/// Writes `manifest.json` atomically via a temporary file + rename with brief
/// retries for transient SMB reader locks.
pub(crate) fn write_manifest_atomic(dir: &Path, manifest: &SharedManifest) -> Result<()> {
    std::fs::create_dir_all(dir)
        .map_err(|e| EngineError::new("pack_write", format!("{}: {e}", dir.display())))?;
    let json = serde_json::to_string_pretty(manifest)?;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = dir.join(format!(".manifest-{}-{nanos}.tmp", std::process::id()));
    std::fs::write(&tmp, json.as_bytes())
        .map_err(|e| EngineError::new("pack_write", format!("{}: {e}", tmp.display())))?;
    let dest = dir.join(MANIFEST_FILE);
    let waits = [Duration::from_millis(100), Duration::from_millis(300), Duration::from_millis(600)];
    let mut last_err = None;
    for attempt in 0..=waits.len() {
        match std::fs::rename(&tmp, &dest) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if let Some(wait) = waits.get(attempt) {
                    std::thread::sleep(*wait);
                }
            }
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Err(EngineError::new(
        "pack_write",
        format!("{}: {}", dest.display(), last_err.map(|e| e.to_string()).unwrap_or_default()),
    ))
}

/// Writes a delta `.zarsiv` containing only `upserted_rels` and `deleted_rels`
/// to `dest` (always a fresh revision filename, so readers never collide).
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_delta_pack(
    catalog_db: &Path,
    scratch: &Path,
    folder_id: i64,
    root: &str,
    kinds: &[FileKind],
    upserted_rels: &[String],
    deleted_rels: &[String],
    meta: &PackMeta,
    dest: &Path,
    revision: u64,
) -> Result<DeltaEntry> {
    std::fs::create_dir_all(scratch)?;
    let local = TempFile(Some(scratch_file(scratch, "delta-out")));
    let created = now();
    {
        let mut db = Connection::open(local.path())?;
        db.execute_batch(PACK_SCHEMA)?;
        db.execute_batch(
            "CREATE TABLE deleted(rel TEXT PRIMARY KEY);
             CREATE TEMP TABLE wanted(rel TEXT PRIMARY KEY);",
        )?;
        db.execute("ATTACH DATABASE ?1 AS src", [catalog_db.to_string_lossy()])?;
        let tx = db.transaction()?;
        {
            let mut ins = tx.prepare("INSERT OR IGNORE INTO temp.wanted(rel) VALUES (?1)")?;
            for rel in upserted_rels {
                ins.execute([rel])?;
            }
        }
        {
            let mut ins = tx.prepare("INSERT OR IGNORE INTO main.deleted(rel) VALUES (?1)")?;
            for rel in deleted_rels {
                ins.execute([rel])?;
            }
        }
        let rel = "replace(ltrim(substr(f.path, length(?1)+1), '/\\'), ?2, '/')";
        let under = format!(
            "f.folder_id=?3 AND substr(f.path, 1, length(?1))=?1 AND instr(?4, ','||f.kind||',')>0 \
             AND {rel} IN (SELECT rel FROM temp.wanted)"
        );
        let sep = std::path::MAIN_SEPARATOR.to_string();
        let kinds = kind_list(kinds);
        let args = params![root, sep, folder_id, kinds];
        let upserted = tx.execute(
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
        let entries: [(&str, String); 11] = [
            ("format", PACK_FORMAT.to_string()),
            ("pack_kind", "delta".to_string()),
            ("revision", revision.to_string()),
            ("app_version", meta.app_version.to_string()),
            ("created_at", created.to_string()),
            ("computer", computer_name().unwrap_or_default()),
            ("source_folder", root.to_string()),
            ("file_count", upserted.to_string()),
            ("ocr_language", meta.ocr_language.to_string()),
            ("vector_id", meta.vector_id.to_string()),
            ("extract_version", meta.extract_version.to_string()),
        ];
        for (key, value) in entries {
            tx.execute("INSERT INTO main.meta(key, value) VALUES (?1, ?2)", params![key, value])?;
        }
        tx.commit()?;
        db.execute("DETACH DATABASE src", [])?;
        db.close().map_err(|(_, e)| anyhow!(e))?;
    }
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|e| EngineError::new("pack_write", format!("{}: {e}", parent.display())))?;
    let partial = TempFile(Some(scratch_file(parent, ".zoria-delta-yaziliyor")));
    std::fs::copy(local.path(), partial.path())
        .map_err(|e| EngineError::new("pack_write", format!("{}: {e}", dest.display())))?;
    std::fs::rename(partial.path(), dest)
        .map_err(|e| EngineError::new("pack_write", format!("{}: {e}", dest.display())))?;
    let mut partial = partial;
    partial.0 = None;
    let size_bytes = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
    Ok(DeltaEntry {
        revision,
        file: dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        created_at: created,
        upserted: upserted_rels.len() as i64,
        deleted: deleted_rels.len() as i64,
        size_bytes,
    })
}

/// Removes superseded base/delta pack files older than [`PRUNE_GRACE`] so
/// active readers on slow shares never hit a vanished file.
pub(crate) fn prune_old_files(dir: &Path, manifest: &SharedManifest) {
    let mut keep = std::collections::HashSet::new();
    keep.insert(MANIFEST_FILE.to_string());
    keep.insert(manifest.base_file.clone());
    for delta in &manifest.deltas {
        keep.insert(delta.file.clone());
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if keep.contains(&name) {
            continue;
        }
        let is_pack = (name.starts_with("base-") || name.starts_with("delta-")) && name.ends_with(&format!(".{PACK_EXTENSION}"));
        if !is_pack {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age > PRUNE_GRACE);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Builds a fresh manifest after writing a full base pack.
pub(crate) fn new_base_manifest(
    revision: u64,
    base_file: String,
    root: &str,
    file_count: i64,
    meta: &PackMeta,
) -> SharedManifest {
    SharedManifest {
        format: SYNC_FORMAT,
        pack_format: PACK_FORMAT,
        revision,
        base_revision: revision,
        base_file,
        deltas: Vec::new(),
        updated_at: now(),
        publisher: computer_name(),
        source_folder: root.to_string(),
        file_count,
        ocr_language: meta.ocr_language.to_string(),
        vector_id: meta.vector_id.to_string(),
        extract_version: meta.extract_version,
        app_version: meta.app_version.to_string(),
    }
}

// ── Intranet Offline Updater (`\\server\share\latest.json` + SHA-256) ────────

/// Manifest placed in a corporate intranet update folder alongside the
/// signed/verified offline Windows installer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntranetUpdateManifest {
    pub version: String,
    pub file: String,
    pub sha256: String,
    #[serde(default)]
    pub notes: Option<String>,
}

/// True when `candidate` (`major.minor.patch`) is strictly newer than `current`.
pub fn semver_newer(candidate: &str, current: &str) -> bool {
    let parse = |s: &str| -> Option<(u64, u64, u64)> {
        let s = s.trim().trim_start_matches('v').split(['-', '+']).next()?;
        let mut parts = s.split('.');
        let a = parts.next()?.parse().ok()?;
        let b = parts.next().unwrap_or("0").parse().ok()?;
        let c = parts.next().unwrap_or("0").parse().ok()?;
        Some((a, b, c))
    };
    match (parse(candidate), parse(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

/// Reads `<dir>/latest.json` and returns the update manifest + resolved
/// installer path if a newer version is available and present in `dir`.
pub fn check_intranet_update(dir: &Path, current_version: &str) -> Result<Option<(IntranetUpdateManifest, PathBuf)>> {
    let manifest_path = dir.join("latest.json");
    if !manifest_path.is_file() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("Cannot read {}", manifest_path.display()))?;
    let manifest: IntranetUpdateManifest = serde_json::from_str(&raw)
        .with_context(|| format!("Invalid update manifest {}", manifest_path.display()))?;
    // Prevent path traversal out of the update folder.
    let file_name = Path::new(&manifest.file)
        .file_name()
        .ok_or_else(|| anyhow!("Invalid installer filename in latest.json"))?;
    if Path::new(&manifest.file) != Path::new(file_name) {
        bail!("Installer path in latest.json must be a plain filename");
    }
    if !semver_newer(&manifest.version, current_version) {
        return Ok(None);
    }
    let installer = dir.join(file_name);
    if !installer.is_file() {
        bail!("Installer missing in update folder: {}", installer.display());
    }
    Ok(Some((manifest, installer)))
}

/// Copies an intranet installer to local `scratch` and verifies its SHA-256
/// strictly before execution. Deletes the local copy on mismatch.
pub fn stage_intranet_update(installer: &Path, expected_sha256: &str, scratch: &Path) -> Result<PathBuf> {
    let expected = expected_sha256.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("Invalid SHA-256 checksum in latest.json");
    }
    std::fs::create_dir_all(scratch)?;
    let name = installer.file_name().ok_or_else(|| anyhow!("no installer name"))?;
    let staged = scratch.join(name);
    std::fs::copy(installer, &staged)
        .with_context(|| format!("Failed to copy installer {}", installer.display()))?;
    let actual = sha256_file(&staged)?;
    if actual != expected {
        let _ = std::fs::remove_file(&staged);
        bail!("SHA-256 mismatch for {}: expected {expected}, got {actual}", name.to_string_lossy());
    }
    Ok(staged)
}

/// Streaming FIPS 180-4 SHA-256 hex digest of a file (zero extra crate deps).
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

/// Minimal FIPS 180-4 SHA-256 implementation (keeps Cargo.lock untouched).
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64).wrapping_mul(8));
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: [u8; 64] = data[..64].try_into().expect("64 bytes");
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(Self::K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(delta);
        }
    }

    fn finalize_hex(mut self) -> String {
        let bits = self.total_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bits.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write;
            let _ = write!(&mut out, "{word:08x}");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_vectors() {
        let hash = |bytes: &[u8]| {
            let mut h = Sha256::new();
            h.update(bytes);
            h.finalize_hex()
        };
        assert_eq!(hash(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hash(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(
            hash(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn semver_comparison_and_intranet_update_staging() {
        assert!(semver_newer("0.7.0", "0.6.1"));
        assert!(semver_newer("v1.0.0", "0.9.9"));
        assert!(!semver_newer("0.6.0", "0.6.0"));
        assert!(!semver_newer("0.5.9", "0.6.0"));

        let dir = tempfile::tempdir().unwrap();
        let share = dir.path().join("share");
        let scratch = dir.path().join("scratch");
        std::fs::create_dir_all(&share).unwrap();
        let payload = b"fake-nsis-installer-payload";
        let installer = share.join("Zoria.Arsiv_0.7.0_x64-setup.exe");
        std::fs::write(&installer, payload).unwrap();
        let digest = sha256_file(&installer).unwrap();
        let manifest = IntranetUpdateManifest {
            version: "0.7.0".into(),
            file: "Zoria.Arsiv_0.7.0_x64-setup.exe".into(),
            sha256: digest.clone(),
            notes: Some("Intranet sync".into()),
        };
        std::fs::write(share.join("latest.json"), serde_json::to_string(&manifest).unwrap()).unwrap();

        let (found, path) = check_intranet_update(&share, "0.6.0").unwrap().expect("update available");
        assert_eq!(found.version, "0.7.0");
        assert!(check_intranet_update(&share, "0.7.0").unwrap().is_none());
        let staged = stage_intranet_update(&path, &digest, &scratch).unwrap();
        assert!(staged.is_file());
        // Tampered checksum must fail and remove the staged copy.
        let err = stage_intranet_update(&path, &"0".repeat(64), &scratch).unwrap_err();
        assert!(format!("{err:#}").contains("SHA-256 mismatch"));
        assert!(!staged.exists());
    }

    #[test]
    fn manifest_round_trip_and_version_guard() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_manifest(dir.path()).unwrap().is_none());
        let meta = PackMeta { app_version: "0.7.0", ocr_language: "tur", vector_id: "v1", extract_version: 2 };
        let manifest = new_base_manifest(1, base_file_name(1), r"\\srv\share", 42, &meta);
        write_manifest_atomic(&shared_dir(dir.path()), &manifest).unwrap();
        assert_eq!(read_manifest(dir.path()).unwrap(), Some(manifest.clone()));
        let mut newer = manifest;
        newer.format = SYNC_FORMAT + 1;
        write_manifest_atomic(&shared_dir(dir.path()), &newer).unwrap();
        let err = read_manifest(dir.path()).unwrap_err();
        assert_eq!(err.downcast_ref::<EngineError>().map(EngineError::code), Some("pack_unsupported"));
    }
}
